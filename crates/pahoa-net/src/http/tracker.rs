//! Rendering `/api/tracker` and `/api/static_tracker`.
//!
//! A faithful mirror of the reference WebHost's endpoints, including the parts
//! that are only the way they are because of how Flask serializes Python. See
//! `docs/tracker.md`. Deviating anywhere makes this a *different* API that
//! merely resembles the reference, which is the one thing it must not be.

use pahoa_room::tracker::{TrackerData, TrackerSlot};
use serde::ser::{Serialize, SerializeMap, Serializer};
#[cfg(test)]
use serde_json::{Value, json};

/// A sequence written straight from an iterator.
///
/// `serialize_seq` streams, so the elements never exist together: this is the
/// difference between holding one slot's row and holding every slot's.
struct Seq<F>(F);

impl<F, I> Serialize for Seq<F>
where
    F: Fn() -> I,
    I: Iterator,
    I::Item: Serialize,
{
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq((self.0)())
    }
}

/// Serialize a `{team, player, …}` row, which every per-slot array starts with.
macro_rules! row {
    ($name:ident, $len:expr, |$slot:ident, $map:ident| $body:block) => {
        struct $name<'a>(&'a TrackerSlot);
        impl Serialize for $name<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let $slot = self.0;
                #[allow(unused_mut)]
                let mut $map = s.serialize_map(Some($len))?;
                $map.serialize_entry("team", &$slot.team)?;
                $map.serialize_entry("player", &$slot.slot)?;
                $body
                $map.end()
            }
        }
    };
}

row!(Alias, 3, |slot, map| {
    map.serialize_entry("alias", &slot.alias)?;
});
row!(ItemsReceived, 3, |slot, map| {
    map.serialize_entry("items", &Seq(|| slot.items_received.iter().map(ItemArray)))?;
});
row!(ChecksDone, 3, |slot, map| {
    // Sorted, as the reference sorts them: a tracker diffing two polls should
    // not see a reordering as a change. One slot's worth at a time, which is
    // the only thing in this document that has to be materialized at all.
    let mut locations: Vec<i64> = slot.checks.iter().copied().collect();
    locations.sort_unstable();
    map.serialize_entry("locations", &locations)?;
});
row!(Hints, 3, |slot, map| {
    map.serialize_entry("hints", &Seq(|| slot.hints.iter().map(HintArray)))?;
});
row!(ActivityTimer, 3, |slot, map| {
    map.serialize_entry("time", &rfc1123_string(slot.last_activity))?;
});
row!(ConnectionTimer, 3, |slot, map| {
    map.serialize_entry("time", &rfc1123_string(slot.last_connection))?;
});
row!(Status, 3, |slot, map| {
    map.serialize_entry("status", &(slot.status as i64))?;
});
row!(LocationsTotal, 3, |slot, map| {
    map.serialize_entry("total_locations", &slot.total_locations)?;
});
row!(Game, 3, |slot, map| {
    map.serialize_entry("game", &slot.game)?;
});

/// `[item, location, player, flags]`. See [`item`] for why it is an array.
struct ItemArray<'a>(&'a pahoa_proto::NetworkItem);

impl Serialize for ItemArray<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let i = self.0;
        s.collect_seq([i.item, i.location, i64::from(i.player), i64::from(i.flags)].iter())
    }
}

/// The eight-element hint array. See [`hint`].
struct HintArray<'a>(&'a pahoa_multidata::Hint);

impl Serialize for HintArray<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let h = self.0;
        let mut q = s.serialize_seq(Some(8))?;
        q.serialize_element(&h.receiving_player)?;
        q.serialize_element(&h.finding_player)?;
        q.serialize_element(&h.location)?;
        q.serialize_element(&h.item)?;
        q.serialize_element(&h.found)?;
        q.serialize_element(&h.entrance)?;
        q.serialize_element(&h.item_flags)?;
        q.serialize_element(&(h.status as i64))?;
        q.end()
    }
}

/// **The live document, serialized without building it first.**
///
/// The `json!` version below is kept as the reference these are tested
/// against, and is no longer what serves a request: materializing the whole
/// tree cost ~117 MiB on a 204-slot room against a ~4 MB output, and a handful
/// of concurrent renders was an OOM kill. See
/// [`Document`](super::Document) for the other half of that fix.
pub struct Live<'a>(pub &'a TrackerData);

impl Serialize for Live<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let data = self.0;
        // The reference walks two different sets, and the difference is
        // invisible until a seed has a spectator or an item-link group in it:
        // `get_all_players()` (players only) for every per-player array, and
        // `get_all_slots()` for hints alone. A spectator has no progress to
        // report and a group has no client behind it.
        let players = || data.slots.iter().filter(|s| s.playing);

        let mut m = s.serialize_map(Some(8))?;
        m.serialize_entry("aliases", &Seq(|| players().map(Alias)))?;
        m.serialize_entry(
            "player_items_received",
            &Seq(|| players().map(ItemsReceived)),
        )?;
        m.serialize_entry("player_checks_done", &Seq(|| players().map(ChecksDone)))?;
        m.serialize_entry(
            "total_checks_done",
            &Seq(|| data.total_checks.iter().map(TotalChecks)),
        )?;
        m.serialize_entry("hints", &Seq(|| data.slots.iter().map(Hints)))?;
        m.serialize_entry("activity_timers", &Seq(|| players().map(ActivityTimer)))?;
        m.serialize_entry("connection_timers", &Seq(|| players().map(ConnectionTimer)))?;
        m.serialize_entry("player_status", &Seq(|| players().map(Status)))?;
        m.end()
    }
}

struct TotalChecks<'a>(&'a (u32, usize));

impl Serialize for TotalChecks<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let (team, done) = self.0;
        let mut m = s.serialize_map(Some(2))?;
        m.serialize_entry("team", team)?;
        m.serialize_entry("checks_done", done)?;
        m.end()
    }
}

struct Group<'a>(&'a pahoa_room::tracker::TrackerGroup);

impl Serialize for Group<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let g = self.0;
        let mut m = s.serialize_map(Some(3))?;
        m.serialize_entry("slot", &g.slot)?;
        m.serialize_entry("name", &g.name)?;
        m.serialize_entry("members", &g.members)?;
        m.end()
    }
}

struct Checksum<'a>(&'a Option<String>);

impl Serialize for Checksum<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(2))?;
        m.serialize_entry("checksum", self.0)?;
        // 0 for every game that has a checksum, which is every game since
        // 0.3.9. Kept because the reference emits both keys.
        m.serialize_entry("version", &0)?;
        m.end()
    }
}

/// The static document, serialized the same way.
pub struct StaticDoc<'a>(pub &'a TrackerData);

impl Serialize for StaticDoc<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let data = self.0;
        let players = || data.slots.iter().filter(|s| s.playing);

        let mut m = s.serialize_map(Some(4))?;
        m.serialize_entry("groups", &Seq(|| data.groups.iter().map(Group)))?;
        // A checksum manifest, not the packages themselves, which is what the
        // reference emits here, and why this document is kilobytes rather than
        // megabytes. A tracker fetches the real data separately and caches it
        // by checksum.
        m.serialize_entry(
            "datapackage",
            &Seq(|| data.datapackage.iter().map(|(g, c)| (g, Checksum(c)))).as_map(),
        )?;
        m.serialize_entry(
            "player_locations_total",
            &Seq(|| players().map(LocationsTotal)),
        )?;
        m.serialize_entry("player_game", &Seq(|| players().map(Game)))?;
        m.end()
    }
}

impl<F> Seq<F> {
    /// The same stream, written as a JSON object rather than an array.
    fn as_map(&self) -> AsMap<'_, F> {
        AsMap(self)
    }
}

struct AsMap<'a, F>(&'a Seq<F>);

impl<F, I, K, V> Serialize for AsMap<'_, F>
where
    F: Fn() -> I,
    I: Iterator<Item = (K, V)>,
    K: Serialize,
    V: Serialize,
{
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(((self.0).0)())
    }
}

/// The live document, as a `Value`.
///
/// **No longer on the serving path**: [`Live`] is. Kept because it is the
/// clearest statement of the shape this API owes the reference, and the
/// equivalence test holds the streaming version to it.
#[cfg(test)]
pub fn tracker(data: &TrackerData) -> Value {
    // The reference walks two different sets, and the difference is invisible
    // until a seed has a spectator or an item-link group in it:
    // `get_all_players()` (players only) for every per-player array, and
    // `get_all_slots()` for hints alone. A spectator has no progress to report
    // and a group has no client behind it.
    let players: Vec<&pahoa_room::tracker::TrackerSlot> =
        data.slots.iter().filter(|s| s.playing).collect();

    json!({
        "aliases": players.iter().map(|s| json!({
            "team": s.team, "player": s.slot, "alias": s.alias,
        })).collect::<Vec<_>>(),

        "player_items_received": players.iter().map(|s| json!({
            "team": s.team, "player": s.slot,
            "items": s.items_received.iter().map(item).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),

        "player_checks_done": players.iter().map(|s| {
            // Sorted, as the reference sorts them: a tracker diffing two polls
            // should not see a reordering as a change.
            let mut locations: Vec<i64> = s.checks.iter().copied().collect();
            locations.sort_unstable();
            json!({ "team": s.team, "player": s.slot, "locations": locations })
        }).collect::<Vec<_>>(),

        "total_checks_done": data.total_checks.iter().map(|(team, done)| json!({
            "team": team, "checks_done": done,
        })).collect::<Vec<_>>(),

        "hints": data.slots.iter().map(|s| json!({
            "team": s.team, "player": s.slot,
            "hints": s.hints.iter().map(hint).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),

        "activity_timers": players.iter().map(|s| json!({
            "team": s.team, "player": s.slot, "time": rfc1123(s.last_activity),
        })).collect::<Vec<_>>(),

        "connection_timers": players.iter().map(|s| json!({
            "team": s.team, "player": s.slot, "time": rfc1123(s.last_connection),
        })).collect::<Vec<_>>(),

        "player_status": players.iter().map(|s| json!({
            "team": s.team, "player": s.slot, "status": s.status as i64,
        })).collect::<Vec<_>>(),
    })
}

/// The static document, as a `Value`. See [`tracker`]: test-only, and the
/// reference [`StaticDoc`] is held to.
#[cfg(test)]
pub fn static_tracker(data: &TrackerData) -> Value {
    let players: Vec<&pahoa_room::tracker::TrackerSlot> =
        data.slots.iter().filter(|s| s.playing).collect();

    json!({
        "groups": data.groups.iter().map(|g| json!({
            "slot": g.slot, "name": g.name, "members": g.members,
        })).collect::<Vec<_>>(),

        // A checksum manifest, not the packages themselves, which is what the
        // reference emits here, and why this document is kilobytes rather than
        // megabytes. A tracker fetches the real data separately and caches it
        // by checksum.
        "datapackage": data.datapackage.iter().map(|(game, checksum)| {
            // `version` is 0 for every game that has a checksum, which is every
            // game since 0.3.9. Kept because the reference emits both keys.
            (game.clone(), json!({ "checksum": checksum, "version": 0 }))
        }).collect::<serde_json::Map<String, Value>>(),

        "player_locations_total": players.iter().map(|s| json!({
            "team": s.team, "player": s.slot, "total_locations": s.total_locations,
        })).collect::<Vec<_>>(),

        "player_game": players.iter().map(|s| json!({
            "team": s.team, "player": s.slot, "game": s.game,
        })).collect::<Vec<_>>(),
    })
}

/// `[item, location, player, flags]`.
///
/// An array rather than an object, because the reference's `NetworkItem` is a
/// `NamedTuple` and Flask renders those as tuples. pahoa's own `NetworkItem`
/// serializes as a *map* (that is what the WebSocket protocol wants) so this
/// cannot reuse it.
#[cfg(test)]
fn item(i: &pahoa_proto::NetworkItem) -> Value {
    json!([i.item, i.location, i.player, i.flags])
}

/// `[receiving_player, finding_player, location, item, found, entrance,
/// item_flags, status]`, in `Hint`'s declaration order.
#[cfg(test)]
fn hint(h: &pahoa_multidata::Hint) -> Value {
    json!([
        h.receiving_player,
        h.finding_player,
        h.location,
        h.item,
        h.found,
        h.entrance,
        h.item_flags,
        h.status as i64,
    ])
}

/// RFC 1123, as the reference emits (`Mon, 17 Aug 2026 18:22:09 GMT`) and
/// `null` for a slot that has not acted.
///
/// Not RFC 3339, which is what `/admin/v1/status` uses. The two surfaces answer
/// to different contracts and this one's is the reference's.
#[cfg(test)]
fn rfc1123(at: Option<f64>) -> Value {
    rfc1123_string(at).map_or(Value::Null, Value::String)
}

/// The same, as the `Option<String>` the streaming path serializes directly.
fn rfc1123_string(at: Option<f64>) -> Option<String> {
    let secs = at?;
    let secs = secs as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // 1970-01-01 was a Thursday.
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let weekday = DAYS[days.rem_euclid(7) as usize];

    // Civil-from-days, as in `http::rfc3339`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);

    Some(format!(
        "{weekday}, {day:02} {} {year:04} {hh:02}:{mm:02}:{ss:02} GMT",
        MONTHS[(month - 1) as usize]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: f64) -> Value {
        rfc1123(Some(secs))
    }

    /// **The streaming path must produce exactly what the `Value` path did.**
    ///
    /// This document is a mirror of the reference WebHost's, down to key order
    /// and to arrays that are arrays only because Flask renders `NamedTuple`s
    /// that way (`docs/tracker.md`). Rewriting the renderer for memory could
    /// have moved any of that silently, so the `json!` version stays as the
    /// statement of the shape and this holds the fast one to it, byte for byte
    /// rather than value for value: key *order* is part of the contract and a
    /// `Value` comparison would not see a reordering.
    #[test]
    fn streaming_matches_the_value_rendering_byte_for_byte() {
        use pahoa_multidata::{ClientStatus, Hint, HintStatus};
        use std::collections::HashSet;
        use std::sync::Arc;

        let slot = |slot: u32, playing: bool, alias: Option<&str>, acted: bool| {
            pahoa_room::tracker::TrackerSlot {
                team: 0,
                slot,
                game: format!("Game {slot}"),
                alias: alias.map(str::to_string),
                status: ClientStatus::Playing,
                total_locations: 10,
                playing,
                checks: Arc::new(HashSet::from([30i64, 10, 20])),
                items_received: Arc::new(vec![pahoa_proto::NetworkItem {
                    item: 80001,
                    location: 16_871_244_510,
                    player: 71,
                    flags: 1,
                }]),
                hints: Arc::new(if acted {
                    vec![Hint {
                        receiving_player: 1,
                        finding_player: 2,
                        location: 3,
                        item: 4,
                        found: true,
                        entrance: "Front Door".to_string(),
                        item_flags: 5,
                        status: HintStatus::Found,
                    }]
                } else {
                    Vec::new()
                }),
                last_activity: acted.then_some(1_786_990_929.0),
                last_connection: None,
            }
        };

        let data = TrackerData {
            // A spectator among the players, because the two documents walk
            // different sets and an all-players fixture cannot tell them apart.
            slots: vec![
                slot(1, true, Some("Al"), true),
                slot(2, false, None, false),
                slot(3, true, None, false),
            ],
            groups: vec![pahoa_room::tracker::TrackerGroup {
                slot: 9,
                name: "Links".to_string(),
                members: vec![1, 3],
            }],
            datapackage: vec![
                ("Archipelago".to_string(), Some("abc123".to_string())),
                ("Nothing".to_string(), None),
            ],
            total_checks: vec![(0, 7)],
        };

        assert_eq!(
            String::from_utf8(serde_json::to_vec(&Live(&data)).unwrap()).unwrap(),
            String::from_utf8(serde_json::to_vec(&tracker(&data)).unwrap()).unwrap(),
            "the live document drifted from its reference rendering"
        );
        assert_eq!(
            String::from_utf8(serde_json::to_vec(&StaticDoc(&data)).unwrap()).unwrap(),
            String::from_utf8(serde_json::to_vec(&static_tracker(&data)).unwrap()).unwrap(),
            "the static document drifted from its reference rendering"
        );
    }

    /// Resident set size in bytes, from `/proc/self/status`.
    ///
    /// RSS and not an allocation count, because the question this answers is
    /// what the *container* sees: a room is OOM-killed on RSS, and an
    /// allocator holding freed pages counts against it exactly as live data
    /// does.
    fn rss() -> usize {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("VmRSS:"))
                    .and_then(|v| v.split_whitespace().next().map(str::to_string))
            })
            .and_then(|kb| kb.parse::<usize>().ok())
            .map(|kb| kb * 1024)
            .unwrap_or(0)
    }

    /// A snapshot shaped like the room that was being OOM-killed: 204 slots,
    /// 133k locations between them, and nearly all of them checked.
    fn big_room() -> TrackerData {
        use pahoa_multidata::ClientStatus;
        use std::collections::HashSet;
        use std::sync::Arc;

        const SLOTS: u32 = 204;
        const PER_SLOT: i64 = 653; // 204 * 653 = 133,212

        let slots = (1..=SLOTS)
            .map(|slot| {
                let base = i64::from(slot) * 100_000;
                // 121k of 133k checked, the ratio the room had reached.
                let checked = (PER_SLOT * 121) / 133;
                pahoa_room::tracker::TrackerSlot {
                    team: 0,
                    slot,
                    game: format!("Game {slot}"),
                    alias: None,
                    status: ClientStatus::Playing,
                    total_locations: PER_SLOT as usize,
                    playing: true,
                    checks: Arc::new((0..checked).map(|i| base + i).collect::<HashSet<_>>()),
                    items_received: Arc::new(
                        (0..checked)
                            .map(|i| pahoa_proto::NetworkItem {
                                item: base + i,
                                location: base + i,
                                player: slot,
                                flags: 0,
                            })
                            .collect(),
                    ),
                    hints: Arc::new(Vec::new()),
                    last_activity: Some(1_787_000_000.0),
                    last_connection: Some(1_787_000_000.0),
                }
            })
            .collect();

        TrackerData {
            slots,
            groups: Vec::new(),
            datapackage: Vec::new(),
            total_checks: vec![(0, 121_000)],
        }
    }

    /// **What one `/api/tracker` render costs, and how concurrent ones stack.**
    ///
    /// Ignored by default: it allocates hundreds of megabytes on purpose and
    /// measures the machine it runs on, so it is a tool rather than a gate.
    /// Run it with `cargo test -p pahoa-net render_cost -- --ignored --nocapture`.
    ///
    /// Reported from int-k8s as 80-100 MiB of RSS per request on a 441.6 MiB
    /// container, against a baseline of 235-280 MiB, five OOM kills in two
    /// days. No kill was captured in a scrape, so the mechanism was inferred;
    /// this is where it gets measured instead.
    #[test]
    #[ignore = "measures memory, allocates hundreds of MiB; run deliberately"]
    fn render_cost() {
        let data = big_room();
        let items: usize = data.slots.iter().map(|s| s.items_received.len()).sum();
        let checks: usize = data.slots.iter().map(|s| s.checks.len()).sum();
        eprintln!(
            "snapshot: {} slots, {checks} checks, {items} items received",
            data.slots.len()
        );

        for concurrency in [1usize, 2, 4] {
            let before = rss();
            let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(before));

            std::thread::scope(|scope| {
                for _ in 0..concurrency {
                    let data = &data;
                    let peak = std::sync::Arc::clone(&peak);
                    scope.spawn(move || {
                        // The serving path exactly: straight from the snapshot,
                        // no `Value` in between.
                        let bytes = serde_json::to_vec(&Live(data)).expect("renders");
                        peak.fetch_max(rss(), std::sync::atomic::Ordering::Relaxed);
                        // Held until after the sample, so the measurement sees
                        // the buffer the response will be built from.
                        std::hint::black_box(&bytes);
                    });
                }
            });

            let peak = peak.load(std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "concurrency {concurrency}: {:.1} MiB before, {:.1} MiB peak, \
                 delta {:.1} MiB ({:.1} MiB per render)",
                before as f64 / 1_048_576.0,
                peak as f64 / 1_048_576.0,
                (peak - before) as f64 / 1_048_576.0,
                (peak - before) as f64 / 1_048_576.0 / concurrency as f64,
            );
        }
    }

    #[test]
    fn timestamps_match_the_references_rfc_1123() {
        // The exact string from a live archipelago.gg tracker document, at the
        // instant it names.
        assert_eq!(at(1_786_990_929.0), json!("Mon, 17 Aug 2026 18:22:09 GMT"));
        assert_eq!(at(0.0), json!("Thu, 01 Jan 1970 00:00:00 GMT"));
        // A leap day, and every weekday around it.
        assert_eq!(at(1_709_164_800.0), json!("Thu, 29 Feb 2024 00:00:00 GMT"));
        assert_eq!(at(1_709_251_200.0), json!("Fri, 01 Mar 2024 00:00:00 GMT"));
    }

    /// Null, never a zero timestamp: "has not connected" is not "connected at
    /// the epoch", and a tracker renders the two very differently.
    #[test]
    fn a_slot_that_has_not_acted_reports_null() {
        assert_eq!(rfc1123(None), Value::Null);
    }

    #[test]
    fn items_and_hints_are_arrays_in_declaration_order() {
        let i = pahoa_proto::NetworkItem {
            item: 80001,
            location: 16_871_244_510,
            player: 71,
            flags: 1,
        };
        assert_eq!(item(&i), json!([80001, 16_871_244_510i64, 71, 1]));

        let h = pahoa_multidata::Hint {
            receiving_player: 1,
            finding_player: 85,
            location: 641,
            item: 80000,
            found: true,
            entrance: String::new(),
            item_flags: 1,
            status: pahoa_multidata::HintStatus::Found,
        };
        // Byte for byte what a live tracker document contains.
        assert_eq!(hint(&h), json!([1, 85, 641, 80000, true, "", 1, 40]));
    }
}
