//! The room state machine.
//!
//! Owns everything mutable about a live multiworld and produces outbound
//! packets through an [`EffectSink`]. No sockets, no clock beyond what callers
//! pass in, no async.

mod admin;
mod commands;
mod server_commands;

pub use admin::{AdminCommand, AdminOutcome, SEND_MULTIPLE_LIMIT};

use crate::conn::{Client, ConnId, FeedPolicy, non_game_verb, python_list_repr, tag_set};
use crate::datapackage::DataPackageCache;
use crate::effect::{CloseReason, EffectSink, Recipients, Trigger};
use crate::hints::HintStore;
use crate::options::RoomOptions;
use crate::save::{SaveError, Snapshot};
use pahoa_multidata::{DataPackage as NameTables, Hint, MultiData, SlotType};
use pahoa_proto::server::*;
use pahoa_proto::types::*;
use pahoa_proto::{Arg, ClientPacket, ServerPacket, client as cmd, lenient};
use pahoa_pyrandom::PyRandom;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// Server version reported in `RoomInfo`. Tracks the Archipelago release whose
/// behavior this implementation reproduces.
///
/// **A release tag, not the tip of upstream's default branch.** This was 0.6.8
/// for a while, which is what the checkout the behavior was read from calls
/// itself, but 0.6.8 is unreleased, so a client comparing against it would be
/// told the room is newer than any Archipelago that exists. The last tagged
/// release is what a client can actually reason about.
///
/// **Derived from [`pahoa_multidata::SERVER_VERSION`] rather than written out**,
/// because that crate is the one that validates a seed's `minimum_versions`
/// against it, and a host linking only the parser needs to read the number
/// without transcribing it from here. Two spellings of one version is how a
/// load-time check quietly stops matching the version on the wire.
pub const SERVER_VERSION: Version = Version::new(
    pahoa_multidata::SERVER_VERSION.major,
    pahoa_multidata::SERVER_VERSION.minor,
    pahoa_multidata::SERVER_VERSION.build,
);

/// The cross-game *link* conventions carried over `Bounce`, as
/// `(bounce tag, journal record type, the payload field naming what happened)`.
///
/// **A table rather than a branch per convention**, because the set grows and
/// the last time it grew nothing noticed: only `DeathLink` was recorded, so a
/// history could not answer "why did I get a trap I never earned", which is
/// exactly the sort of question the file exists for. A fourth convention is a
/// row here.
///
/// The server relays all `Bounce` traffic identically and none of these are
/// server semantics; what earns them a line is that a link fires on a discrete
/// game event, while a fork's own relay traffic is bounded by nothing.
///
/// **`RingLink` is deliberately not here**, though upstream counts it among the
/// conventions. It shares a running *currency balance*, so it fires on every
/// coin picked up or spent rather than on an event anybody would later ask
/// about: a continuous delta wearing a link's clothes. Journaling it buries a
/// room's real history under thousands of lines that answer no question, which
/// is the volume rule this table already turns on; it was added on the
/// symmetry with `DeathLink` and `TrapLink` and the symmetry was wrong.
/// Relaying is untouched: this table decides what is *recorded*, and RingLink
/// bounces are forwarded exactly as before.
///
/// A bounce naming two of them takes the first match, which is deterministic
/// and good enough for a combination no client sends: the payloads differ.
const LINKS: &[(&str, &str, &str)] = &[
    ("DeathLink", "deathlink", "cause"),
    ("TrapLink", "traplink", "trap_name"),
];

/// How a [`cmd::Bounce`]'s conditions are chained (`MultiServer.py:2252-2264`).
///
/// New in 0.6.8. `Legacy` is the default and what every client written before
/// it gets without asking, so the name is not a deprecation: it is the only
/// rule those clients were ever written against, and it stays exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BounceOperator {
    /// `teams and (games or slots or tags)`.
    Legacy,
    Or,
    And,
}

impl BounceOperator {
    /// `None` is the refusal, covering both an unrecognized name and a
    /// non-string: the reference reads this with `args.get("operator",
    /// "legacy")` and compares with `==`, so neither reaches its list-format
    /// check and both fall out of the same `if`/`elif` chain.
    ///
    /// Compared exactly, as the reference does: `"OR"` is not `or`.
    fn parse(arg: &pahoa_proto::Arg<String>) -> Option<Self> {
        match arg {
            pahoa_proto::Arg::Missing => Some(Self::Legacy),
            pahoa_proto::Arg::Ok(name) => match name.as_str() {
                "legacy" => Some(Self::Legacy),
                "or" => Some(Self::Or),
                "and" => Some(Self::And),
                _ => None,
            },
            pahoa_proto::Arg::Wrong => None,
        }
    }
}

/// `PrintJSON` packets per broadcast frame.
///
/// Chosen by Archipelago to sit near the compression window without producing
/// oversized frames (`MultiServer.py:1165-1167`); reproducing it keeps
/// bandwidth behavior and frame counts comparable.
const PRINT_JSON_CHUNK: usize = 140;

/// `(team, slot)`. Teams beyond 0 never occur today (the reference server only
/// ever creates team 0), but the key shape is everywhere in the protocol and
/// retrofitting it later would touch every structure, so it is kept from the start.
pub type SlotKey = (u32, u32);

/// `(team, slot, remote_items)`: the key of one of a slot's two item queues.
///
/// Two, not one, because a client that handles its own world's items locally
/// gets a different stream from one that wants everything back from the server
/// (`MultiServer.py:1126-1131`).
pub type QueueKey = (u32, u32, bool);

/// A running `!countdown`.
///
/// The reference spawns a task that sleeps a second per step
/// (`MultiServer.py:1846-1858`). Holding the state here instead keeps the room
/// clockless: it says *when* it next wants to be poked, and the transport does
/// the poking.
#[derive(Debug, Clone, Copy)]
struct Countdown {
    /// The number the next tick announces. Zero means the next tick says "GO".
    remaining: i64,
    /// Absolute time of that tick, on the same scale as [`Room::start_time`].
    next_at: f64,
}

pub struct Room {
    data: Arc<MultiData>,
    datapackage: Arc<NameTables>,
    /// The `GetDataPackage` reply, rendered once at construction.
    ///
    /// See [`DataPackageCache`] for why this is not built per request.
    served_datapackage: DataPackageCache,
    pub options: RoomOptions,

    clients: HashMap<ConnId, Client>,
    /// Connections currently authenticated to each slot. Co-op means this is a
    /// list, not a single entry.
    by_slot: HashMap<SlotKey, Vec<ConnId>>,

    /// Behind an `Arc` so [`Room::snapshot`] is a refcount bump per slot rather
    /// than a deep clone. At 2000 slots and 400k checks a deep clone is tens of
    /// milliseconds of mailbox stall on every save, however fast the disk is.
    /// Mutated through [`Arc::make_mut`]: with no save in flight the refcount is
    /// 1 and that is free, and with one in flight only the slots actually
    /// touched are cloned.
    location_checks: HashMap<SlotKey, Arc<HashSet<i64>>>,
    /// Two queues per slot, keyed on the connection's `remote_items` setting:
    /// a client that does not want its own world's items gets a different
    /// stream from one that does (`MultiServer.py:1126-1131`).
    ///
    /// `Arc` for the same reason as `location_checks`.
    received_items: HashMap<QueueKey, Arc<Vec<NetworkItem>>>,
    client_game_state: HashMap<SlotKey, ClientStatus>,
    name_aliases: HashMap<SlotKey, String>,
    /// When each slot last checked a *new* location, and when it last
    /// connected, as unix seconds. Both are what the tracker reports.
    ///
    /// Persisted, because an async routinely outlives the process serving it:
    /// a room that restarted and reported "never connected" for everyone would
    /// lose the one signal that tells an abandoned slot from an active one. The
    /// reference saves them for the same reason (`MultiServer.py:667-670`).
    activity_at: HashMap<SlotKey, f64>,
    connected_at: HashMap<SlotKey, f64>,
    hints_used: HashMap<SlotKey, i64>,
    hints: HintStore,
    /// Seeded from the seed name, exactly as the reference does at load
    /// (`MultiServer.py:535`), so hint ordering is reproducible for a seed.
    /// Its state belongs in the save.
    ///
    /// Seeded here rather than where it is first drawn from, because the draw
    /// sequence has to start from the same place the reference's does. Nothing
    /// consumes it until `!hint` picks between candidate hints.
    #[allow(dead_code)]
    rng: PyRandom,

    /// Slots granted a one-off release by an administrator, over and above
    /// what `release_mode` allows.
    allow_releases: HashSet<SlotKey>,
    /// Send and receive filters, per slot, plus the room-wide default under
    /// [`Room::ROOM_FILTER`].
    ///
    /// A slot's own filter **replaces** the room's rather than adding to it, so
    /// "everyone is thinned except this one slot" is expressible without a
    /// negation in the rule language: give that slot a filter of its own. See
    /// [`Room::filter_for`].
    filters: HashMap<String, crate::filter::Filter>,
    /// Randomness for sampling rules, kept away from [`Room::rng`]: that one
    /// is the hint PRNG, is saved, and is pinned byte for byte against a real
    /// `MultiServer.Context`. Drawing from it here would move hint selection.
    sampler: crate::filter::Sampler,
    /// Slots an administrator has barred from connecting.
    ///
    /// Orthogonal to every password mode rather than a fourth one: locking is
    /// about *this slot* and takes effect whether the room has no password, a
    /// room-wide one, or per-slot ones. It bars new logins only: connections
    /// already open are untouched, because ejecting someone and refusing their
    /// next attempt are different decisions and an administrator should be able
    /// to make them separately. `kick` is the other half.
    locked_slots: HashSet<SlotKey>,
    /// Which members of each item-link group have collected, so the group's own
    /// slot collects once they all have (`MultiServer.py:1113-1118`).
    group_collected: HashMap<u32, HashSet<u32>>,
    /// The running `!countdown`, if any.
    countdown: Option<Countdown>,

    /// The one connection logged in through `!admin login`, if any.
    ///
    /// **One at a time**, replacing rather than accumulating, because the
    /// reference keeps a single `commandprocessor.client` and a second login
    /// simply overwrites the first (`MultiServer.py:1477`).
    ///
    /// Deliberately not persisted and not part of a snapshot: it names a live
    /// connection, and a `ConnId` from a previous process means nothing. A room
    /// that restarts has no administrator until someone logs in again, which is
    /// the same thing the reference does by holding a client object.
    admin_conn: Option<ConnId>,

    /// Free-form client key-value store.
    ///
    /// `Arc` per value for the snapshot's sake, as above. No `make_mut` is ever
    /// needed here: `Set` computes a fresh value and replaces the entry, so a
    /// snapshot's `Arc` is never the one being written through.
    stored_data: HashMap<String, Arc<Value>>,
    /// Who to notify when a key changes.
    stored_data_subscriptions: HashMap<String, HashSet<ConnId>>,
    /// Running total of [`Room::stored_data_bytes`].
    ///
    /// Kept incrementally rather than measured on demand, because the read side
    /// is a metrics scrape on a schedule and the write side already has both
    /// values in hand. Walking the map every fifteen seconds would put a cost
    /// proportional to the whole store on the actor task, which is the one
    /// thing this number exists to warn about.
    stored_data_bytes: u64,

    /// Server start time, reported in `RoomInfo.time` for DeathLink sync.
    pub start_time: f64,
    /// The last time the transport reported through [`Room::tick`].
    ///
    /// The room has no clock of its own (that is what lets a 400k-location
    /// release run in a synchronous test), so anything time-dependent reads
    /// this instead. It only has to be roughly current, and the transport
    /// refreshes it on every batch it processes.
    clock: f64,
}

impl Room {
    pub fn new(
        data: Arc<MultiData>,
        datapackage: Arc<NameTables>,
        options: RoomOptions,
        start_time: f64,
    ) -> Self {
        let teams = data.teams();

        let mut client_game_state = HashMap::new();
        // Slots that are not exactly `player` (spectators and item-link groups)
        // count as finished the moment the room loads, so they never block a
        // team-completion check (`MultiServer.py:551-555`). Per team, exactly as
        // the reference's `for team in self.clients` does; its loop happens to
        // have one iteration because its team set is hardcoded.
        for (slot, info) in &data.slot_info {
            if info.slot_type.always_goal() {
                for team in teams.clone() {
                    client_game_state.insert((team, *slot), ClientStatus::Goal);
                }
            }
        }

        // Hints baked into the seed: placed by the generator, not bought.
        //
        // **Given to every team**, where the reference writes only `self.hints[0,
        // slot]` (`MultiServer.py:548`). That line is unreachable at team 1 for
        // the same reason everything else here is, and the alternative reading
        // (that a second team starts without the hints the generator placed)
        // would make the seed play differently for them. Each team plays the
        // same multiworld, so each team starts from the same hints.
        let mut hints = HintStore::default();
        for (slot, seeded) in &data.precollected_hints {
            for hint in seeded {
                for team in teams.clone() {
                    hints.upsert((team, *slot), hint.clone());
                }
            }
        }

        let rng = PyRandom::seed_str(&data.seed_name);
        let served_datapackage = DataPackageCache::build(&datapackage);

        Self {
            data,
            datapackage,
            served_datapackage,
            options,
            clients: HashMap::new(),
            by_slot: HashMap::new(),
            location_checks: HashMap::new(),
            received_items: HashMap::new(),
            client_game_state,
            name_aliases: HashMap::new(),
            activity_at: HashMap::new(),
            connected_at: HashMap::new(),
            hints_used: HashMap::new(),
            hints,
            rng,
            allow_releases: HashSet::new(),
            locked_slots: HashSet::new(),
            filters: HashMap::new(),
            // Seeded from the room's start time: nothing differential depends
            // on these draws, and a filter is statistical rather than
            // reproducible, so this is not saved.
            sampler: crate::filter::Sampler::new(start_time.to_bits()),
            group_collected: HashMap::new(),
            countdown: None,
            admin_conn: None,
            stored_data: HashMap::new(),
            stored_data_subscriptions: HashMap::new(),
            stored_data_bytes: 0,
            start_time,
            clock: start_time,
        }
    }

    pub fn multidata(&self) -> &MultiData {
        &self.data
    }

    /// The seed, shared. Immutable, so a caller off the actor can hold it and
    /// describe the room without asking the actor anything.
    pub fn multidata_arc(&self) -> Arc<MultiData> {
        Arc::clone(&self.data)
    }

    /// The merged name tables. Immutable and shared, so callers off the actor
    /// can hold it.
    pub fn datapackage(&self) -> &Arc<NameTables> {
        &self.datapackage
    }

    pub fn client(&self, conn: ConnId) -> Option<&Client> {
        self.clients.get(&conn)
    }

    // --- lifecycle -------------------------------------------------------

    /// A socket connected. Archipelago sends `RoomInfo` immediately, before any
    /// authentication (`MultiServer.py:921-940`).
    pub fn on_connect(&mut self, conn: ConnId, out: &mut dyn EffectSink) {
        self.on_connect_with_feed(conn, FeedPolicy::Full, out);
    }

    /// As [`Room::on_connect`], for a connection whose feed policy is decided by
    /// the port it arrived on.
    pub fn on_connect_with_feed(
        &mut self,
        conn: ConnId,
        feed: FeedPolicy,
        out: &mut dyn EffectSink,
    ) {
        self.clients.insert(conn, Client::with_feed(conn, feed));
        out.send(conn, &[ServerPacket::RoomInfo(self.room_info())]);
    }

    /// `reason` is how the connection ended, in the words of whichever task
    /// decided it, recorded so a history can tell "this player quit" from
    /// "this player's connection died", which are otherwise the same line.
    pub fn on_disconnect(&mut self, conn: ConnId, reason: &str, out: &mut dyn EffectSink) {
        // Before the `auth` guard below, and unconditionally: an administrator
        // that has gone away must not leave the room holding a `ConnId` that
        // now names nothing. The reference keeps a client object here and never
        // clears it on disconnect, so its `output()` writes into a dead socket;
        // there is no reason to reproduce that.
        if self.admin_conn == Some(conn) {
            self.admin_conn = None;
        }
        let Some(client) = self.clients.remove(&conn) else {
            return;
        };
        if !client.auth {
            return;
        }

        let key = (client.team, client.slot);
        if let Some(conns) = self.by_slot.get_mut(&key) {
            conns.retain(|c| *c != conn);
        }
        // Python relies on a WeakSet and garbage collection for this; pruning
        // explicitly is the same effect without the GC timing dependency.
        for subscribers in self.stored_data_subscriptions.values_mut() {
            subscribers.remove(&conn);
        }

        // Only the *status reset* waits for the slot to be empty
        // (`MultiServer.py:990-993`). The announcement does not: the reference
        // broadcasts it for every departing connection, outside that guard.
        // Having it inside meant a slot with a game and a tracker attached said
        // nothing at all when one of them went away.
        if self.by_slot.get(&key).is_none_or(Vec::is_empty) {
            self.client_game_state
                .entry(key)
                .and_modify(|s| {
                    if *s != ClientStatus::Goal {
                        *s = ClientStatus::Unknown;
                    }
                })
                .or_insert(ClientStatus::Unknown);
        }

        // `MultiServer.py:1001-1006`. A non-game client "stopped tracking"
        // rather than "left", so the verb is a phrase and not a parenthetical.
        let verb = match non_game_verb(&client.tags) {
            Some(v) => format!("stopped {v}"),
            None => "left".to_string(),
        };
        let text = format!(
            "{} (Team #{}) has {verb} the game. Client({}), {}.",
            self.slot_alias(key),
            client.team + 1,
            client.version,
            python_list_repr(&client.tags),
        );
        // Attributable to one slot, so a scoped feed wants it only for itself.
        out.broadcast(
            Recipients::AllTextAbout(key),
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::Part),
                team: Some(client.team),
                slot: Some(client.slot),
                ..Default::default()
            })],
        );

        // After the `by_slot` prune above, so `slot_empty` answers "is this
        // slot dark now" rather than "was it dark before this one left", which
        // would be false for every departure and true for none.
        out.journal_event(crate::effect::JournalEvent::disconnected(
            self.clock,
            key,
            &self.slot_alias(key),
            &client.tags,
            self.by_slot.get(&key).is_none_or(Vec::is_empty),
            reason,
        ));
    }

    // --- packet dispatch -------------------------------------------------

    pub fn handle(&mut self, conn: ConnId, packet: ClientPacket, out: &mut dyn EffectSink) {
        let authed = self.clients.get(&conn).is_some_and(|c| c.auth);

        // Before authentication only Connect and GetDataPackage are processed.
        // Everything else falls through Python's `elif client.auth:` chain and
        // is silently ignored, not refused (`MultiServer.py:1963`).
        if !authed && !packet.allowed_before_auth() {
            return;
        }

        // **Filtered before dispatch, so a dropped message never happened.**
        // An out-of-spec packet that should not be relayed is one the room must
        // not act on either, and anything downstream (the journal, the
        // datastore, the bounce fan-out) sits behind this point. Only kinds a
        // rule can name are consulted, so a room with no filters pays one
        // lookup that misses.
        if authed
            && let Some(key) = self.clients.get(&conn).map(|c| (c.team, c.slot))
            && let Some((kind, labels)) = from_slot_kind(&packet)
            && self.filters_from_slot(
                key,
                kind,
                &labels.iter().map(String::as_str).collect::<Vec<_>>(),
            )
        {
            tracing::debug!(%conn, kind = kind.as_text(), ?labels, "filtered a message the slot sent");
            return;
        }

        match packet {
            ClientPacket::Connect(c) => self.handle_connect(conn, *c, out),
            ClientPacket::GetDataPackage(g) => self.handle_get_datapackage(conn, g, out),
            ClientPacket::Sync => self.handle_sync(conn, out),
            ClientPacket::LocationChecks(l) => self.handle_location_checks(conn, l, out),
            ClientPacket::StatusUpdate(s) => self.handle_status_update(conn, s, out),
            ClientPacket::ConnectUpdate(u) => self.handle_connect_update(conn, u, out),
            ClientPacket::Get(g, raw) => self.handle_get(conn, g, raw, out),
            ClientPacket::Set(s, raw) => self.handle_set(conn, *s, raw, out),
            ClientPacket::SetNotify(s) => self.handle_set_notify(conn, s, out),
            ClientPacket::Bounce(b, raw) => self.handle_bounce(conn, b, raw, out),
            ClientPacket::LocationScouts(s) => self.handle_location_scouts(conn, s, out),
            ClientPacket::CreateHints(c) => self.handle_create_hints(conn, c, out),
            ClientPacket::UpdateHint(u) => self.handle_update_hint(conn, u, out),
            ClientPacket::Say(s) => self.handle_say(conn, s, out),
        }
    }

    /// Refuse a command's arguments without dropping the connection.
    fn bad_arguments(&self, conn: ConnId, cmd: &str, text: String, out: &mut dyn EffectSink) {
        out.send(
            conn,
            &[ServerPacket::InvalidPacket(InvalidPacket {
                problem_type: "arguments".into(),
                original_cmd: Some(cmd.to_string()),
                text,
            })],
        );
    }

    /// Drop the connection, reproducing a handler that raises in the reference.
    ///
    /// `process_client_cmd` is called inside the socket's read loop with no
    /// per-command guard, so an exception unwinds to `server()`'s handler and
    /// the client is disconnected (`MultiServer.py:900-917`).
    fn protocol_error(&self, conn: ConnId, text: String, out: &mut dyn EffectSink) {
        out.close(conn, CloseReason::ProtocolError(text));
    }

    // --- Connect ---------------------------------------------------------

    fn handle_connect(&mut self, conn: ConnId, args: cmd::Connect, out: &mut dyn EffectSink) {
        // The reference's one precondition, ahead of everything else
        // (`MultiServer.py:1904-1907`): `password` present and a string or
        // null, `game` present. Both are answered, not closed on, and note
        // `game` is only checked for *presence*, so a non-string one carries on
        // to be compared below.
        if args.password.is_bad() || matches!(args.game, Arg::Missing) {
            self.bad_arguments(conn, "Connect", "Connect".into(), out);
            return;
        }
        let password = args.password.as_ok().and_then(Option::as_deref);
        let game = args.game.as_ok().and_then(Option::as_deref);
        // A present name of the wrong type is not an error of its own: it
        // simply matches no slot, which is `InvalidSlot`.
        let name = args.name.as_ok().map(String::as_str);

        let mut errors: Vec<ConnectionRefusedReason> = Vec::new();

        // The room-wide password can be checked before anything about the
        // client is known. A per-slot one cannot, so it waits until the name has
        // resolved, below.
        if !crate::secret::ct_eq_opt(self.options.password.as_deref(), password) {
            errors.push(ConnectionRefusedReason::InvalidPassword);
        }

        let resolved = name.and_then(|n| self.data.connect_names.get(n)).copied();
        let mut items_handling = ItemsHandling::new(0).expect("0 is valid");

        match resolved {
            None => errors.push(ConnectionRefusedReason::InvalidSlot),
            Some((team, slot)) => {
                // A lock is not a password mode, so it is checked here rather
                // than beside them: it applies with no password configured, and
                // it applies to somebody holding the correct one. Paired with
                // `InvalidSlot` because the protocol has no reason of its own.
                // See `ConnectionRefusedReason::SlotLocked` for why that pairing
                // and not the bare reason.
                if self.locked_slots.contains(&(team, slot)) {
                    errors.push(ConnectionRefusedReason::InvalidSlot);
                    errors.push(ConnectionRefusedReason::SlotLocked);
                }

                // Now that the slot is known, its own password applies. A slot
                // absent from the map has none. Pushed as the same
                // `InvalidPassword` the room-wide check uses, so which of the
                // two modes is in force is not something a caller can probe.
                // Fails **closed**: with the mode in force, a slot missing from
                // the map is refused rather than admitted. The map says who
                // holds a key, not who needs one, so an incomplete map locks
                // a slot out instead of leaving it the one open door, and
                // clearing a password is a way to bar a slot mid-async.
                if let Some(slot_passwords) = &self.options.slot_passwords {
                    let expected = slot_passwords.get(&slot).map(String::as_str);
                    let ok = expected
                        .is_some_and(|expected| crate::secret::ct_eq_opt(Some(expected), password));
                    if !ok {
                        errors.push(ConnectionRefusedReason::InvalidPassword);
                    }
                }

                // A present but non-string game is truthy in Python, so it
                // never opens the game-less tracker path, and it equals no
                // game name. `Arg::Wrong` reproduces both halves.
                let ignore_game = match &args.game {
                    Arg::Wrong => false,
                    g => Client::ignores_game(g.as_ok().unwrap_or(&None), &args.tags),
                };
                let expected_game = self.slot_game(slot);

                if !ignore_game && game != Some(expected_game.as_str()) {
                    errors.push(ConnectionRefusedReason::InvalidGame);
                }

                // A game-less tracker is held only to the global floor; a real
                // player is held to its slot's floor (`MultiServer.py:1888-1890`).
                let minver = if ignore_game {
                    Version::from(pahoa_multidata::MIN_CLIENT_VERSION)
                } else {
                    Version::from(self.data.min_client_version(slot))
                };
                if minver > args.version {
                    errors.push(ConnectionRefusedReason::IncompatibleVersion);
                }

                // A wrong type is the same refusal as a bad flag combination,
                // not a decode failure: it reaches the reference's setter,
                // whose `value & 0b001` raises `TypeError` into the `except`
                // that adds `InvalidItemsHandling` (`MultiServer.py:1927-1930`).
                match args.items_handling.as_ok().map(|b| ItemsHandling::new(b.0)) {
                    Some(Ok(h)) => items_handling = h,
                    Some(Err(_)) | None => {
                        errors.push(ConnectionRefusedReason::InvalidItemsHandling)
                    }
                }
            }
        }

        // Tournament mode demands an exact match, not merely a new-enough client.
        if self.options.compatibility == 0 && args.version != SERVER_VERSION {
            errors.push(ConnectionRefusedReason::IncompatibleVersion);
        }

        if !errors.is_empty() {
            // Python accumulates into a set, so its order is arbitrary; ours is
            // deterministic, and duplicates are removed to match set semantics.
            errors.dedup();
            // The reference logs this at info (`MultiServer.py:1902`) and it
            // earns the level: a refusal is the one failure a player cannot
            // diagnose from their own side, and "wrong game" reads very
            // differently from "wrong password" to whoever is being asked why
            // they cannot get in. The password itself is not among the fields.
            tracing::info!(
                %conn,
                name = name.unwrap_or("-"),
                game = game.unwrap_or("-"),
                version = %args.version,
                reasons = ?errors,
                "connection refused"
            );
            out.send(
                conn,
                &[ServerPacket::ConnectionRefused(ConnectionRefused {
                    errors,
                })],
            );
            return;
        }

        let (team, slot) = resolved.expect("no errors means the slot resolved");
        let key = (team, slot);

        let was_authed = {
            let client = self
                .clients
                .get_mut(&conn)
                .expect("connection is registered");
            let previously = client.auth;
            let moved = previously && (client.team != team || client.slot != slot);

            if previously {
                let old = (client.team, client.slot);
                if let Some(conns) = self.by_slot.get_mut(&old) {
                    conns.retain(|c| *c != conn);
                }
            }

            client.team = team;
            client.slot = slot;
            client.version = args.version;
            client.items_handling = items_handling;
            client.apply_tags(args.tags.clone());
            // Swapping slot re-announces the join; reconnecting to the same slot
            // does not (`MultiServer.py:1906-1909`).
            if moved {
                client.auth = false;
            }
            client.auth
        };

        self.by_slot.entry(key).or_default().push(conn);
        self.connected_at.insert(key, self.clock);
        self.client_game_state
            .entry(key)
            .or_insert(ClientStatus::Connected);

        let mut reply = Vec::with_capacity(2);

        let slot_data = if args.slot_data {
            self.slot_data_json(slot)
        } else {
            None
        };

        reply.push(ServerPacket::Connected(Box::new(Connected {
            team,
            slot,
            players: self.players_package(),
            missing_locations: self.missing_locations(key),
            checked_locations: self.checked_locations(key),
            slot_info: self.slot_info_package(),
            hint_points: self.slot_points(key),
            slot_data,
        })));

        let client = &self.clients[&conn];
        if !client.items_handling.no_items() {
            let items = self.items_for(conn);
            if !items.is_empty() {
                let len = items.len();
                reply.push(ServerPacket::ReceivedItems(ReceivedItems {
                    index: 0,
                    items,
                }));
                self.clients.get_mut(&conn).expect("registered").send_index = len;
            }
        }

        // **`Connected` goes out before the join announcement, and the
        // reference's source order says the opposite.**
        //
        // `MultiServer.py:1936-1939` calls `on_client_joined` (which broadcasts
        // the join and notifies the tutorial line) and only then
        // `await ctx.send_msgs(client, reply)`. Copying that order verbatim is
        // wrong, because it is not the order the reference *delivers* in. Both
        // of those notifications go out through `async_start`, which is
        // `asyncio.create_task`: fire-and-forget, and a created task cannot run
        // until the current coroutine yields. The awaited `send_msgs` runs
        // inline and reaches `socket.send` first, so `Connected` is on the wire
        // before either task starts.
        //
        // pahoa's sink has no such asymmetry (everything it is handed is
        // dispatched in the order it was handed over), so reproducing the
        // source order reproduced the *opposite* wire order, and a client that
        // requires `Connected` to answer `Connect` sees a `PrintJSON` instead
        // and drops the connection. Most clients tolerate it; depending on the
        // reference's behavior is not a bug on their side.
        // **Membership before the reply, and the reply before the
        // announcement.** These are two different orderings because they are
        // two different channels: `membership_changed` and the filter push are
        // control messages to the transport and put nothing on the wire, while
        // `announce_join` is a broadcast that does.
        //
        // Telling the transport first costs nothing on the wire and buys two
        // things. The transport filters broadcasts on its own copy of `auth`,
        // so a late update leaves the joining client out of its own join
        // message; and until it knows the slot, everything it delivers is
        // attributed to no slot at all, which would put `Connected`, the
        // largest packet a slot ever receives, in the pre-auth bucket rather
        // than the slot's. On a 2000-slot seed that packet carries every slot's
        // info, so the misattribution is most of the traffic, not a rounding
        // error.
        //
        // Nothing between here and the reply broadcasts, so moving this earlier
        // cannot reach a connection that was not going to be reached.
        if !was_authed {
            self.clients.get_mut(&conn).expect("registered").auth = true;
            let client = &self.clients[&conn];
            out.membership_changed(conn, true, client.no_text, Some((client.team, client.slot)));
            // A slot filtering its own joins should not receive the one for
            // this connection. Safe ahead of the reply too: `Connected` and
            // `ReceivedItems` are both unfilterable, so no rule can name them.
            self.push_filter(conn, out);
        }

        out.send(conn, &reply);

        if !was_authed {
            self.announce_join(conn, out);
        }
    }

    fn announce_join(&self, conn: ConnId, out: &mut dyn EffectSink) {
        let client = &self.clients[&conn];
        let key = (client.team, client.slot);
        // Here rather than beside the `auth` flip, because this is the one
        // place that runs exactly once per authenticated connection: the flip
        // above it also fires for a reconnecting `ConnectUpdate`.
        out.journal_event(crate::effect::JournalEvent::connected(
            self.clock,
            key,
            &self.slot_alias(key),
            &self.slot_game(client.slot),
            &client.version.to_string(),
            &client.tags,
        ));
        let verb = non_game_verb(&client.tags).unwrap_or("playing");
        // `MultiServer.py:972-976`, verbatim. Every part of the shape matters
        // because players read it: the parenthesized field is the *team*, the
        // verb precedes the game, and the trailing field is the tag list.
        let text = format!(
            "{} (Team #{}) {verb} {} has joined. Client({}), {}.",
            self.slot_alias(key),
            client.team + 1,
            self.slot_game(client.slot),
            client.version,
            python_list_repr(&client.tags),
        );
        // As with a part: a scoped feed hears about its own slot joining, not
        // about the other two thousand.
        out.broadcast(
            Recipients::AllTextAbout(key),
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::Join),
                team: Some(client.team),
                slot: Some(client.slot),
                tags: Some(client.tags.clone()),
                ..Default::default()
            })],
        );

        // The reference follows every join with this, privately
        // (`MultiServer.py:977-982`). It is how a player discovers `!help`
        // exists at all, so its absence is a functional gap, not a cosmetic one.
        out.send(
            conn,
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(
                    "Now that you are connected, you can use !help to list commands \
                     to run via the server. If your client supports it, you may have \
                     additional local commands you can list with /help."
                        .to_string(),
                )],
                print_type: Some(PrintJsonType::Tutorial),
                ..Default::default()
            })],
        );
    }

    fn handle_connect_update(
        &mut self,
        conn: ConnId,
        args: cmd::ConnectUpdate,
        out: &mut dyn EffectSink,
    ) {
        let mut resend = false;
        // Captured before `apply_tags` overwrites them, and only compared:
        // a tracker sends `ConnectUpdate` routinely and most of those change
        // nothing at all.
        let mut retagged: Option<(SlotKey, Vec<String>, Vec<String>)> = None;
        {
            let Some(client) = self.clients.get_mut(&conn) else {
                return;
            };
            // Absent *or* null means "leave it alone"
            // (`args.get('items_handling', None) is not None`); a wrong type
            // joins the bad-flags case, which the reference answers rather
            // than closing on (`MultiServer.py:2005-2020`).
            let bits = match &args.items_handling {
                Arg::Missing | Arg::Ok(None) => None,
                Arg::Ok(Some(b)) => Some(Ok(b.0)),
                Arg::Wrong => Some(Err(())),
            };
            if let Some(bits) = bits {
                match bits.and_then(|b| ItemsHandling::new(b).map_err(|_| ())) {
                    Ok(h) => {
                        if h != client.items_handling {
                            client.items_handling = h;
                            resend = true;
                        }
                    }
                    Err(()) => {
                        out.send(
                            conn,
                            &[ServerPacket::InvalidPacket(InvalidPacket {
                                problem_type: "arguments".into(),
                                original_cmd: Some("ConnectUpdate".into()),
                                text: "Invalid items_handling flag combination".into(),
                            })],
                        );
                        return;
                    }
                }
            }
            if let Some(tags) = args.tags {
                // Compared as *sets*, which is what the reference does
                // (`MultiServer.py:2025`). A client that reorders its tags or
                // repeats one has changed nothing, and a tracker that resends
                // the same list on a timer must not put a line in every
                // player's chat for it.
                if tag_set(&tags) != tag_set(&client.tags) {
                    retagged = Some((
                        (client.team, client.slot),
                        client.tags.clone(),
                        tags.clone(),
                    ));
                }
                client.apply_tags(tags);
            }
        }

        if let Some((key, from, to)) = retagged {
            out.journal_event(crate::effect::JournalEvent::tags_changed(
                self.clock,
                key,
                &self.slot_alias(key),
                &from,
                &to,
            ));
            self.announce_tags_changed(conn, key, &from, &to, out);
        }

        // Changing items_handling restarts the item stream from zero, because
        // the client is now asking for a different set (`MultiServer.py:1975-1978`).
        if resend {
            self.resend_all_items(conn, out);
        }
    }

    /// Say that a slot's tags changed (`MultiServer.py:2026-2033`).
    ///
    /// **This is the only evidence a player has that a `ConnectUpdate` landed.**
    /// The server sends no reply to one, so with the announcement missing (as
    /// it was) a client toggling `DeathLink` saw exactly as much as a client
    /// whose packet had been dropped on the floor. That is what the report
    /// behind this described: "any tag updates are getting dropped / ignored".
    ///
    /// The membership push is ordering, not repair. `no_text` is *derived* from
    /// the tags ([`Client::apply_tags`]) and the transport keeps its own copy to
    /// decide who a text broadcast reaches; the actor already re-pushes that
    /// copy after every batch of inbound packets, so it does not go stale. What
    /// it does not do is push it *before* the announcement this method queues,
    /// which is a race a client that has just dropped `NoText` would lose: it
    /// would miss its own change. The join path states the same rule at length
    /// for the same reason.
    fn announce_tags_changed(
        &self,
        conn: ConnId,
        key: SlotKey,
        from: &[String],
        to: &[String],
        out: &mut dyn EffectSink,
    ) {
        let client = &self.clients[&conn];
        out.membership_changed(conn, true, client.no_text, Some(key));
        // `MultiServer.py:2031-2033`, verbatim, including rendering the two
        // tag lists the way Python's `repr` does, since this is a line players
        // read next to the join message that uses the same spelling.
        let text = format!(
            "{} (Team #{}) has changed tags from {} to {}.",
            self.slot_alias(key),
            key.0 + 1,
            python_list_repr(from),
            python_list_repr(to),
        );
        // Scoped as a join is: a filtered feed hears about its own slot
        // retagging, not about the other two thousand.
        out.broadcast(
            Recipients::AllTextAbout(key),
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::TagsChanged),
                team: Some(key.0),
                slot: Some(key.1),
                tags: Some(to.to_vec()),
                ..Default::default()
            })],
        );
    }

    fn handle_sync(&mut self, conn: ConnId, out: &mut dyn EffectSink) {
        self.resend_all_items(conn, out);
    }

    fn resend_all_items(&mut self, conn: ConnId, out: &mut dyn EffectSink) {
        let Some(client) = self.clients.get(&conn) else {
            return;
        };
        if client.items_handling.no_items() {
            return;
        }
        let items = self.items_for(conn);
        let len = items.len();
        out.send(
            conn,
            &[ServerPacket::ReceivedItems(ReceivedItems {
                index: 0,
                items,
            })],
        );
        if let Some(c) = self.clients.get_mut(&conn) {
            c.send_index = len;
        }
    }

    fn handle_get_datapackage(
        &mut self,
        conn: ConnId,
        args: cmd::GetDataPackage,
        out: &mut dyn EffectSink,
    ) {
        // **An absent `games` selects nothing, and so does an empty one.**
        //
        // Both the whole-package fallback and the `exclusions` filter were
        // dropped in 0.6.8 (`MultiServer.py:2026-2031`, by way of commit
        // 5442df64: "the back compat for GetDataPackage without games was
        // finally dropped"). What is left is a set intersection against
        // `args.get("games", [])`, which for a request that names nothing is
        // an intersection with the empty set.
        //
        // The protocol doc was not updated and still calls `games` merely
        // optional, so this reads like a bug and is not one: it is a removal
        // upstream had been planning, and `exclusions` had carried its own
        // removal TODO since 0.5.0. A client that asked for everything by
        // asking for nothing now has to name what it wants, which on a
        // hundred-game room is the difference between a 7 MB reply and a
        // small one.
        let wanted: Vec<&str> = args.games.iter().flatten().map(String::as_str).collect();

        out.send(
            conn,
            &[ServerPacket::DataPackage(DataPackage {
                data: self.served_datapackage.select(&wanted),
            })],
        );
    }

    // --- data storage ----------------------------------------------------

    /// Keys beginning `_read_` are computed views of room state rather than
    /// stored values, and cannot be written (`MultiServer.py:498-577`).
    const READ_PREFIX: &'static str = "_read_";

    /// Resolve a `_read_*` key. `None` means the key names nothing.
    fn read_data(&self, key: &str) -> Option<Value> {
        let name = key.strip_prefix(Self::READ_PREFIX)?;

        if name == "race_mode" {
            return Some(Value::from(u8::from(self.data.race_mode)));
        }
        if let Some(rest) = name.strip_prefix("slot_data_") {
            let slot: u32 = rest.parse().ok()?;
            return Some(match self.slot_data_json(slot) {
                Some(raw) => serde_json::from_str(raw.get()).unwrap_or(Value::Null),
                None => Value::Null,
            });
        }
        if let Some(rest) = name.strip_prefix("client_status_") {
            let key = self.read_key(rest)?;
            return Some(Value::from(self.status(key) as u8));
        }
        if let Some(rest) = name.strip_prefix("item_name_groups_") {
            return Some(groups_to_json(
                self.datapackage
                    .get(rest)
                    .map(|n| &n.package.item_name_groups),
            ));
        }
        if let Some(rest) = name.strip_prefix("location_name_groups_") {
            return Some(groups_to_json(
                self.datapackage
                    .get(rest)
                    .map(|n| &n.package.location_name_groups),
            ));
        }
        if let Some(rest) = name.strip_prefix("hints_") {
            let key = self.read_key(rest)?;
            return Some(self.hints_json(key));
        }
        None
    }

    /// `Get`: the reply is the request map with `cmd` rewritten and `keys`
    /// replaced, so any extra fields the client attached ride along
    /// (`MultiServer.py:2162-2174`).
    fn handle_get(
        &mut self,
        conn: ConnId,
        args: cmd::Get,
        raw: Map<String, Value>,
        out: &mut dyn EffectSink,
    ) {
        // Absent or not a list is answered, and answered as `"Retrieve"`,
        // which is the reference's own spelling here and not the command's
        // name (`MultiServer.py:2246-2249`).
        let Some(keys) = args.keys.as_ok() else {
            self.bad_arguments(conn, "Get", "Retrieve".into(), out);
            return;
        };
        // A non-string *inside* the list is a different matter: it reaches
        // `key.startswith("_read_")` and raises, taking the socket with it.
        let keys: Vec<String> = match keys
            .iter()
            .map(|k| k.as_str().map(str::to_string))
            .collect()
        {
            Some(keys) => keys,
            None => {
                self.protocol_error(conn, "Get: keys must be strings".into(), out);
                return;
            }
        };

        let mut values = Map::new();
        for key in &keys {
            let value = if key.starts_with(Self::READ_PREFIX) {
                self.read_data(key).unwrap_or(Value::Null)
            } else {
                self.stored_data
                    .get(key)
                    .map_or(Value::Null, |v| (**v).clone())
            };
            values.insert(key.clone(), value);
        }
        out.send(
            conn,
            &[ServerPacket::echo(
                raw,
                "Retrieved",
                &[("keys", Value::Object(values))],
            )],
        );
    }

    fn handle_set(
        &mut self,
        conn: ConnId,
        args: cmd::Set,
        raw: Map<String, Value>,
        out: &mut dyn EffectSink,
    ) {
        // An absent `key`, or `operations` missing or not a list, are one
        // guard with one answer (`MultiServer.py:2260-2264`).
        if matches!(args.key, Arg::Missing) || args.operations.is_bad() {
            self.bad_arguments(conn, "Set", "Set".into(), out);
            return;
        }
        // A *present* key that is not a string reaches `.startswith` and
        // raises, which is a closed socket rather than an answer.
        let Some(key) = args.key.as_ok().cloned() else {
            self.protocol_error(conn, "Set: key must be a string".into(), out);
            return;
        };

        // Before the operations are looked at, as upstream's guard is: a
        // `_read_` key with a malformed operation in it must still be answered
        // rather than closed on. The text is pahoa's own: upstream says only
        // "Set", which tells the author of a tracker nothing.
        if key.starts_with(Self::READ_PREFIX) {
            out.send(
                conn,
                &[ServerPacket::InvalidPacket(InvalidPacket {
                    problem_type: "arguments".into(),
                    original_cmd: Some("Set".into()),
                    text: format!("cannot write to the read-only key {key:?}"),
                })],
            );
            return;
        }

        // Entries stayed raw because `operation["operation"]` on something that
        // is not a mapping raises, which is a close rather than an answer.
        let mut operations = Vec::with_capacity(args.operations.as_ok().map_or(0, Vec::len));
        for entry in args.operations.as_ok().into_iter().flatten() {
            let Some(op) = entry.get("operation").and_then(Value::as_str) else {
                self.protocol_error(
                    conn,
                    "Set: each operation needs a string `operation`".into(),
                    out,
                );
                return;
            };
            operations.push((
                op.to_string(),
                entry.get("value").cloned().unwrap_or(Value::Null),
            ));
        }

        // An absent key falls back to the packet's `default`, or 0, not null
        // (`MultiServer.py:2183`).
        let original = self.stored_data.get(&key).map_or_else(
            || args.default.clone().unwrap_or(Value::from(0)),
            |v| (**v).clone(),
        );

        let value = match pahoa_datastore::apply_all(original.clone(), &operations) {
            Ok(v) => v,
            Err((index, e)) => {
                // The reference raises here and drops the socket rather than
                // answering; reproduce that, but say why in the log.
                let slot = self.clients.get(&conn).map(|c| c.slot).unwrap_or(0);
                out.close(
                    conn,
                    CloseReason::ProtocolError(format!(
                        "slot {slot}: Set operation {index} ({}) failed: {e}",
                        operations.get(index).map(|o| o.0.as_str()).unwrap_or("?"),
                    )),
                );
                return;
            }
        };

        // Measured either side of the write, so the gauge stays a running total
        // rather than a periodic walk of the whole store.
        let was = self
            .stored_data
            .get(&key)
            .map_or(0, |old| entry_bytes(&key, old));
        let now = entry_bytes(&key, &value);
        self.stored_data_bytes = (self.stored_data_bytes + now as u64).saturating_sub(was as u64);
        self.stored_data
            .insert(key.clone(), Arc::new(value.clone()));
        out.mark_dirty();

        let slot = self.clients.get(&conn).map(|c| c.slot).unwrap_or(0);
        let reply = ServerPacket::echo(
            raw,
            "SetReply",
            &[
                ("original_value", original),
                ("value", value),
                ("slot", Value::from(slot)),
            ],
        );

        // The setter only hears back if it asked; subscribers always do, and
        // a SetReply is sent even when the value did not change.
        let mut targets: Vec<ConnId> = self
            .stored_data_subscriptions
            .get(&key)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        if args.want_reply && !targets.contains(&conn) {
            targets.push(conn);
        }
        if !targets.is_empty() {
            targets.sort_unstable();
            out.broadcast(Recipients::These(targets), &[reply]);
        }
    }

    /// Subscriptions are never explicitly removed: Python uses a `WeakSet` and
    /// lets garbage collection do it. Holding connection ids and pruning on
    /// disconnect is the same behavior without the GC timing dependency.
    fn handle_set_notify(&mut self, conn: ConnId, args: cmd::SetNotify, out: &mut dyn EffectSink) {
        let Some(keys) = args.keys.as_ok() else {
            self.bad_arguments(conn, "SetNotify", "SetNotify".into(), out);
            return;
        };
        // A non-string key is stored by the reference under a `defaultdict`
        // entry that no `Set` can ever name, since `Set.key` has to survive its
        // own `startswith`. Skipping it is the same outcome without the entry.
        for key in keys.iter().filter_map(Value::as_str) {
            self.stored_data_subscriptions
                .entry(key.to_string())
                .or_default()
                .insert(conn);
        }
    }

    // --- bounce ----------------------------------------------------------

    /// Forward a `Bounce` to everyone matching **any** of its filters, on the
    /// same team, including the sender (`MultiServer.py:2149-2160`).
    ///
    /// This is what carries DeathLink.
    fn handle_bounce(
        &mut self,
        conn: ConnId,
        args: cmd::Bounce,
        raw: Map<String, Value>,
        out: &mut dyn EffectSink,
    ) {
        let Some(sender) = self.clients.get(&conn) else {
            return;
        };
        let (team, sender_slot) = (sender.team, sender.slot);

        // Each filter is validated whole, with its own message, and a bad one
        // is answered rather than fatal (`MultiServer.py:2220-2238`). The
        // reference does not distinguish "not a list" from "an element of the
        // wrong type", so neither does this.
        // Checked in the reference's own order, since only the first is
        // reported, and `teams` now leads it.
        let malformed = [
            (args.teams.is_wrong(), "teams"),
            (args.games.is_wrong(), "games"),
            (args.tags.is_wrong(), "tags"),
            (args.slots.is_wrong(), "slots"),
        ]
        .into_iter()
        .find_map(|(wrong, which)| wrong.then_some(which));
        if let Some(which) = malformed {
            self.bad_arguments(
                conn,
                "Bounce",
                // Quoted and lower-case since 0.6.8; it was `Games` before.
                format!("Bounce: \"{which}\" list provided did not have the correct format."),
                out,
            );
            return;
        }

        let Some(operator) = BounceOperator::parse(&args.operator) else {
            // The reference's own text, minus its `Found: {operator}` clause:
            // that interpolates the *`operator` module* rather than the
            // client's value (`MultiServer.py:2261`), so it carries no
            // information about the request and leaks the server's Python
            // path. Dropping it reproduces what the reference actually tells a
            // client, which is nothing.
            self.bad_arguments(
                conn,
                "Bounce",
                "Bounce: Unknown operator. Supported: legacy, or, and.".to_string(),
                out,
            );
            return;
        };

        // **Absent and empty are different answers.** An absent key contributes
        // no condition; a present empty one contributes a condition nothing
        // satisfies. Under `legacy` and `or` the two coincide, and under `and`
        // they are opposites, which is what the 0.6.8 docs mean by "a
        // completely missing key evaluates as True".
        //
        // `teams` is the exception: absent means the sender's own team, so it
        // is always a condition.
        let teams: Vec<u32> = match args.teams.ok() {
            Some(list) => list.into_iter().map(|t| t.0).collect(),
            None => vec![team],
        };
        let games = args.games.ok();
        let tags = args.tags.ok();
        let slots: Option<Vec<u32>> = args
            .slots
            .ok()
            .map(|list| list.into_iter().map(|s| s.0).collect());

        let targets: Vec<ConnId> = self
            .clients
            .values()
            .filter(|c| c.auth)
            .filter(|c| {
                // Only the conditions the client actually named. `games` sits
                // behind its own `Option` rather than being folded in with the
                // others because `slot_game` allocates, and the bounces that
                // matter at volume (every DeathLink) name tags, not games.
                let named = [
                    slots.as_ref().map(|s| s.contains(&c.slot)),
                    tags.as_ref().map(|t| t.iter().any(|x| c.tags.contains(x))),
                    games.as_ref().map(|g| g.contains(&self.slot_game(c.slot))),
                ];
                let on_team = teams.contains(&c.team);
                match operator {
                    // `teams and (games or slots or tags)`, the 0.6.7 rule.
                    BounceOperator::Legacy => on_team && named.into_iter().flatten().any(|hit| hit),
                    // Teams joins the chain, so a bounce that does not name one
                    // reaches the sender's whole team however narrow the rest
                    // of it looks.
                    BounceOperator::Or => on_team || named.into_iter().flatten().any(|hit| hit),
                    // `all` over nothing is true, which is how an `and` naming
                    // no condition but `teams` addresses the whole team.
                    BounceOperator::And => on_team && named.into_iter().flatten().all(|hit| hit),
                }
            })
            .map(|c| c.id)
            .collect();

        if targets.is_empty() {
            return;
        }
        let mut targets = targets;
        targets.sort_unstable();

        // The link conventions, not every bounce. A `Bounce` is a general relay
        // (trackers and forks use it for their own traffic) and its volume is
        // unbounded in a way checks are not, so journaling all of it would let
        // one chatty client dominate the room's history. A link is different in
        // kind: it fires on a discrete game event, so its rate is bounded by
        // play, and it is a cross-game effect somebody will be asked to
        // explain. See `LINKS`.
        if let Some((_, kind, payload)) = LINKS
            .iter()
            .find(|(tag, _, _)| tags.iter().flatten().any(|t| t.eq_ignore_ascii_case(tag)))
        {
            let data = args.data.as_object();
            // Cloned rather than stringified, so `amount` stays a number and
            // `cause` stays a string: the conventions do not agree on a type
            // and there is no reason to flatten them into one.
            let mut extra = serde_json::Map::new();
            if let Some(value) = data.and_then(|d| d.get(*payload)) {
                extra.insert((*payload).to_string(), value.clone());
            }
            let key = (team, sender_slot);
            out.journal_event(crate::effect::JournalEvent::link(
                self.clock,
                kind,
                key,
                &self.slot_alias(key),
                data.and_then(|d| d.get("source")).and_then(Value::as_str),
                targets.len(),
                extra,
            ));
        }

        out.broadcast(
            Recipients::These(targets),
            &[ServerPacket::echo(raw, "Bounced", &[])],
        );
    }

    // --- status ----------------------------------------------------------

    fn handle_status_update(
        &mut self,
        conn: ConnId,
        args: cmd::StatusUpdate,
        out: &mut dyn EffectSink,
    ) {
        let Some(client) = self.clients.get(&conn) else {
            return;
        };
        let (team, slot) = (client.team, client.slot);

        // Trackers and text clients may not claim the goal.
        if client.no_locations && args.status == ClientStatus::Goal as i64 {
            out.send(
                conn,
                &[ServerPacket::InvalidPacket(InvalidPacket {
                    problem_type: "arguments".into(),
                    original_cmd: Some("StatusUpdate".into()),
                    text: "Tracker and TextOnly clients cannot report goal completion".into(),
                })],
            );
            return;
        }

        let Ok(status) = ClientStatus::from_i64(args.status, &pahoa_multidata::Path::root()) else {
            out.send(
                conn,
                &[ServerPacket::InvalidPacket(InvalidPacket {
                    problem_type: "arguments".into(),
                    original_cmd: Some("StatusUpdate".into()),
                    text: format!("Unknown client status {}", args.status),
                })],
            );
            return;
        };

        self.set_status((team, slot), status, out);
    }

    /// Goal is irreversible once reached (`MultiServer.py:2206-2214`).
    fn set_status(&mut self, key: SlotKey, status: ClientStatus, out: &mut dyn EffectSink) {
        let current = self.status(key);
        if current == ClientStatus::Goal {
            return;
        }
        self.client_game_state.insert(key, status);
        out.mark_dirty();

        if status == ClientStatus::Goal {
            // Before the auto-release and auto-collect below, so the `check`
            // records they produce sit under the goal that explains them
            // rather than above it.
            out.journal_event(crate::effect::JournalEvent::goal(
                self.clock,
                key,
                &self.slot_alias(key),
                &self.slot_game(key.1),
            ));
            self.on_goal_achieved(key, out);
            self.announce_team_completion(key.0, out);
        }
    }

    /// The last slot on a team finishing (`MultiServer.py:2211-2215`).
    ///
    /// Emitted after the individual goal announcement and whatever auto-collect
    /// and auto-release it triggered, which is the reference's order too.
    ///
    /// **Untyped, unlike the goal message.** `broadcast_text_all` is called with
    /// no additional arguments, so this reaches clients as a bare `PrintJSON`
    /// with only `text`: no `type`, nothing to key on. That is upstream's shape
    /// and a client rendering milestones by type will show this as plain chat;
    /// matching is the contract.
    ///
    /// The reference asks whether every *other* slot is already goal, because it
    /// runs before writing this one. pahoa writes first, so the question here is
    /// whether every slot is: the same set, asked after the fact.
    ///
    /// Every slot counts, not only players: `ctx.player_names` is built from all
    /// of `slot_info`, and spectators and groups are seeded to goal at load, so
    /// they satisfy it for free. A slot that has never connected is `Unknown`
    /// and holds the message back, which is what upstream's `player in
    /// ctx.client_game_state` guard does.
    fn announce_team_completion(&self, team: u32, out: &mut dyn EffectSink) {
        let finished = self
            .data
            .slot_info
            .keys()
            .all(|slot| self.status((team, *slot)) == ClientStatus::Goal);
        if !finished {
            return;
        }
        out.broadcast(
            Recipients::AllText,
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(format!(
                    "Team #{} has completed all of their games! Congratulations!",
                    team + 1
                ))],
                ..Default::default()
            })],
        );
    }

    /// `on_goal_achieved` (`MultiServer.py:857-866`).
    ///
    /// Collect runs before release, which matters: collecting first means the
    /// finished player's own inventory is settled before their world is
    /// emptied out to everyone else.
    fn on_goal_achieved(&mut self, key: SlotKey, out: &mut dyn EffectSink) {
        let text = format!(
            "{} (Team #{}) has completed their goal.",
            self.slot_alias(key),
            key.0 + 1
        );
        out.broadcast(
            Recipients::AllText,
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::Goal),
                team: Some(key.0),
                slot: Some(key.1),
                ..Default::default()
            })],
        );

        if self.options.collect_mode.is_auto() {
            self.collect_player(key, Trigger::Goal, out);
        }
        if self.options.release_mode.is_auto() {
            self.release_player(key, Trigger::Goal, out);
        }
    }

    pub fn status(&self, key: SlotKey) -> ClientStatus {
        self.client_game_state
            .get(&key)
            .copied()
            .unwrap_or(ClientStatus::Unknown)
    }

    // --- location checks -------------------------------------------------

    fn handle_location_checks(
        &mut self,
        conn: ConnId,
        args: cmd::LocationChecks,
        out: &mut dyn EffectSink,
    ) {
        let Some(client) = self.clients.get(&conn) else {
            return;
        };
        if client.no_locations {
            out.send(
                conn,
                &[ServerPacket::InvalidPacket(InvalidPacket {
                    problem_type: "arguments".into(),
                    original_cmd: Some("LocationChecks".into()),
                    text: "Tracker and TextOnly clients cannot check locations".into(),
                })],
            );
            return;
        }
        let key = (client.team, client.slot);
        // Junk entries are dropped rather than fatal. The reference intersects
        // the list with the slot's locations (`MultiServer.py:2042-2045`), so
        // an id of the wrong type matches nothing and costs nobody anything,
        // and the *other* ids in the same batch still register, which is the
        // point: one bad element must not lose a player their checks.
        let locations: Vec<i64> = args.locations.iter().filter_map(lenient::as_int).collect();
        self.register_location_checks(key, &locations, out);
    }

    /// The hot path.
    ///
    /// Diffs against what the slot has already checked, drops ids the multidata
    /// does not know, distributes each item to its receiver, and broadcasts the
    /// item feed in chunks. Two things differ from the reference on purpose:
    ///
    /// - only slots that actually received something are swept when sending new
    ///   items, instead of every connected client (`MultiServer.py:1070-1084`
    ///   iterates the lot on every batch, which is O(clients) per check and
    ///   untenable at 6000 connections)
    /// - the sort key is the same `(receiver, item, location, flags)` tuple, so
    ///   the resulting order is identical
    pub fn register_location_checks(
        &mut self,
        key: SlotKey,
        locations: &[i64],
        out: &mut dyn EffectSink,
    ) {
        let (team, slot) = key;
        let already = self.location_checks.entry(key).or_default();

        // Unknown ids are dropped silently: clients legitimately send ids for
        // locations this multidata does not contain.
        let mut fresh: Vec<i64> = Vec::new();
        // Locations this slot had already checked. Not an error: a client
        // re-sends its list on reconnect and that is how the protocol
        // resynchronizes. But a client doing it in a loop is invisible without
        // this, because the room handles it correctly and says nothing. See
        // `crate::redundant`.
        let mut repeats = 0usize;
        for &loc in locations {
            if !self.data.locations.contains(slot, loc) {
                continue;
            }
            if already.contains(&loc) {
                repeats += 1;
            } else {
                fresh.push(loc);
            }
        }
        crate::redundant::record(key, crate::redundant::Kind::LocationCheck, repeats);
        if fresh.is_empty() {
            // **Counted before this returns**, because a batch that was
            // entirely redundant is exactly the interesting one.
            return;
        }
        fresh.sort_unstable();
        fresh.dedup();

        // "Last new item check", which is what the reference records here too
        // (`MultiServer.py:1141`), and deliberately only when something was
        // actually new, so a client re-sending its whole list on reconnect does
        // not read as activity.
        self.activity_at.insert(key, self.clock);

        let mut sortable: Vec<(u32, i64, i64, u32)> = Vec::with_capacity(fresh.len());
        for &loc in &fresh {
            let e = self.data.locations.get(slot, loc).expect("checked above");
            sortable.push((e.receiver, e.item, e.location, e.flags));
        }
        // Group by receiver then item, matching `MultiServer.py:1143-1148`; the
        // resulting item order is visible to clients.
        sortable.sort_unstable();

        let mut dirty_slots: HashSet<u32> = HashSet::new();
        let mut feed: Vec<ServerPacket> = Vec::with_capacity(PRINT_JSON_CHUNK);

        // The scoped feed is a **route, not a filter**: each message is appended
        // to the buffers of the two slots it concerns as the feed is built, so
        // there is no second traversal and nothing is re-encoded. Only slots
        // that actually have a scoped connection get a buffer, which the room
        // can tell from the index it already maintains, so with nobody on the
        // scoped port this is one lookup per message and no allocation at all.
        // See `docs/scoped-feed.md`.
        let mut scoped: HashMap<SlotKey, Vec<ServerPacket>> = HashMap::new();
        let sender_scoped = self.has_scoped(key);

        for (receiver, item, location, flags) in sortable {
            // The room's durable history, if anything is keeping one. A no-op
            // on every sink but the journaling one, so a room without
            // `--journal` pays an empty call here rather than a branch on
            // configuration it would otherwise have to carry.
            out.journal_check(crate::effect::CheckRecord {
                at: self.clock,
                finder: slot,
                receiver,
                item,
                location,
                flags,
            });
            let net = NetworkItem {
                item,
                location,
                player: slot,
                flags,
            };
            self.send_item_to(team, receiver, net);
            dirty_slots.insert(receiver);
            for member in self.group_members_of(receiver) {
                dirty_slots.insert(member);
            }

            let message = Self::item_send_message(receiver, net);

            // At most two buffers: the slot that found it and the slot that
            // receives it. They are the same slot for an own-world item.
            let receiver_key = (team, receiver);
            if sender_scoped {
                scoped.entry(key).or_default().push(message.clone());
            }
            if receiver_key != key && self.has_scoped(receiver_key) {
                scoped
                    .entry(receiver_key)
                    .or_default()
                    .push(message.clone());
            }

            if feed.len() >= PRINT_JSON_CHUNK {
                out.broadcast(Recipients::AllTextFull, &feed);
                feed.clear();
            }
            feed.push(message);
        }
        if !feed.is_empty() {
            out.broadcast(Recipients::AllTextFull, &feed);
        }
        for (target, messages) in scoped {
            for chunk in messages.chunks(PRINT_JSON_CHUNK) {
                out.broadcast(Recipients::SlotScopedText(target), chunk);
            }
        }

        Arc::make_mut(self.location_checks.entry(key).or_default()).extend(fresh.iter().copied());

        self.send_new_items(&dirty_slots, out);

        // Only the *new* checks go out here; the full list is sent by a separate
        // path. Same field name, two meanings: clients union rather than replace.
        if self.by_slot.get(&key).is_some_and(|c| !c.is_empty()) {
            out.broadcast(
                Recipients::Slot(key),
                &[ServerPacket::RoomUpdate(Box::new(RoomUpdate {
                    checked_locations: Some(fresh),
                    hint_points: Some(self.slot_points(key)),
                    ..Default::default()
                }))],
            );
        }

        // Hints on the locations just checked become "found". Only hints this
        // slot *finds* can change, so the sweep is bounded by that.
        for changed in self.recheck_hints(key) {
            self.on_changed_hints(changed, out);
        }

        out.mark_dirty();
    }

    /// Refresh the found flag on every hint `finder` is responsible for, and
    /// report whose hint lists changed.
    ///
    /// The reference does this lazily too, on every read of `_read_hints_*`
    /// (`MultiServer.py:758-760`). Doing it eagerly here instead is equivalent
    /// (registering checks is the only thing that can make a hint found) and it
    /// keeps a tracker polling that key off an O(all hints) path.
    fn recheck_hints(&mut self, finder: SlotKey) -> Vec<SlotKey> {
        let Self {
            hints,
            location_checks,
            ..
        } = self;
        // Keyed on the *finder's* team, matching `Hint.re_check(ctx, team)`
        // reading `ctx.location_checks[team, self.finding_player]`
        // (`NetUtils.py:406`). One team makes this the same lookup either way;
        // written this way it stays the right one.
        hints.recheck(finder, &|key, location| {
            location_checks
                .get(&key)
                .is_some_and(|c| c.contains(&location))
        })
    }

    /// The full `checked_locations` list, as against the incremental one
    /// `register_location_checks` sends.
    ///
    /// Same field name, two meanings: clients union rather than replace, which
    /// is what makes both correct (`MultiServer.py:1130-1132`).
    fn update_checked_locations(&self, key: SlotKey, out: &mut dyn EffectSink) {
        out.broadcast(
            Recipients::Slot(key),
            &[ServerPacket::RoomUpdate(Box::new(RoomUpdate {
                checked_locations: Some(self.checked_locations(key)),
                ..Default::default()
            }))],
        );
    }

    /// `release_player` (`MultiServer.py:1091-1098`): give up on the rest of a
    /// world and send everything still in it.
    pub fn release_player(&mut self, key: SlotKey, trigger: Trigger, out: &mut dyn EffectSink) {
        let text = format!(
            "{} (Team #{}) has released all remaining items from their world.",
            self.slot_name(key),
            key.0 + 1
        );
        out.broadcast(
            Recipients::AllText,
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::Release),
                team: Some(key.0),
                slot: Some(key.1),
                ..Default::default()
            })],
        );

        let all: Vec<i64> = self
            .data
            .locations
            .for_slot(key.1)
            .iter()
            .map(|e| e.location)
            .collect();

        // **Before the checks, so the line explaining them sits above them**,
        // which is what makes a feed readable when two hundred items arrive at
        // once. Counting first is what lets it be both: these are the locations
        // this release will newly check, so a world already finished by hand
        // reports the few that were left rather than its whole size.
        let already = self.location_checks.get(&key);
        let items = all
            .iter()
            .filter(|loc| already.is_none_or(|c| !c.contains(loc)))
            .count();
        out.journal_event(crate::effect::JournalEvent::release_or_collect(
            self.clock,
            "release",
            key,
            &self.slot_alias(key),
            trigger,
            items,
        ));

        self.register_location_checks(key, &all, out);
        self.update_checked_locations(key, out);
    }

    /// `collect_player` (`MultiServer.py:1101-1118`): pull in everything the
    /// rest of the multiworld is still holding for this slot.
    ///
    /// The reverse of a release: it checks *other* players' locations, the
    /// ones that happen to contain this slot's items.
    pub fn collect_player(&mut self, key: SlotKey, trigger: Trigger, out: &mut dyn EffectSink) {
        self.collect_inner(key, false, trigger, out);
    }

    fn collect_inner(
        &mut self,
        key: SlotKey,
        is_group: bool,
        trigger: Trigger,
        out: &mut dyn EffectSink,
    ) {
        let (team, slot) = key;
        let text = format!(
            "{} (Team #{}) has collected their items from other worlds.",
            self.slot_name(key),
            team + 1
        );
        out.broadcast(
            Recipients::AllText,
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::Collect),
                team: Some(team),
                slot: Some(slot),
                ..Default::default()
            })],
        );

        // Group by the world the items are sitting in, so each source slot is
        // registered once and its owner sees one update.
        let mut by_source: BTreeMap<u32, Vec<i64>> = BTreeMap::new();
        for entry in self.data.locations.all() {
            if entry.receiver == slot {
                by_source
                    .entry(entry.sender)
                    .or_default()
                    .push(entry.location);
            }
        }
        // Counted across every source world before any of them are registered,
        // for the same reason a release is: the record has to precede the flood
        // it explains, and the number worth reporting is what actually moved.
        let items: usize = by_source
            .iter()
            .map(|(source, locations)| {
                let already = self.location_checks.get(&(team, *source));
                locations
                    .iter()
                    .filter(|loc| already.is_none_or(|c| !c.contains(loc)))
                    .count()
            })
            .sum();
        out.journal_event(crate::effect::JournalEvent::release_or_collect(
            self.clock,
            "collect",
            key,
            &self.slot_alias(key),
            trigger,
            items,
        ));

        for (source, locations) in by_source {
            let source_key = (team, source);
            self.register_location_checks(source_key, &locations, out);
            self.update_checked_locations(source_key, out);
        }

        if is_group {
            return;
        }
        // A group's own slot collects only once every member has, since until
        // then the group is still owed items.
        let groups: Vec<(u32, Vec<u32>)> = self
            .data
            .slot_info
            .iter()
            .filter(|(_, info)| info.group_members.contains(&slot))
            .map(|(id, info)| (*id, info.group_members.clone()))
            .collect();
        for (group, members) in groups {
            let collected = self.group_collected.entry(group).or_default();
            collected.insert(slot);
            if members.iter().all(|m| collected.contains(m)) {
                // **Its own trigger, not the member's.** A group slot collects
                // because its last member did, which is a different event from
                // whatever caused that member to, and labelling it `player`
                // would attribute a group's sweep to one person.
                self.collect_inner((team, group), true, Trigger::Group, out);
            }
        }
    }

    /// Grant one slot a release regardless of `release_mode`.
    pub fn allow_release(&mut self, key: SlotKey, allowed: bool) {
        if allowed {
            self.allow_releases.insert(key);
        } else {
            self.allow_releases.remove(&key);
        }
    }

    pub(crate) fn release_allowed(&self, key: SlotKey) -> bool {
        self.allow_releases.contains(&key)
    }

    /// Bar a slot from connecting, or let it back in.
    ///
    /// Existing connections are deliberately left alone. See
    /// [`Room::locked_slots`]. Locking a slot whose player is mid-session bars
    /// their *next* attempt and nothing else, which is what makes "lock, then
    /// kick" a sequence an administrator can reason about.
    pub fn lock_slot(&mut self, key: SlotKey, locked: bool) {
        if locked {
            self.locked_slots.insert(key);
        } else {
            self.locked_slots.remove(&key);
        }
    }

    pub fn slot_locked(&self, key: SlotKey) -> bool {
        self.locked_slots.contains(&key)
    }

    /// The key the room-wide default filter is stored under.
    ///
    /// A slot cannot collide with it: slot keys are spelled `team_slot`, all
    /// digits and an underscore.
    pub const ROOM_FILTER: &'static str = "*";

    fn filter_key(key: SlotKey) -> String {
        format!("{}_{}", key.0, key.1)
    }

    /// Set or unset a filter. `slot` of `None` addresses the room-wide default.
    ///
    /// **`Some(empty)` and `None` are different things**, and the difference is
    /// the only way to say "this slot is exempt from the room's filter". A slot
    /// with no filter *inherits* the room's; a slot with an explicitly empty one
    /// inherits nothing and is filtered not at all. Collapsing the two (which
    /// this did at first, treating empty as "delete") left full exemption
    /// expressible only as an inert rule like `{"kind":"bounce","p":0}`, which
    /// is a workaround wearing the clothes of a design.
    ///
    /// It also maps onto the verbs a caller already has: `PUT []` sets a
    /// resource to empty, `DELETE` removes it.
    ///
    /// Pushes the result to the transport for every connection it now affects,
    /// because the send half is applied where broadcasts are expanded. Changing
    /// the room-wide default touches every connection *without* a filter of its
    /// own; changing one slot's touches only that slot's.
    pub fn set_filter(
        &mut self,
        slot: Option<SlotKey>,
        filter: Option<crate::filter::Filter>,
        out: &mut dyn EffectSink,
    ) {
        let key = slot.map_or_else(|| Self::ROOM_FILTER.to_string(), Self::filter_key);
        match filter {
            Some(filter) => self.filters.insert(key, filter),
            None => self.filters.remove(&key),
        };

        let affected: Vec<ConnId> = match slot {
            Some(target) => self.by_slot.get(&target).cloned().unwrap_or_default(),
            // The room default reaches a connection only if its slot has no
            // filter of its own: a slot's filter replaces rather than adds.
            None => self
                .clients
                .values()
                .filter(|c| c.auth)
                .filter(|c| {
                    !self
                        .filters
                        .contains_key(&Self::filter_key((c.team, c.slot)))
                })
                .map(|c| c.id)
                .collect(),
        };
        for conn in affected {
            self.push_filter(conn, out);
        }
    }

    /// Tell the transport which filter applies to one connection.
    fn push_filter(&self, conn: ConnId, out: &mut dyn EffectSink) {
        let Some(client) = self.clients.get(&conn) else {
            return;
        };
        let filter = self
            .filter_for((client.team, client.slot))
            .cloned()
            .map(Arc::new);
        out.filter_changed(conn, filter);
    }

    /// A filter as configured, without falling back to the room's.
    pub fn filter(&self, slot: Option<SlotKey>) -> Option<&crate::filter::Filter> {
        let key = slot.map_or_else(|| Self::ROOM_FILTER.to_string(), Self::filter_key);
        self.filters.get(&key)
    }

    /// Whether anything actually filters this slot: its own rules, or the
    /// room's when it has none of its own.
    pub fn filters_slot(&self, key: SlotKey) -> bool {
        self.filter_for(key).is_some_and(|f| !f.is_empty())
    }

    /// The filter that actually applies to a slot.
    ///
    /// A slot's own filter **replaces** the room's rather than combining with
    /// it. Combining would make "thin everyone except this slot" require a
    /// negation in the rule language; replacing makes it an empty filter on
    /// that slot, which is the same answer with no new vocabulary.
    fn filter_for(&self, key: SlotKey) -> Option<&crate::filter::Filter> {
        self.filters
            .get(&Self::filter_key(key))
            .or_else(|| self.filters.get(Self::ROOM_FILTER))
    }

    /// Whether a message this slot **sent** should be dropped before the room
    /// acts on it.
    pub(crate) fn filters_from_slot(
        &mut self,
        key: SlotKey,
        kind: crate::filter::Kind,
        labels: &[&str],
    ) -> bool {
        // Cloned rather than borrowed because the sampler is `&mut self` and
        // the filter is behind `&self`. Filters are tens of rules at most and
        // this only runs for kinds a filter can name, so the copy is cheaper
        // than restructuring the room around it.
        let Some(filter) = self.filter_for(key).cloned() else {
            return false;
        };
        let sampler = &mut self.sampler;
        filter.drops(
            key,
            crate::filter::Direction::FromSlot,
            kind,
            labels,
            &mut || sampler.roll(),
        )
    }

    // --- countdown -------------------------------------------------------

    /// Start or retarget the countdown.
    ///
    /// Restarting while one is running only changes the target, exactly as the
    /// reference does: the original loop keeps ticking against the new number
    /// rather than a second one starting alongside it.
    pub(crate) fn start_countdown(&mut self, seconds: i64, now: f64, out: &mut dyn EffectSink) {
        self.countdown_message(
            format!("[Server]: Starting countdown of {seconds}s"),
            seconds,
            out,
        );

        if let Some(running) = &mut self.countdown {
            running.remaining = seconds;
            return;
        }
        if seconds > 0 {
            // The reference's loop announces before its first sleep, so the
            // opening number lands immediately.
            self.countdown_message(format!("[Server]: {seconds}"), seconds, out);
            self.countdown = Some(Countdown {
                remaining: seconds - 1,
                next_at: now + 1.0,
            });
        } else {
            self.countdown_message("[Server]: GO".to_string(), 0, out);
        }
    }

    fn countdown_message(&self, text: String, value: i64, out: &mut dyn EffectSink) {
        out.broadcast(
            Recipients::AllText,
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::Countdown),
                countdown: Some(value),
                ..Default::default()
            })],
        );
    }

    /// When the room next wants [`Room::tick`] called, if ever.
    ///
    /// `None` means nothing is pending and the transport can sleep until a
    /// client says something.
    pub fn next_tick(&self) -> Option<f64> {
        self.countdown.map(|c| c.next_at)
    }

    /// Advance anything time-driven. Idempotent and safe to call early.
    ///
    /// Loops rather than doing one step, so a late tick (a stalled thread, a
    /// suspended container) catches up instead of stretching the countdown.
    pub fn tick(&mut self, now: f64, out: &mut dyn EffectSink) {
        self.clock = now;
        while let Some(state) = self.countdown {
            if now < state.next_at {
                return;
            }
            if state.remaining > 0 {
                self.countdown_message(
                    format!("[Server]: {}", state.remaining),
                    state.remaining,
                    out,
                );
                self.countdown = Some(Countdown {
                    remaining: state.remaining - 1,
                    next_at: state.next_at + 1.0,
                });
            } else {
                self.countdown_message("[Server]: GO".to_string(), 0, out);
                self.countdown = None;
            }
        }
    }

    /// Queue an item for a slot, expanding item-link groups to their members.
    ///
    /// The `remote_items == false` queue skips items a slot sends to itself,
    /// because such a client applies those locally (`MultiServer.py:1126-1131`).
    fn send_item_to(&mut self, team: u32, target: u32, item: NetworkItem) {
        let members = self.group_members_of(target);
        if members.is_empty() {
            if item.player != target {
                Arc::make_mut(
                    self.received_items
                        .entry((team, target, false))
                        .or_default(),
                )
                .push(item);
            }
            Arc::make_mut(self.received_items.entry((team, target, true)).or_default()).push(item);
        } else {
            for member in members {
                self.send_item_to(team, member, item);
            }
        }
    }

    fn group_members_of(&self, slot: u32) -> Vec<u32> {
        self.data
            .slot_info
            .get(&slot)
            .filter(|s| s.slot_type == SlotType::Group)
            .map(|s| s.group_members.clone())
            .unwrap_or_default()
    }

    /// Flush queued items to the connections of the given slots only.
    fn send_new_items(&mut self, slots: &HashSet<u32>, out: &mut dyn EffectSink) {
        for &slot in slots {
            let key = (0u32, slot);
            let Some(conns) = self.by_slot.get(&key) else {
                continue;
            };
            for conn in conns.clone() {
                let Some(client) = self.clients.get(&conn) else {
                    continue;
                };
                if client.items_handling.no_items() {
                    continue;
                }
                let all = self.items_for(conn);
                let index = client.send_index;
                if all.len() <= index {
                    continue;
                }
                let new = all[index..].to_vec();
                out.send(
                    conn,
                    &[ServerPacket::ReceivedItems(ReceivedItems {
                        index,
                        items: new,
                    })],
                );
                if let Some(c) = self.clients.get_mut(&conn) {
                    c.send_index = all.len();
                }
            }
        }
    }

    /// Start inventory followed by the queued items, as one list.
    ///
    /// Start-inventory entries use the sentinel `location = -2, player = 0`
    /// (`MultiServer.py:546-547`).
    fn items_for(&self, conn: ConnId) -> Vec<NetworkItem> {
        let Some(client) = self.clients.get(&conn) else {
            return Vec::new();
        };
        let key = (
            client.team,
            client.slot,
            client.items_handling.remote_items(),
        );

        let mut out = Vec::new();
        if client.items_handling.remote_start_inventory()
            && let Some(codes) = self.data.precollected_items.get(&client.slot)
        {
            out.extend(codes.iter().map(|&item| NetworkItem {
                item,
                location: -2,
                player: 0,
                flags: 0,
            }));
        }
        if let Some(queued) = self.received_items.get(&key) {
            out.extend_from_slice(queued);
        }
        out
    }

    /// `json_format_send_event` (`MultiServer.py:1278-1296`).
    ///
    /// Ids, not names: the server sends `item_id`/`location_id` parts and each
    /// client resolves them against its own cached data package. That is also
    /// why this is cheap enough to run 400k times in a mass release: no name
    /// lookups and no per-item string building on the hot path.
    pub fn item_send_message(receiver: u32, item: NetworkItem) -> ServerPacket {
        let sender = item.player;
        let mut data = vec![JsonMessagePart::player_id(sender)];
        if sender == receiver {
            data.push(JsonMessagePart::text(" found their "));
            data.push(JsonMessagePart::item_id(item.item, sender, item.flags));
        } else {
            data.push(JsonMessagePart::text(" sent "));
            data.push(JsonMessagePart::item_id(item.item, receiver, item.flags));
            data.push(JsonMessagePart::text(" to "));
            data.push(JsonMessagePart::player_id(receiver));
        }
        data.push(JsonMessagePart::text(" ("));
        data.push(JsonMessagePart::location_id(item.location, sender));
        data.push(JsonMessagePart::text(")"));

        ServerPacket::PrintJSON(PrintJson {
            data,
            print_type: Some(PrintJsonType::ItemSend),
            receiving: Some(receiver),
            item: Some(item),
            ..Default::default()
        })
    }

    /// `Hint.as_network_message` (`NetUtils.py:421-441`).
    pub fn hint_message(hint: &Hint) -> ServerPacket {
        let mut data = vec![
            JsonMessagePart::text("[Hint]: "),
            JsonMessagePart::player_id(hint.receiving_player),
            JsonMessagePart::text("'s "),
            JsonMessagePart::item_id(hint.item, hint.receiving_player, hint.item_flags),
            JsonMessagePart::text(" is at "),
            JsonMessagePart::location_id(hint.location, hint.finding_player),
            JsonMessagePart::text(" in "),
            JsonMessagePart::player_id(hint.finding_player),
        ];
        if hint.entrance.is_empty() {
            data.push(JsonMessagePart::text("'s World"));
        } else {
            data.push(JsonMessagePart::text("'s World at "));
            data.push(JsonMessagePart::typed(
                "entrance_name",
                hint.entrance.as_str(),
            ));
        }
        data.push(JsonMessagePart::text(". "));
        data.push(JsonMessagePart::hint_status(hint.status));

        ServerPacket::PrintJSON(PrintJson {
            data,
            print_type: Some(PrintJsonType::Hint),
            receiving: Some(hint.receiving_player),
            // `player` here is the *finding* player: the item is described by
            // where it sits, not by who gets it.
            item: Some(NetworkItem {
                item: hint.item,
                location: hint.location,
                player: hint.finding_player,
                flags: hint.item_flags,
            }),
            found: Some(hint.found),
            ..Default::default()
        })
    }

    // --- hints -----------------------------------------------------------

    /// The slots a hint for `slot` concerns: an item-link group expands to its
    /// members, anything else is just itself (`MultiServer.py:775-778`).
    fn slot_set(&self, slot: u32) -> Vec<u32> {
        let members = self.group_members_of(slot);
        if members.is_empty() {
            vec![slot]
        } else {
            members
        }
    }

    /// Send and remember hints (`MultiServer.py:805-843`).
    ///
    /// `only_new` drops hints the finding player already holds; without it an
    /// existing hint is re-announced but not re-stored. `persist_even_if_found`
    /// is what separates a scout (which remembers everything) from `!hint`,
    /// which does not bank a hint for a location that was already checked.
    /// `recipients`, when given, restricts *delivery* without restricting what
    /// gets stored.
    /// Returns how many hints were dropped as already existing, which is
    /// meaningless to the room and is the whole signal for
    /// [`crate::redundant`]: the caller knows which slot *asked*, and this
    /// does not.
    pub fn notify_hints(
        &mut self,
        team: u32,
        hints: Vec<Hint>,
        only_new: bool,
        persist_even_if_found: bool,
        recipients: Option<&[u32]>,
        out: &mut dyn EffectSink,
    ) -> usize {
        let asked = hints.len();
        let mut hints: Vec<Hint> = if only_new {
            hints
                .into_iter()
                .filter(|h| !self.hints.contains((team, h.finding_player), &h.identity()))
                .collect()
        } else {
            hints
        };
        let repeats = asked - hints.len();
        if hints.is_empty() {
            return repeats;
        }

        // Found hints first, stably, so a scout of a partly-completed world
        // reads in the same order the reference produces.
        hints.sort_by_key(|h| !h.found);

        // Which slots hear about which hints, and in what order.
        let mut concerns: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        let mut new_hint_events: HashSet<u32> = HashSet::new();

        for (index, hint) in hints.iter().enumerate() {
            for player in self.slot_set(hint.receiving_player) {
                concerns.entry(player).or_default().push(index);
            }
            // The finder hears about it too, unless it is also the receiver,
            // or already got this hint above as a member of the receiving group.
            if hint.receiving_player != hint.finding_player {
                let list = concerns.entry(hint.finding_player).or_default();
                if !list.contains(&index) {
                    list.push(index);
                }
            }

            if !hint.found || persist_even_if_found {
                let finder_key = (team, hint.finding_player);
                if !self.hints.contains(finder_key, &hint.identity()) {
                    self.hints.upsert(finder_key, hint.clone());
                    new_hint_events.insert(hint.finding_player);
                    for player in self.slot_set(hint.receiving_player) {
                        self.hints.upsert((team, player), hint.clone());
                        new_hint_events.insert(player);
                    }
                }
            }
        }

        let mut events: Vec<u32> = new_hint_events.into_iter().collect();
        events.sort_unstable();
        // Only a hint that was actually banked changes anything worth saving;
        // re-announcing one the player already holds does not.
        if !events.is_empty() {
            out.mark_dirty();
        }
        for slot in events {
            self.on_new_hint((team, slot), out);
        }

        for (slot, mut indexes) in concerns {
            if recipients.is_some_and(|r| !r.contains(&slot)) {
                continue;
            }
            if self.by_slot.get(&(team, slot)).is_none_or(Vec::is_empty) {
                continue;
            }
            // Hints this slot finds come first, stably, so the found-first
            // order above survives inside each group.
            indexes.sort_by_key(|&i| hints[i].finding_player != slot);
            let msgs: Vec<ServerPacket> = indexes
                .iter()
                .map(|&i| Self::hint_message(&hints[i]))
                .collect();
            out.broadcast(Recipients::SlotText((team, slot)), &msgs);
        }
        repeats
    }

    /// `LocationScouts` (`MultiServer.py:2016-2035`).
    ///
    /// Answers with what each location holds, and optionally banks a hint for
    /// each. `create_as_hint` is a three-way switch: 0 scouts silently, 1
    /// announces every resulting hint, 2 announces only the ones that did not
    /// already exist. Scout-created hints persist even for locations already
    /// checked, which is what separates a scout from `!hint`.
    fn handle_location_scouts(
        &mut self,
        conn: ConnId,
        args: cmd::LocationScouts,
        out: &mut dyn EffectSink,
    ) {
        let Some(client) = self.clients.get(&conn) else {
            return;
        };
        let (team, slot) = (client.team, client.slot);

        let mut locations = Vec::with_capacity(args.locations.len());
        let mut hints = Vec::new();
        for raw in &args.locations {
            // Unlike `LocationChecks`, this one checks each element and says so
            // (`MultiServer.py:2052-2058`).
            let Some(location) = lenient::as_int(raw) else {
                self.bad_arguments(
                    conn,
                    "LocationScouts",
                    "Locations has to be a list of integers".into(),
                    out,
                );
                return;
            };
            // The reference indexes its location table directly, so an id this
            // slot does not own raises and drops the socket.
            let Some(entry) = self.data.locations.get(slot, location) else {
                self.protocol_error(
                    conn,
                    format!("slot {slot}: LocationScouts for unknown location {location}"),
                    out,
                );
                return;
            };
            let entry = *entry;
            if args.create_as_hint != 0 {
                hints.extend(self.collect_location_hints(
                    (team, slot),
                    slot,
                    location,
                    Some(HintStatus::Unspecified),
                ));
            }
            // `player` is the *receiving* player here, inverted from every
            // other use of `NetworkItem` (`NetUtils.py:93-94`).
            locations.push(NetworkItem {
                item: entry.item,
                location,
                player: entry.receiver,
                flags: entry.flags,
            });
        }

        // The reply before the hint announcements, for the reason `handle_connect`
        // gives at length: `MultiServer.py:2032-2035` calls `notify_hints` and
        // *then* awaits the `LocationInfo` send, but `notify_hints` dispatches
        // through `async_start`, so the awaited reply reaches the socket first.
        // A scout that creates hints is a request with a defined answer, and the
        // answer arrives first.
        let created_hints = !locations.is_empty() && args.create_as_hint != 0;
        out.send(
            conn,
            &[ServerPacket::LocationInfo(LocationInfo { locations })],
        );
        // Only `create_as_hint == 2` asks for new hints only, so it is the only
        // scout that can *detect* a repeat: 1 re-announces them and 0 banks
        // nothing. Attributed to the scouting slot rather than to whoever the
        // hint belongs to: this counts who asked, not what was asked about.
        let repeats = self.notify_hints(team, hints, args.create_as_hint == 2, true, None, out);
        crate::redundant::record((team, slot), crate::redundant::Kind::Hint, repeats);
        if created_hints {
            out.mark_dirty();
        }
    }

    /// `CreateHints` (`MultiServer.py:2037-2087`).
    ///
    /// Hints without spending points, which is why the permission rules are the
    /// interesting part: a slot may hint freely inside its own world, and may
    /// hint another slot's location only for an item destined to itself, and
    /// then only with the "unspecified" status, so it cannot editorialize about
    /// someone else's item.
    fn handle_create_hints(
        &mut self,
        conn: ConnId,
        args: cmd::CreateHints,
        out: &mut dyn EffectSink,
    ) {
        let Some(client) = self.clients.get(&conn) else {
            return;
        };
        let (team, slot) = (client.team, client.slot);
        let location_player = args.player.unwrap_or(slot);

        if args.locations.is_empty() {
            self.bad_arguments(
                conn,
                "CreateHints",
                "CreateHints: No locations specified.".into(),
                out,
            );
            return;
        }

        // An absent status means "unspecified"
        // (`args.get("status", HINT_UNSPECIFIED)`). Anything else present goes
        // through `HintStatus(...)`, so a null and a value of the wrong type
        // both raise `ValueError` into the same answer as an out-of-range one.
        let status = match &args.status {
            Arg::Missing => HintStatus::Unspecified,
            Arg::Ok(None) | Arg::Wrong => {
                self.bad_arguments(
                    conn,
                    "CreateHints",
                    "Unknown Status: not a valid HintStatus".into(),
                    out,
                );
                return;
            }
            Arg::Ok(Some(raw)) => {
                match HintStatus::from_i64(raw.0, &pahoa_multidata::Path::root()) {
                    Ok(s) => s,
                    Err(_) => {
                        self.bad_arguments(
                            conn,
                            "CreateHints",
                            format!("Unknown Status: {} is not a valid HintStatus", raw.0),
                            out,
                        );
                        return;
                    }
                }
            }
        };

        let mut hints = Vec::new();
        for raw in &args.locations {
            // A non-integer id is simply not one of that player's locations,
            // which is what the reference's `location not in ctx.locations[…]`
            // concludes about it too.
            let found = lenient::as_int(raw)
                .and_then(|l| self.data.locations.get(location_player, l).map(|e| (l, *e)));
            let (location, entry) = match found {
                Some(pair) => pair,
                None if location_player != slot => {
                    self.bad_arguments(
                        conn,
                        "CreateHints",
                        "CreateHints: One or more of the locations do not exist for the \
                         specified off-world player. Please refrain from hinting other slot's \
                         locations that you don't know contain your items."
                            .into(),
                        out,
                    );
                    return;
                }
                // Own slot, unknown location: the reference indexes and raises.
                None => {
                    self.protocol_error(
                        conn,
                        format!("slot {slot}: CreateHints for unknown location {raw}"),
                        out,
                    );
                    return;
                }
            };

            if !self.slot_set(entry.receiver).contains(&slot) {
                if status != HintStatus::Unspecified {
                    self.bad_arguments(
                        conn,
                        "CreateHints",
                        "CreateHints: Must use \"unspecified\"/None status for items from \
                         other players."
                            .into(),
                        out,
                    );
                    return;
                }
                if slot != location_player {
                    self.bad_arguments(
                        conn,
                        "CreateHints",
                        "CreateHints: Can only create hints for own items or own locations.".into(),
                        out,
                    );
                    return;
                }
            }

            hints.extend(self.collect_location_hints(
                (team, location_player),
                location_player,
                location,
                Some(status),
            ));
        }

        let repeats = self.notify_hints(team, hints, true, true, None, out);
        crate::redundant::record((team, slot), crate::redundant::Kind::Hint, repeats);
        out.mark_dirty();
    }

    /// `UpdateHint` (`MultiServer.py:2089-2129`).
    ///
    /// Only the receiving player may reprioritize a hint, and nobody may set
    /// "found" by hand: that flag is derived from the location actually being
    /// checked.
    fn handle_update_hint(
        &mut self,
        conn: ConnId,
        args: cmd::UpdateHint,
        out: &mut dyn EffectSink,
    ) {
        let Some(client) = self.clients.get(&conn) else {
            return;
        };
        let (team, slot) = (client.team, client.slot);

        // All three are `isinstance`-checked together and answered as one
        // (`MultiServer.py:2126-2131`). An *absent* one never reaches here:
        // the reference indexes it, so the decode already closed the socket.
        let (Arg::Ok(player), Arg::Ok(location), Arg::Ok(status)) =
            (&args.player, &args.location, &args.status)
        else {
            self.bad_arguments(conn, "UpdateHint", "UpdateHint".into(), out);
            return;
        };
        let (player, location, status) = (player.0, location.0, *status);

        // Missing hints are ignored rather than refused: a client may be
        // working from a stale list.
        let Some(hint) = self.hints.find((team, player), player, location).cloned() else {
            return;
        };

        if !self.slot_set(hint.receiving_player).contains(&slot) {
            self.bad_arguments(conn, "UpdateHint", "UpdateHint: No Permission".into(), out);
            return;
        }

        // An explicit null means "leave the status alone".
        let Some(raw) = status else {
            return;
        };
        let Ok(status) = HintStatus::from_i64(raw.0, &pahoa_multidata::Path::root()) else {
            self.bad_arguments(conn, "UpdateHint", "UpdateHint: Invalid Status".into(), out);
            return;
        };
        if status == HintStatus::Found {
            self.bad_arguments(
                conn,
                "UpdateHint",
                "UpdateHint: Cannot manually update status to \"HINT_FOUND\"".into(),
                out,
            );
            return;
        }

        // `re_prioritize`: a found hint keeps its status whatever was asked for.
        let effective = if hint.found {
            HintStatus::Found
        } else {
            status
        };
        if effective == hint.status {
            return;
        }

        let mut concerned = self.slot_set(hint.receiving_player);
        concerned.push(hint.finding_player);
        concerned.sort_unstable();
        concerned.dedup();

        for &target in &concerned {
            self.hints
                .set_status((team, target), hint.finding_player, hint.location, status);
        }
        out.mark_dirty();
        for target in concerned {
            self.on_changed_hints((team, target), out);
        }
    }

    /// One location's hint, reusing an existing one so its status survives
    /// (`MultiServer.py:1231-1256`).
    fn collect_location_hints(
        &self,
        key: SlotKey,
        slot: u32,
        location: i64,
        status: Option<HintStatus>,
    ) -> Vec<Hint> {
        crate::hints::collect_for_location(
            &self.data,
            &self.hints,
            key,
            slot,
            location,
            status,
            &|s, loc| {
                self.location_checks
                    .get(&(key.0, s))
                    .is_some_and(|c| c.contains(&loc))
            },
        )
    }

    /// A hint was banked: the slot's point balance moved, so tell it
    /// (`MultiServer.py:872-877`).
    fn on_new_hint(&mut self, key: SlotKey, out: &mut dyn EffectSink) {
        self.on_changed_hints(key, out);
        out.broadcast(
            Recipients::Slot(key),
            &[ServerPacket::RoomUpdate(Box::new(RoomUpdate {
                hint_points: Some(self.slot_points(key)),
                ..Default::default()
            }))],
        );
    }

    /// Push the slot's whole hint list to anything subscribed to its
    /// `_read_hints_*` key: how trackers stay current.
    ///
    /// Built as a bare map rather than through [`ServerPacket::echo`]: the
    /// reference constructs a fresh dict here, so the reply carries only `cmd`,
    /// `key` and `value`, with none of the `original_value`/`slot` fields a
    /// client-initiated `Set` would produce.
    fn on_changed_hints(&self, key: SlotKey, out: &mut dyn EffectSink) {
        let name = format!("_read_hints_{}_{}", key.0, key.1);
        let Some(subscribers) = self.stored_data_subscriptions.get(&name) else {
            return;
        };
        if subscribers.is_empty() {
            return;
        }
        let mut targets: Vec<ConnId> = subscribers.iter().copied().collect();
        targets.sort_unstable();

        let mut reply = Map::new();
        reply.insert("cmd".into(), Value::from("SetReply"));
        reply.insert("key".into(), Value::from(name));
        reply.insert("value".into(), self.hints_json(key));
        out.broadcast(Recipients::These(targets), &[ServerPacket::Echo(reply)]);
    }

    /// One slot's hints, as the `_read_hints_*` key exposes them.
    fn hints_json(&self, key: SlotKey) -> Value {
        Value::Array(
            self.hints
                .get(key)
                .iter()
                .map(|h| serde_json::to_value(pahoa_proto::Hint::from(h)).expect("hints serialize"))
                .collect(),
        )
    }

    pub fn hints_for(&self, key: SlotKey) -> &[Hint] {
        self.hints.get(key)
    }

    /// Replace a slot's hints wholesale.
    ///
    /// For restoring a save, and for an administrator clearing a slot's list.
    pub fn set_hints(&mut self, key: SlotKey, hints: Vec<Hint>) {
        self.hints.replace(key, hints);
    }

    /// How many hints a slot has paid for, which is what `hint_points` deducts.
    pub fn hints_used(&self, key: SlotKey) -> i64 {
        self.hints_used.get(&key).copied().unwrap_or(0)
    }

    // --- derived views ---------------------------------------------------

    /// The three modes clients are told about (`get_permissions`).
    ///
    /// `countdown_mode` is deliberately absent: the reference does not publish
    /// it, in `RoomInfo` or in the `RoomUpdate` that follows a `/option`, so a
    /// client has no representation for it to update.
    pub(crate) fn permissions(&self) -> BTreeMap<String, Permission> {
        BTreeMap::from([
            ("release".to_string(), self.options.release_mode),
            ("collect".to_string(), self.options.collect_mode),
            ("remaining".to_string(), self.options.remaining_mode),
        ])
    }

    fn room_info(&self) -> RoomInfo {
        let mut games: Vec<String> = self.data.games().into_iter().collect();
        games.sort();

        RoomInfo {
            version: SERVER_VERSION,
            generator_version: Version::from(self.data.generator_version),
            tags: self.options.tags.clone(),
            // "This room will ask you for a password", not "which mode it
            // uses". `RoomInfo` goes out before the slot name is known, so a
            // per-slot password cannot be reported per slot, and reporting
            // `false` would stop a client prompting for one it does need.
            password: self.password_required(),
            permissions: self.permissions(),
            hint_cost: self.options.hint_cost,
            location_check_points: self.options.location_check_points,
            games,
            datapackage_checksums: self
                .datapackage
                .checksums()
                .into_iter()
                .map(|(g, c)| (g.to_string(), c.to_string()))
                .collect(),
            seed_name: self.data.seed_name.clone(),
            time: self.start_time,
        }
    }

    /// Every slot, **groups and spectators included**, as `MultiServer.py` lists
    /// it: `player_names` is filled from all of `slot_info` (`:568-570`) and
    /// `get_players_package` walks that.
    ///
    /// This is a name table, not a roster. Clients build their entire
    /// `player_names` from it (`CommonClient.consume_players_package`) and then
    /// index it by any slot a packet names — and a hint whose receiving player is
    /// an item-link group names the group. Filtering this to players made kvui's
    /// hint tab raise `KeyError` on the group's id, and CommonClient's catch-all
    /// dropped the connection half a second after every connect. "Who is
    /// playing" is [`MultiData::player_slots`] and "who may connect" is
    /// [`MultiData::connectable_slots`]; neither belongs here.
    fn players_package(&self) -> Vec<NetworkPlayer> {
        self.data
            .teams()
            .flat_map(|team| {
                self.data
                    .slot_info
                    .iter()
                    .map(move |(slot, info)| NetworkPlayer {
                        team,
                        slot: *slot,
                        alias: self.slot_alias((team, *slot)),
                        name: info.name.clone(),
                    })
            })
            .collect()
    }

    fn slot_info_package(&self) -> BTreeMap<u32, NetworkSlot> {
        self.data
            .slot_info
            .iter()
            .map(|(slot, info)| (*slot, NetworkSlot::from_multidata(info)))
            .collect()
    }

    /// The slot's immutable name from the seed.
    pub(crate) fn slot_name(&self, key: SlotKey) -> String {
        self.data
            .slot_info
            .get(&key.1)
            .map(|i| i.name.clone())
            .unwrap_or_else(|| format!("Unknown slot {}", key.1))
    }

    /// `get_aliased_name` (`MultiServer.py:799-803`): how a slot is written in
    /// chat and in `NetworkPlayer.alias`.
    ///
    /// An alias does not *replace* the seed name, it prefixes it as `"Bob
    /// (SlotName)"`, so other players can still tell who is who.
    pub(crate) fn slot_alias(&self, key: SlotKey) -> String {
        let name = self.slot_name(key);
        match self.name_aliases.get(&key) {
            Some(alias) => format!("{alias} ({name})"),
            None => name,
        }
    }

    fn slot_game(&self, slot: u32) -> String {
        self.data
            .slot_info
            .get(&slot)
            .map(|i| i.game.clone())
            .unwrap_or_else(|| "Archipelago".to_string())
    }

    fn slot_data_json(&self, slot: u32) -> Option<Box<serde_json::value::RawValue>> {
        self.data
            .slot_data
            .get(&slot)
            .map(crate::slot_data::to_json)
    }

    /// How many locations a slot has checked.
    pub fn checked_count(&self, key: SlotKey) -> usize {
        self.location_checks.get(&key).map_or(0, |c| c.len())
    }

    fn checked_locations(&self, key: SlotKey) -> Vec<i64> {
        let mut v: Vec<i64> = self
            .location_checks
            .get(&key)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        v.sort_unstable();
        v
    }

    fn missing_locations(&self, key: SlotKey) -> Vec<i64> {
        let checked = self.location_checks.get(&key);
        self.data
            .locations
            .for_slot(key.1)
            .iter()
            .map(|e| e.location)
            .filter(|loc| checked.is_none_or(|c| !c.contains(loc)))
            .collect()
    }

    /// `location_check_points * checks - hint_cost_absolute * hints_used`
    /// (`MultiServer.py:1845-1852`).
    pub fn slot_points(&self, key: SlotKey) -> i64 {
        let checks = self.checked_count(key) as i64;
        let total = self.data.locations.count_for(key.1);
        let used = self.hints_used.get(&key).copied().unwrap_or(0);
        self.options.location_check_points as i64 * checks
            - self.options.hint_cost_for(total) * used
    }

    /// Connections that should receive text broadcasts, i.e. everyone
    /// authenticated without the `NoText` tag.
    /// Expand a [`Recipients`] into concrete connections.
    ///
    /// The production transport keeps its own membership indexes and expands
    /// these off the actor's critical path; this exists for tests and for any
    /// caller that only has the room. Sorted, so effect streams stay comparable
    /// between runs.
    pub fn resolve(&self, to: &Recipients) -> Vec<ConnId> {
        let mut v: Vec<ConnId> = match to {
            Recipients::All => self
                .clients
                .values()
                .filter(|c| c.auth)
                .map(|c| c.id)
                .collect(),
            Recipients::AllText => self
                .clients
                .values()
                .filter(|c| c.auth && !c.no_text)
                .map(|c| c.id)
                .collect(),
            Recipients::Slot(key) => self.by_slot.get(key).cloned().unwrap_or_default(),
            Recipients::SlotText(key) => self
                .by_slot
                .get(key)
                .into_iter()
                .flatten()
                .filter(|c| self.clients.get(c).is_some_and(|c| !c.no_text))
                .copied()
                .collect(),
            Recipients::AllTextAbout(key) => self
                .clients
                .values()
                .filter(|c| c.auth && !c.no_text && (!c.scoped() || (c.team, c.slot) == *key))
                .map(|c| c.id)
                .collect(),
            Recipients::AllTextFull => self
                .clients
                .values()
                .filter(|c| c.auth && !c.no_text && !c.scoped())
                .map(|c| c.id)
                .collect(),
            Recipients::SlotScopedText(key) => self
                .by_slot
                .get(key)
                .into_iter()
                .flatten()
                .filter(|c| {
                    self.clients
                        .get(c)
                        .is_some_and(|c| !c.no_text && c.scoped())
                })
                .copied()
                .collect(),
            Recipients::These(list) => list.clone(),
        };
        v.sort_unstable();
        v
    }

    /// Every open connection, authenticated or not.
    ///
    /// Counts sockets rather than players: a player commonly runs a game
    /// client, a text client and a tracker, and a connection that has not
    /// finished `Connect` is still one this process is holding.
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// When any slot last registered a *new* location check, as unix seconds.
    ///
    /// The room-wide `max()` of the same per-slot timers the tracker publishes
    /// as `activity_timers`, and the number an idle reaper actually wants:
    /// [`crate::metrics`]-style "somebody sent a packet" counts chat, `Sync`,
    /// `Get` and `StatusUpdate`, so a room where people are talking never looks
    /// idle. The reference reaps on exactly this value
    /// (`MultiServer.py:2671-2682`).
    ///
    /// `None` means **no slot has ever checked anything**, which is a real
    /// answer rather than a missing one: a room whose organizer is still
    /// getting people connected has that shape, and it is not the same as a
    /// check at the epoch. Callers are expected to distinguish the two; pahoa
    /// deliberately does not collapse it into a zero.
    ///
    /// Survives a restart: `activity_at` is persisted (`save.rs`).
    pub fn last_check_at(&self) -> Option<f64> {
        self.activity_at
            .values()
            .copied()
            .max_by(|a, b| a.total_cmp(b))
    }

    /// Whether a client will be asked for a password of some kind.
    ///
    /// Deliberately does not say *which* mode, and per-slot passwords cannot be
    /// reported per slot anyway on a surface that has no slot in hand.
    pub fn password_required(&self) -> bool {
        self.options.password.is_some() || self.options.slot_passwords.is_some()
    }

    /// Snapshot everything the tracker API reports.
    ///
    /// Cheap on purpose (`Arc` clones and small copies) because the caller
    /// renders megabytes from it and must not do that while holding the actor.
    /// See [`crate::tracker`].
    pub fn tracker_data(&self) -> crate::tracker::TrackerData {
        use crate::tracker::{TrackerData, TrackerGroup, TrackerSlot};

        let empty_checks: Arc<HashSet<i64>> = Arc::new(HashSet::new());
        let empty_items: Arc<Vec<NetworkItem>> = Arc::new(Vec::new());

        // Every `(team, slot)`, not every slot: the tracker document already
        // carries a team per row, and one that walked slots alone would show a
        // single team's progress under a field claiming to name which.
        let slots: Vec<TrackerSlot> = self
            .data
            .teams()
            .flat_map(|team| self.data.slot_info.iter().map(move |s| (team, s)))
            .map(|(team, (number, info))| {
                let key = (team, *number);
                TrackerSlot {
                    team,
                    slot: *number,
                    game: info.game.clone(),
                    alias: self.name_aliases.get(&key).cloned(),
                    status: self.status(key),
                    total_locations: self.data.locations.count_for(*number),
                    playing: info.slot_type == pahoa_multidata::SlotType::Player,
                    checks: self
                        .location_checks
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(|| Arc::clone(&empty_checks)),
                    // The remote queue, matching the reference's
                    // `(team, player, True)`.
                    items_received: self
                        .received_items
                        .get(&(key.0, *number, true))
                        .cloned()
                        .unwrap_or_else(|| Arc::clone(&empty_items)),
                    hints: self.hints.shared(key),
                    last_activity: self.activity_at.get(&key).copied(),
                    last_connection: self.connected_at.get(&key).copied(),
                }
            })
            .collect();

        let groups: Vec<TrackerGroup> = self
            .data
            .slot_info
            .iter()
            .filter(|(_, info)| !info.group_members.is_empty())
            .map(|(number, info)| TrackerGroup {
                slot: *number,
                name: info.name.clone(),
                members: info.group_members.clone(),
            })
            .collect();

        let total_checks = vec![(0u32, slots.iter().map(|s| s.checks.len()).sum())];

        TrackerData {
            datapackage: self
                .data
                .games()
                .into_iter()
                .map(|game| {
                    let checksum = self
                        .datapackage
                        .get(&game)
                        .and_then(|names| names.package.checksum.clone());
                    (game, checksum)
                })
                .collect(),
            slots,
            groups,
            total_checks,
        }
    }

    /// Whether a slot has any connection on a scoped feed.
    ///
    /// The question the item router asks per message, so it is a lookup in the
    /// index the room already maintains rather than a scan.
    fn has_scoped(&self, key: SlotKey) -> bool {
        self.by_slot.get(&key).is_some_and(|conns| {
            conns.iter().any(|c| {
                self.clients
                    .get(c)
                    .is_some_and(|c| c.scoped() && !c.no_text)
            })
        })
    }

    /// How many authenticated connections a slot has open.
    ///
    /// A player commonly has several (a game client, a text client, a tracker)
    /// so this is a count rather than a flag, and zero is what "not connected"
    /// means.
    pub fn connections_for(&self, key: SlotKey) -> usize {
        self.by_slot.get(&key).map_or(0, |conns| conns.len())
    }

    /// All authenticated connections.
    pub fn all_conns(&self) -> Vec<ConnId> {
        self.resolve(&Recipients::All)
    }

    /// The key-value store, for tests. Saving goes through [`Room::snapshot`].
    pub fn stored_data(&self) -> &HashMap<String, Arc<Value>> {
        &self.stored_data
    }

    /// What the data store would occupy if written out: every key plus its
    /// value's compact JSON encoding.
    ///
    /// **Worth watching because nothing bounds it.** Keys are arbitrary client
    /// strings and a single value may be [`pahoa_datastore::MAX_RESULT_LEN`],
    /// so the store grows only as fast as clients write to it, and all of it
    /// goes into every save. A room whose saves are getting slow says so here
    /// first.
    pub fn stored_data_bytes(&self) -> u64 {
        self.stored_data_bytes
    }

    /// Subscribed keys, and total `SetNotify` subscriptions across them.
    ///
    /// The two differ by fan-out, which is the point: one key watched by two
    /// thousand trackers turns every `Set` on it into two thousand deliveries,
    /// and that shows up in the outbound byte counters with nothing to explain
    /// it. Walks the *subscription* map, which holds one entry per watched key,
    /// never the data map, which is the one that gets large.
    pub fn stored_data_subscriptions(&self) -> (usize, usize) {
        (
            self.stored_data_subscriptions.len(),
            self.stored_data_subscriptions
                .values()
                .map(HashSet::len)
                .sum(),
        )
    }

    // --- persistence -----------------------------------------------------

    /// Take a consistent point-in-time copy of everything persistent.
    ///
    /// Runs on the actor, so it must stay O(slots): every bulky field is an
    /// `Arc` clone. Nothing here allocates per location, per item or per hint,
    /// which is what keeps a save off the room's critical path however slow the
    /// backing store turns out to be.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            seed_name: self.data.seed_name.clone(),
            options: self.options.clone(),
            rng_state: self.rng.to_state().to_vec(),
            location_checks: self
                .location_checks
                .iter()
                .map(|(k, v)| (*k, Arc::clone(v)))
                .collect(),
            received_items: self
                .received_items
                .iter()
                .map(|(k, v)| (*k, Arc::clone(v)))
                .collect(),
            hints: self
                .hints
                .slots()
                .map(|(k, v)| (*k, Arc::clone(v)))
                .collect(),
            hints_used: self.hints_used.iter().map(|(k, v)| (*k, *v)).collect(),
            name_aliases: self
                .name_aliases
                .iter()
                .map(|(k, v)| (*k, v.clone()))
                .collect(),
            client_game_state: self
                .client_game_state
                .iter()
                .map(|(k, v)| (*k, *v))
                .collect(),
            group_collected: self
                .group_collected
                .iter()
                .map(|(k, v)| (*k, v.iter().copied().collect()))
                .collect(),
            allow_releases: self.allow_releases.iter().copied().collect(),
            locked_slots: self.locked_slots.iter().copied().collect(),
            // Empty filters are kept, not skipped: an explicitly empty one is a
            // slot opting out of the room's, and dropping it at save time would
            // silently restore inheritance on the next restart.
            filters: self
                .filters
                .iter()
                .map(|(key, f)| (key.clone(), Arc::new(f.to_json())))
                .collect(),
            stored_data: self
                .stored_data
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect(),
            activity_at: seconds(&self.activity_at),
            connected_at: seconds(&self.connected_at),
        }
    }

    /// Restore a snapshot over a freshly constructed room.
    ///
    /// Refuses a save from a different seed. The reference compares
    /// `connect_names` and raises (`MultiServer.py:686-687`); refusing either
    /// way is right, because one seed's checks against another's location table
    /// would present as corruption rather than as an error.
    ///
    /// Everything the save carries is replaced wholesale rather than merged.
    /// The reference `update`s these maps onto whatever the fresh room built,
    /// which differs only for slots the save does not mention, and since every
    /// map is keyed by slot, both approaches leave those untouched.
    ///
    /// Live connections are deliberately not part of a save: a restored room
    /// starts with nobody attached, and clients resync on `Connect`.
    pub fn restore(&mut self, snapshot: Snapshot) -> Result<(), SaveError> {
        if snapshot.seed_name != self.data.seed_name {
            return Err(SaveError::WrongSeed {
                expected: self.data.seed_name.clone(),
                found: snapshot.seed_name,
            });
        }
        let Some(rng) = PyRandom::from_state(&snapshot.rng_state) else {
            return Err(SaveError::Malformed("random state is the wrong shape"));
        };

        // Everything except the secrets, which the save deliberately does not
        // carry (see `save::encode_options`). Restoring wholesale would replace
        // the configured passwords with the `None` the decoder produces, which
        // is the same bug in the other direction: a room that quietly stopped
        // asking for the password it was started with.
        self.options = RoomOptions {
            password: self.options.password.take(),
            server_password: self.options.server_password.take(),
            slot_passwords: std::mem::take(&mut self.options.slot_passwords),
            ..snapshot.options
        };
        // Timestamps a tracker reports. Restored because an async outlives the
        // process serving it, and a restarted room that reported "never
        // connected" for everyone would lose the one signal that distinguishes
        // an abandoned slot from an active one.
        self.activity_at = float_seconds(snapshot.activity_at);
        self.connected_at = float_seconds(snapshot.connected_at);
        self.rng = rng;
        self.location_checks = snapshot.location_checks.into_iter().collect();
        self.received_items = snapshot.received_items.into_iter().collect();
        self.hints = HintStore::default();
        for (key, list) in snapshot.hints {
            self.hints
                .replace(key, Arc::try_unwrap(list).unwrap_or_else(|a| (*a).clone()));
        }
        self.hints_used = snapshot.hints_used.into_iter().collect();
        self.name_aliases = snapshot.name_aliases.into_iter().collect();
        self.client_game_state = snapshot.client_game_state.into_iter().collect();
        self.group_collected = snapshot
            .group_collected
            .into_iter()
            .map(|(group, members)| (group, members.into_iter().collect()))
            .collect();
        self.allow_releases = snapshot.allow_releases.into_iter().collect();
        self.locked_slots = snapshot.locked_slots.into_iter().collect();
        // A filter that fails to parse is dropped rather than refusing the
        // whole save: the rules were validated when they were set, so this can
        // only mean a downgrade in the vocabulary, and losing one filter is
        // better than losing the room.
        self.filters = snapshot
            .filters
            .into_iter()
            .filter_map(|(key, rules)| {
                match crate::filter::Filter::from_json(&rules) {
                    Ok(filter) => Some((key, filter)),
                    Err(e) => {
                        tracing::warn!(%key, error = %e, "dropping a saved filter this build cannot read");
                        None
                    }
                }
            })
            .collect();
        self.stored_data = snapshot.stored_data.into_iter().collect();
        // The one place the total is measured rather than adjusted. It is a
        // whole-store walk, which is affordable exactly once, at startup,
        // before the listener binds.
        self.stored_data_bytes = self
            .stored_data
            .iter()
            .map(|(key, value)| entry_bytes(key, value) as u64)
            .sum();

        Ok(())
    }

    pub fn shutdown(&mut self, out: &mut dyn EffectSink) {
        // Said before the closes, so a client learns why its socket went away
        // rather than inferring it from a disconnect. Whether it arrives depends
        // on the transport draining afterwards, which is the caller's job.
        self.broadcast_result(
            "The room is closing. Your progress is saved; reconnect in a moment.".to_string(),
            out,
        );

        for conn in self.clients.keys().copied().collect::<Vec<_>>() {
            out.close(conn, CloseReason::ServerShutdown);
        }
        self.clients.clear();
        self.by_slot.clear();
    }
}

/// Parse the `{team}_{slot}` suffix of a `_read_` key.
/// Room clock to save format: whole unix seconds, sorted for a stable encoding.
///
/// The room holds these as the `f64` its clock is; RFC 1123, which is what the
/// tracker renders them as, has no room for anything finer.
fn seconds(timers: &HashMap<SlotKey, f64>) -> Vec<(SlotKey, u64)> {
    let mut out: Vec<(SlotKey, u64)> = timers
        .iter()
        .map(|(key, at)| (*key, at.max(0.0) as u64))
        .collect();
    out.sort_unstable_by_key(|(key, _)| *key);
    out
}

/// The counterpart of [`seconds`].
fn float_seconds(timers: Vec<(SlotKey, u64)>) -> HashMap<SlotKey, f64> {
    timers
        .into_iter()
        .map(|(key, at)| (key, at as f64))
        .collect()
}

/// What a filter rule can name a packet the slot sent, if anything.
///
/// `None` means "not addressable by a filter", which is every packet carrying
/// progression. See [`crate::filter`] for why that set is closed and why it is
/// expressed as an absence here rather than as a check at the rule boundary
/// only. The label is the qualifier a rule may narrow on: a bounce's tags, and
/// nothing else so far.
fn from_slot_kind(packet: &ClientPacket) -> Option<(crate::filter::Kind, Vec<String>)> {
    use crate::filter::Kind;
    match packet {
        // Every tag, not the first: a bounce routinely carries `["AP",
        // "DeathLink"]`, and a rule naming `DeathLink` must match it.
        ClientPacket::Bounce(b, _) => Some((Kind::Bounce, b.tags.clone().ok().unwrap_or_default())),
        ClientPacket::Set(..) => Some((Kind::Set, Vec::new())),
        ClientPacket::StatusUpdate(_) => Some((Kind::StatusUpdate, Vec::new())),
        // Mutes the slot. Note this catches `!` commands too, because a `Say`
        // *is* the command. See `filter::Kind::Say`.
        ClientPacket::Say(_) => Some((Kind::Say, Vec::new())),
        _ => None,
    }
}

/// What one data-storage entry costs, key included.
///
/// The key counts because it is client-supplied and unbounded too: a client
/// writing ten thousand long keys with `null` values is a store that grows
/// without a single byte of it appearing in the values.
fn entry_bytes(key: &str, value: &Value) -> usize {
    key.len() + pahoa_datastore::metrics::json_len(value)
}

fn parse_team_slot(s: &str) -> Option<(u32, u32)> {
    let (team, slot) = s.split_once('_')?;
    Some((team.parse().ok()?, slot.parse().ok()?))
}

impl Room {
    /// The `(team, slot)` a `_read_hints_*` / `_read_client_status_*` key names,
    /// if it names one that exists.
    ///
    /// **Existence is the whole job.** The reference does not parse these keys
    /// at all: it registers one closure per real `(0, slot)` at load
    /// (`MultiServer.py:530-533`), so `hints_9_999` is simply not a read key
    /// and a `Get` for it falls through to ordinary datastorage and answers
    /// null. Parsing without checking answered `[]` instead: a made-up team or
    /// slot got a plausible empty hint list, which is a different value for a
    /// key the reference says nothing about.
    fn read_key(&self, s: &str) -> Option<SlotKey> {
        let (team, slot) = parse_team_slot(s)?;
        let known = self.data.teams().any(|t| t == team) && self.data.slot_info.contains_key(&slot);
        known.then_some((team, slot))
    }
}

/// Name groups as the `_read_*_name_groups_*` keys expose them.
///
/// An unknown game yields an empty object rather than null, matching how
/// Python's `KeyedDefaultDict` behaves for a missing entry.
fn groups_to_json(groups: Option<&BTreeMap<String, Vec<String>>>) -> Value {
    match groups {
        Some(g) => Value::Object(
            g.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        Value::Array(v.iter().cloned().map(Value::from).collect()),
                    )
                })
                .collect(),
        ),
        None => Value::Object(Map::new()),
    }
}
