//! The HTTP surface, on the same port as the game.
//!
//! One port serves the WebSocket feed, the readiness probe, the room
//! description, the tracker and the admin API. `accept` decides which of the
//! two a connection is; everything under this module handles the HTTP half.
//!
//! **A router is something a listener is given, not something wired into one.**
//! The scoped feed (`docs/scoped-feed.md`) is a second port serving a filtered
//! WebSocket feed and *the same* HTTP surface, so a router that assumed it
//! belonged to one listener would have to be unpicked to get there. It is an
//! `Arc` shared between however many listeners exist.
//!
//! No framework. `httparse` was already here for the WebSocket handshake and
//! `serde_json` for the protocol, and the whole surface is a handful of routes
//! answering small JSON documents.

mod admin;
mod command;
mod response;
mod status;
mod tracker;

pub use admin::Admin;
pub use response::Response;
pub use status::{DataStore, Options, SlotStatus, Status};

use crate::actor::{ActorMsg, FilterEdit, FilterReply};
use bytes::Bytes;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, oneshot};

/// Everything the HTTP surface needs, shared across every listener.
#[derive(Clone)]
pub struct Router(Arc<Inner>);

struct Inner {
    seed: Arc<pahoa_multidata::MultiData>,
    actor: mpsc::Sender<ActorMsg>,
    started_at: SystemTime,
    /// `None` when no token is configured, which makes the admin surface 404.
    admin: Option<Admin>,
    /// Reported so an operator can compare what the room is holding against
    /// what it is allowed to hold.
    outbound_budget_bytes: usize,
    /// Fired by `POST /admin/v1/shutdown`, and awaited by whatever owns the
    /// process's exit.
    shutdown: Arc<tokio::sync::Notify>,
    /// Whether the roster surfaces answer without the bearer token.
    ///
    /// True when no admin token is configured at all (a standalone pahoa) or
    /// when an operator asked for it explicitly.
    open_roster: bool,
    /// Rendered tracker documents, held for their TTL, each behind its own
    /// render gate. See [`Document`].
    tracker: Document,
    static_tracker: Document,
}

impl Router {
    pub fn new(
        seed: Arc<pahoa_multidata::MultiData>,
        actor: mpsc::Sender<ActorMsg>,
        config: &crate::NetConfig,
        shutdown: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self(Arc::new(Inner {
            seed,
            actor,
            started_at: SystemTime::now(),
            admin: Admin::new(config.admin_token.clone()),
            outbound_budget_bytes: config.outbound_budget_bytes,
            open_roster: config.admin_token.is_none() || config.open_tracker,
            shutdown,
            tracker: Document::default(),
            static_tracker: Document::default(),
        }))
    }

    /// Answer one request.
    ///
    /// Takes the whole exchange rather than a path, because a route may want the
    /// method, a header or the body, and returns a [`Response`] rather than
    /// writing, so the routing is testable without a socket.
    ///
    /// `source` is the connection's peer address, which only the admin gate
    /// looks at: it keys authentication failures so that one guesser cannot
    /// refuse everybody else's calls.
    pub async fn route(
        &self,
        exchange: &crate::ws::accept::Exchange,
        source: std::net::IpAddr,
    ) -> Response {
        let request = &exchange.request;
        let method = request.method.as_str();

        // Matched on the path exactly, with any query string cut off. Nothing
        // here takes a query parameter yet; when something does, it parses its
        // own.
        let path = request.path.split(['?', '#']).next().unwrap_or("/");

        // The admin surface is *absent* rather than locked when no token is
        // configured, so a misconfiguration fails closed and is
        // indistinguishable from an old build that never had one.
        //
        // `404` rather than `401` is load-bearing for whoever deploys this: a
        // secret that failed to render produces "this route does not exist",
        // which is diagnosable, where `401` would read as an ordinary bad
        // credential and be retried forever against a room that has no token at
        // all.
        if path.starts_with("/admin/v1/") {
            let Some(admin) = &self.0.admin else {
                return Response::not_found();
            };
            if let admin::Auth::Refused(response) =
                admin.check(request.header("Authorization"), source)
            {
                return response;
            }
            return self.admin_route(method, path, &exchange.body).await;
        }

        // The roster surfaces, gated together. Three renderings of one
        // disclosure: who is in this room. Leaving any of them open reopens
        // what gating the others closed, and the room description was open for
        // exactly that long.
        if matches!(
            path,
            "/api/v1/room" | "/api/tracker" | "/api/static_tracker"
        ) && let Some(refused) = self.roster_gate(request, source)
        {
            return refused;
        }

        match (method, path) {
            ("GET", "/healthz") => Response::text(200, "ok\n"),
            ("GET", "/api/v1/room") => self.room().await,
            ("GET", "/api/tracker") => self.tracker(Which::Live).await,
            ("GET", "/api/static_tracker") => self.tracker(Which::Static).await,
            // A path that exists but not for this verb is worth distinguishing
            // from one that does not exist at all.
            (_, "/healthz" | "/api/v1/room" | "/api/tracker" | "/api/static_tracker") => {
                Response::status(405, "Method Not Allowed")
            }
            _ => Response::not_found(),
        }
    }

    /// The roster gate: `Some` is the refusal to answer with, `None` means
    /// carry on.
    ///
    /// **Gated whenever a token exists at all, not only for race seeds.** A
    /// roster readable on a public port lets an anonymous port scan read the
    /// participant list out of every room, which turns a port range into an
    /// index from "whose game is this" to an address. Rooms without a password
    /// are common and are protected today only by being unidentifiable; the
    /// gate keeps them that way. A standalone pahoa configures no token and
    /// answers openly, which is the deployment the CORS headers exist for;
    /// `open_tracker` restores that for an orchestrated room whose operator
    /// wants it. See `docs/tracker.md`.
    ///
    /// The room description discloses the same roster the tracker does, in a
    /// smaller document, so it is gated by the same rule rather than by its own.
    fn roster_gate(
        &self,
        request: &crate::ws::handshake::HttpRequest,
        source: std::net::IpAddr,
    ) -> Option<Response> {
        if self.0.open_roster {
            return None;
        }
        // Unreachable while `open_roster` is derived from the token's absence,
        // and the safe answer if that ever stops being true.
        let Some(admin) = &self.0.admin else {
            return Some(Response::not_found());
        };
        match admin.check(request.header("Authorization"), source) {
            admin::Auth::Refused(response) => Some(response),
            admin::Auth::Ok => None,
        }
    }

    /// Serve a tracker document, from the cache when one is warm.
    ///
    /// Cross-origin by design (an orchestrator serves the tracker's assets and
    /// its JavaScript fetches from the room) so both carry
    /// `Access-Control-Allow-Origin: *`, exactly as the reference does. These
    /// are plain `GET`s with no custom headers, which makes them simple
    /// requests: no preflight, and no `OPTIONS` route to write.
    async fn tracker(&self, which: Which) -> Response {
        let (doc, ttl) = match which {
            Which::Live => (&self.0.tracker, TRACKER_TTL),
            Which::Static => (&self.0.static_tracker, STATIC_TRACKER_TTL),
        };

        if let Some(body) = doc.cached.lock().expect("not poisoned").fresh(ttl) {
            return tracker_response(body);
        }

        // **Missed, so take the gate before rendering anything.** See
        // [`Document`]: concurrent renders of this document stack in memory and
        // a handful of them is an OOM kill, so the cost of making the second
        // caller wait for the first is paid gladly.
        let _rendering = doc.rendering.lock().await;

        // Re-checked under the gate. Whoever waited here was waiting for
        // exactly this, and on the ordinary burst (a dozen tabs refreshing
        // together) every one of them leaves through this line having rendered
        // nothing.
        if let Some(body) = doc.cached.lock().expect("not poisoned").fresh(ttl) {
            return tracker_response(body);
        }

        // The snapshot is `Arc` clones taken on the actor; rendering it
        // (megabytes, on a large room) happens here, on this task.
        let (tx, rx) = oneshot::channel();
        if self
            .0
            .actor
            .send(ActorMsg::Tracker { reply: tx })
            .await
            .is_err()
        {
            return stopping();
        }
        let Ok(data) = rx.await else {
            return stopping();
        };

        // Counted here and not at the route, so the number means renders rather
        // than requests. See `metrics::record_tracker_render`.
        crate::metrics::record_tracker_render();

        // Serialized straight from the snapshot. Building a `Value` first cost
        // ~117 MiB on a 204-slot room to produce ~4 MB of output; see
        // [`Document`] and `tracker::Live`.
        let body: Bytes = match which {
            Which::Live => serde_json::to_vec(&tracker::Live(&data)),
            Which::Static => serde_json::to_vec(&tracker::StaticDoc(&data)),
        }
        .unwrap_or_else(|_| b"{}".to_vec())
        .into();

        doc.cached.lock().expect("not poisoned").store(body.clone());
        tracker_response(body)
    }

    /// Authenticated already, by the time anything here runs.
    async fn admin_route(&self, method: &str, path: &str, body: &[u8]) -> Response {
        // Before the exact matches, because this route carries a slot number in
        // the path rather than in the body.
        if let Some(slot) = slot_password_path(path) {
            return match method {
                "POST" => self.set_slot_password(slot, body).await,
                _ => Response::status(405, "Method Not Allowed"),
            };
        }

        // The filter routes, room-wide and per slot. A resource rather than a
        // command because a filter is *state*: it is read back, edited in
        // place, and cleared, and modelling that as fire-and-forget verbs would
        // make every read a separate surface.
        if let Some(slot) = filter_path(path) {
            return match method {
                "GET" => self.filter(slot, FilterEdit::Read).await,
                // Replace wholesale.
                "PUT" => match parse_rules(body) {
                    Ok(rules) => self.filter(slot, FilterEdit::Replace(rules)).await,
                    Err(e) => bad_request(e),
                },
                // Merge, keyed on each rule's matcher. Idempotent, so a
                // reconcile loop can re-assert the same rule every pass.
                "PATCH" => match parse_rules(body) {
                    Ok(rules) => self.filter(slot, FilterEdit::Merge(rules)).await,
                    Err(e) => bad_request(e),
                },
                // With a body, remove the named matchers; without one, clear
                // the filter. Deleting a resource with no argument meaning "all
                // of it" is the ordinary reading, and naming rules is the
                // narrower case that needs a body to express.
                "DELETE" if body.is_empty() => self.filter(slot, FilterEdit::Clear).await,
                "DELETE" => match parse_rules(body) {
                    Ok(rules) => self.filter(slot, FilterEdit::Remove(rules)).await,
                    Err(e) => bad_request(e),
                },
                _ => Response::status(405, "Method Not Allowed"),
            };
        }

        match (method, path) {
            ("GET", "/admin/v1/status") => self.status().await,
            ("GET", "/admin/v1/metrics") => self.metrics().await,
            ("POST", "/admin/v1/command") => self.command(body).await,
            ("POST", "/admin/v1/shutdown") => self.shutdown(),
            (
                _,
                "/admin/v1/status" | "/admin/v1/metrics" | "/admin/v1/command"
                | "/admin/v1/shutdown",
            ) => Response::status(405, "Method Not Allowed"),
            _ => Response::not_found(),
        }
    }

    /// Read or edit one filter.
    async fn filter(&self, slot: Option<u32>, edit: FilterEdit) -> Response {
        let (tx, rx) = oneshot::channel();
        if self
            .0
            .actor
            .send(ActorMsg::Filter {
                slot,
                edit,
                reply: tx,
            })
            .await
            .is_err()
        {
            return stopping();
        }
        match rx.await {
            Ok(FilterReply::Ok {
                rules,
                effective,
                inherited,
                removed,
            }) => Response::json(
                200,
                &serde_json::json!({
                    "ok": true,
                    // `null` for the room-wide filter, which belongs to no
                    // slot and so to no team either.
                    "team": slot.map(|_| pahoa_multidata::ONLY_TEAM),
                    "slot": slot,
                    "rules": rules,
                    "effective": effective,
                    "inherited": inherited,
                    "removed": removed,
                }),
            ),
            Ok(FilterReply::UnknownSlot) => Response::json(
                404,
                &serde_json::json!({
                    "error": format!("there is no slot {} in this seed", slot.unwrap_or(0))
                }),
            ),
            Ok(FilterReply::Refused(detail)) => bad_request(detail),
            Err(_) => stopping(),
        }
    }

    /// Run one typed command against the room.
    async fn command(&self, body: &[u8]) -> Response {
        let command = match command::parse(body) {
            Ok(command) => command,
            // A command that cannot be understood is the caller's mistake, and
            // naming the part that is wrong is what makes it fixable.
            Err(detail) => {
                return Response::json(
                    400,
                    &serde_json::json!({
                        "ok": false,
                        "output": [detail],
                        "affected_slots": [],
                    }),
                );
            }
        };

        let (tx, rx) = oneshot::channel();
        if self
            .0
            .actor
            .send(ActorMsg::Admin { command, reply: tx })
            .await
            .is_err()
        {
            return stopping();
        }
        let Ok(outcome) = rx.await else {
            return stopping();
        };

        // A command the *room* refused is still a request that was understood
        // and answered, so it is a 200 carrying `ok: false` rather than a 4xx.
        // The caller renders `output` either way, and only a malformed request
        // is its own fault.
        Response::json(
            200,
            &serde_json::json!({
                "ok": outcome.ok,
                "output": outcome.output,
                "affected_slots": outcome.affected_slots,
            }),
        )
    }

    /// Rotate one slot's password on a live room.
    async fn set_slot_password(&self, slot: u32, body: &[u8]) -> Response {
        let password = match command::slot_password(body) {
            Ok(password) => password,
            Err(detail) => return Response::json(400, &serde_json::json!({"error": detail})),
        };

        let (tx, rx) = oneshot::channel();
        if self
            .0
            .actor
            .send(ActorMsg::SetSlotPassword {
                slot,
                password,
                reply: tx,
            })
            .await
            .is_err()
        {
            return stopping();
        }
        match rx.await {
            Ok(true) => Response::json(
                200,
                &serde_json::json!({
                    "ok": true,
                    "team": pahoa_multidata::ONLY_TEAM,
                    "slot": slot,
                }),
            ),
            Ok(false) => Response::json(
                404,
                &serde_json::json!({"error": format!("there is no slot {slot} in this seed")}),
            ),
            Err(_) => stopping(),
        }
    }

    async fn status(&self) -> Response {
        let Some(live) = self.query().await else {
            return stopping();
        };
        Response::json(
            200,
            &status::document(
                &self.0.seed,
                &live,
                self.0.started_at,
                self.0.outbound_budget_bytes,
            ),
        )
    }

    async fn metrics(&self) -> Response {
        let Some(live) = self.query().await else {
            return stopping();
        };
        Response::prometheus(status::prometheus(&live, self.0.outbound_budget_bytes))
    }

    /// Ask the process to stop, the same way SIGTERM does.
    ///
    /// Answers before quiescing rather than after: the room then closes every
    /// connection, including this one, so a response written afterwards would
    /// race the socket it was going to be written to.
    fn shutdown(&self) -> Response {
        tracing::info!("shutdown requested through the admin API");
        // **`notify_one`, not `notify_waiters`.** The listener starts accepting
        // inside `Server::start`, a few statements before anything awaits this,
        // so a request landing in that window would find no waiter, and
        // `notify_waiters` drops a notification nobody is holding. The room
        // would have answered 202 and kept serving.
        //
        // `notify_one` stores a permit instead, so the wait completes
        // immediately whenever it starts. Safe only because the SIGTERM handler
        // is installed before that wait rather than by it; see the comment in
        // `serve::run`.
        self.0.shutdown.notify_one();
        Response::text(202, "shutting down\n")
    }

    /// The full walk, for the admin surface.
    async fn query(&self) -> Option<Status> {
        let (tx, rx) = oneshot::channel();
        self.0
            .actor
            .send(ActorMsg::Status { reply: tx })
            .await
            .ok()?;
        rx.await.ok()
    }

    /// What a room page shows. Carries no secrets and no per-slot progress:
    /// only what the seed already tells anyone holding it.
    ///
    /// Behind [`Router::roster_gate`] all the same, because the slot names are
    /// a disclosure on their own: see the gate for what they give away.
    async fn room(&self) -> Response {
        let seed = &self.0.seed;
        let live = self.live().await;

        // The roster question: who may connect, which includes spectators, and
        // which is a `(team, slot)` question: one team today, so this is one
        // row per slot, but a room page written against it does not have to
        // learn a new shape if that changes.
        let slots: Vec<serde_json::Value> = seed
            .team_slots()
            .map(|(team, number)| {
                let info = &seed.slot_info[&number];
                serde_json::json!({
                    "team": team,
                    "slot": number,
                    "name": info.name,
                    "game": info.game,
                    "total_checks": seed.locations.count_for(number),
                })
            })
            .collect();

        Response::json(
            200,
            &serde_json::json!({
                "seed_name": seed.seed_name,
                "pahoa_version": env!("CARGO_PKG_VERSION"),
                "api_version": 1,
                "started_at": rfc3339(self.0.started_at),
                "password": live.as_ref().map(|l| l.password_required),
                "clients_connected": live.as_ref().map(|l| l.clients_connected),
                "slots": slots,
            }),
        )
    }

    /// Ask the actor for the handful of live numbers this surface reports.
    ///
    /// `None` when the room has stopped: the listener can outlive the actor
    /// during shutdown, and reporting zero would be a lie that reads as an idle
    /// room rather than a stopping one.
    async fn live(&self) -> Option<Live> {
        let (tx, rx) = oneshot::channel();
        self.0.actor.send(ActorMsg::Live { reply: tx }).await.ok()?;
        rx.await.ok()
    }
}

/// The live figures the room description reports.
#[derive(Debug, Clone, Copy)]
pub struct Live {
    pub clients_connected: usize,
    pub password_required: bool,
}

/// Which tracker document is being asked for.
#[derive(Debug, Clone, Copy)]
enum Which {
    Live,
    Static,
}

/// How long a rendered tracker document is served before it is rebuilt.
///
/// The same windows the reference memoizes with. Not premature: the live
/// document measures megabytes on a large room and assembling it walks every
/// slot on the actor, so without this every open tracker tab is steady
/// background work on the one task that must not become a bottleneck. The
/// staleness is bounded and is exactly what `archipelago.gg` already gives.
const TRACKER_TTL: Duration = Duration::from_secs(60);
const STATIC_TRACKER_TTL: Duration = Duration::from_secs(300);

/// A rendered document, when it was rendered, and the gate that keeps two
/// requests from rendering it at once.
///
/// **The gate is the memory bound, not an optimization.** A render holds the
/// whole document in memory, and measured on a 204-slot room with 121k checks
/// that is ~117 MiB (`http::tracker::tests::render_cost`). Without the gate
/// every request arriving on an expired cache renders its own copy and they
/// stack linearly: four at once measured 409 MiB, which on its own exceeds the
/// 441.6 MiB a puna room is given. That is what was OOM-killing a prod room
/// five times in two days.
///
/// A `tokio::sync::Mutex` and not a `std` one because it is held across the
/// actor round trip and the render, both of which await.
#[derive(Default)]
struct Cached {
    at: Option<Instant>,
    body: Option<Bytes>,
}

/// One cache and its render gate.
#[derive(Default)]
struct Document {
    /// Readers touch this briefly and never across an await.
    cached: Mutex<Cached>,
    /// Held for the whole miss path, so misses serialize.
    rendering: tokio::sync::Mutex<()>,
}

impl Cached {
    /// Cloning a [`Bytes`] is a refcount bump, so a hit costs nothing it does
    /// not have to.
    fn fresh(&self, ttl: Duration) -> Option<Bytes> {
        let at = self.at?;
        if at.elapsed() >= ttl {
            return None;
        }
        self.body.clone()
    }

    fn store(&mut self, body: Bytes) {
        self.at = Some(Instant::now());
        self.body = Some(body);
    }
}

/// Both tracker endpoints, with the header that lets a page on another origin
/// read them.
fn tracker_response(body: Bytes) -> Response {
    Response::json_bytes(200, body).with_header("Access-Control-Allow-Origin", "*")
}

/// Match the filter routes, returning which filter is addressed.
///
/// `Some(None)` is the room-wide default at `/admin/v1/filter`; `Some(Some(n))`
/// is one slot's. `None` is not a filter route at all.
fn filter_path(path: &str) -> Option<Option<u32>> {
    if path == "/admin/v1/filter" {
        return Some(None);
    }
    let rest = path.strip_prefix("/admin/v1/slots/")?;
    let slot = rest.strip_suffix("/filter")?;
    Some(Some(slot.parse().ok()?))
}

/// An empty body is an empty rule set, so `PUT` with no body is a clear.
fn parse_rules(body: &[u8]) -> Result<pahoa_room::filter::Filter, String> {
    if body.is_empty() {
        return Ok(pahoa_room::filter::Filter::default());
    }
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("the body is not JSON: {e}"))?;
    pahoa_room::filter::Filter::from_json(&value)
}

fn bad_request(detail: String) -> Response {
    Response::json(400, &serde_json::json!({"error": detail}))
}

/// Match `/admin/v1/slots/<n>/password`, returning the slot number.
///
/// Hand-matched rather than pattern-routed: this is the only route in the whole
/// surface with a variable in its path, and a router generic enough to express
/// it would be more machinery than the one case is worth.
fn slot_password_path(path: &str) -> Option<u32> {
    let rest = path.strip_prefix("/admin/v1/slots/")?;
    let slot = rest.strip_suffix("/password")?;
    // Rejects `12/34`, `-1`, and an empty segment, all of which `parse` would
    // otherwise have to be trusted to catch.
    slot.parse().ok()
}

/// The metric label for a request target: a **template**, never the path as
/// sent.
///
/// This port is public and gets scanned, so a label taken from the request line
/// would let anyone mint series until a scrape fell over. Everything
/// unrecognized collapses to `other`, and the two routes carrying a slot number
/// collapse to their template, which is also the more useful grouping, since
/// nobody wants two thousand series for one resource.
///
/// Kept next to the matchers it mirrors so a new route is hard to add here
/// without noticing this needs a line too.
pub fn route_label(path: &str) -> &'static str {
    let path = path.split(['?', '#']).next().unwrap_or("/");
    if filter_path(path).is_some() {
        return match path {
            "/admin/v1/filter" => "/admin/v1/filter",
            _ => "/admin/v1/slots/{slot}/filter",
        };
    }
    if slot_password_path(path).is_some() {
        return "/admin/v1/slots/{slot}/password";
    }
    match path {
        "/healthz" => "/healthz",
        "/api/v1/room" => "/api/v1/room",
        "/api/tracker" => "/api/tracker",
        "/api/static_tracker" => "/api/static_tracker",
        "/admin/v1/status" => "/admin/v1/status",
        "/admin/v1/metrics" => "/admin/v1/metrics",
        "/admin/v1/command" => "/admin/v1/command",
        "/admin/v1/shutdown" => "/admin/v1/shutdown",
        _ => "other",
    }
}

/// The room has stopped answering, which during a shutdown is ordinary.
///
/// `503` rather than an empty document, because a monitor that read zeros here
/// would record a healthy idle room at exactly the moment one was going away.
fn stopping() -> Response {
    Response::text(503, "the room is stopping\n")
}

/// `2026-08-17T12:00:00Z`, hand-rolled.
///
/// The only timestamps this server formats are a handful in one JSON document,
/// and a date library for that would be a dependency doing arithmetic that fits
/// in twenty lines. Civil-from-days is Howard Hinnant's algorithm.
pub fn rfc3339(at: SystemTime) -> String {
    let secs = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // Shift the epoch to 0000-03-01 so leap days land at the end of the cycle.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(secs: u64) -> String {
        rfc3339(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
    }

    #[test]
    fn timestamps_render_as_rfc3339() {
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(1), "1970-01-01T00:00:01Z");
        // A leap day, and the day after it.
        assert_eq!(at(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(at(1_709_251_200), "2024-03-01T00:00:00Z");
        // 2000 is a leap year, 1900 was not: the century rule both ways.
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        // The handoff's own example value.
        assert_eq!(at(1_786_968_000), "2026-08-17T12:00:00Z");
        // End of a day, to catch an off-by-one in the hour split.
        assert_eq!(at(1_786_968_000 + 43_199), "2026-08-17T23:59:59Z");
    }
}
