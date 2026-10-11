//! What a `GetDataPackage` costs the actor.
//!
//! This is the one reply whose size is set by the *seed* rather than by
//! anything a client did, and on a many-game seed it is megabytes. Everything
//! else the room emits is bounded by a slot's location count or a chunk size.
//!
//! The number matters because of where the work happens. The actor owns `Room`
//! and awaits only its mailbox, so any millisecond spent building a reply is a
//! millisecond no other client's packet is processed, and `GetDataPackage`
//! needs no authentication, so any connection can ask for it repeatedly.
//!
//! The second half of the file is what a request *selects*, which 0.6.8
//! changed and the protocol doc still describes the old way.

mod common;

use common::*;
use pahoa_proto::{ClientPacket, ServerPacket, client as cmd};
use pahoa_room::{ConnId, Recorder, Room, RoomOptions};
use std::time::Instant;

const FIXTURE: &str = "AP_14318265276849580066.archipelago";

fn encoded_size(sink: &Recorder, conn: ConnId, room: &Room) -> usize {
    sink.packets_for(conn, room)
        .into_iter()
        .filter(|p| matches!(p, ServerPacket::DataPackage(_)))
        .map(|p| pahoa_proto::encode(std::slice::from_ref(p)).len())
        .sum()
}

#[test]
fn a_full_datapackage_reply_stays_off_the_critical_path() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let all: Vec<String> = data.games().into_iter().collect();
    let games = all.len();
    let mut room = room_for(data, RoomOptions::default());

    let conn = ConnId(1);
    let mut sink = Recorder::default();
    room.on_connect(conn, &mut sink);

    // Every game, named. Since 0.6.8 that is the only way to ask for the whole
    // package: an absent `games` selects nothing, so leaving it off here would
    // make this a scale test that measures an empty reply.
    //
    // Unauthenticated, deliberately: `GetDataPackage` is one of the two packets
    // accepted before `Connect`, so this is reachable by anyone who can open a
    // socket (`MultiServer.py:2026`).
    let mut sink = Recorder::default();
    let started = Instant::now();
    room.handle(
        conn,
        ClientPacket::GetDataPackage(cmd::GetDataPackage {
            games: Some(all.clone()),
        }),
        &mut sink,
    );
    let elapsed = started.elapsed();

    // Encoding is on the actor too (`Dispatcher::send` serializes inline)
    // so the honest cost is both phases, not just the handler.
    let encoding = Instant::now();
    let bytes = encoded_size(&sink, conn, &room);
    let encoding = encoding.elapsed();

    eprintln!(
        "GetDataPackage: {games} games, {bytes} bytes, \
         built in {elapsed:?} + encoded in {encoding:?} = {:?} on the actor",
        elapsed + encoding
    );
    assert!(bytes > 0, "a reply should have been produced");

    // The reply is rendered once at construction, so the handler should be a
    // refcount bump: measured at ~4 µs against 4.6 ms when it cloned every
    // name table and serialized them per request. The bound is generous
    // because this runs on whatever CI happens to be; it is set to catch a
    // return to per-request building, not to police microseconds.
    assert!(
        elapsed < std::time::Duration::from_micros(500),
        "the handler took {elapsed:?}, which suggests it is rebuilding the \
         package per request again; the actor is blocked for that long, once \
         per request, for anyone who can open a socket"
    );

    // Encoding is the irreducible part: the bytes have to reach a frame. It is
    // a copy of pre-rendered JSON rather than a serialization of the tables.
    assert!(
        encoding < std::time::Duration::from_millis(5),
        "encoding took {encoding:?}, so the pre-rendered value is not being \
         passed through verbatim"
    );
}

#[test]
fn a_subset_request_costs_only_what_it_asks_for() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let all: Vec<String> = {
        let mut names: Vec<String> = data.games().into_iter().collect();
        names.sort();
        names
    };
    let one = all.first().expect("fixture has games").clone();
    let mut room = room_for(data, RoomOptions::default());

    let conn = ConnId(1);
    let mut sink = Recorder::default();
    room.on_connect(conn, &mut sink);

    let mut sink = Recorder::default();
    room.handle(
        conn,
        ClientPacket::GetDataPackage(cmd::GetDataPackage {
            games: Some(vec![one.clone()]),
        }),
        &mut sink,
    );

    let subset = encoded_size(&sink, conn, &room);

    let mut sink = Recorder::default();
    room.handle(
        conn,
        ClientPacket::GetDataPackage(cmd::GetDataPackage {
            games: Some(all.clone()),
        }),
        &mut sink,
    );
    let full = encoded_size(&sink, conn, &room);

    eprintln!("subset ({one}): {subset} bytes against {full} for everything");
    assert!(
        subset < full,
        "asking for one game should not cost the whole package"
    );
}

// --- what a request selects -----------------------------------------------

/// The games named in the one `DataPackage` reply, sorted.
///
/// Read back out of the encoded JSON rather than off the packet, because the
/// claim is about what a client receives and the reply carries a pre-rendered
/// value that nothing else in the test can see into.
fn games_in_reply(sink: &Recorder, conn: ConnId, room: &Room) -> Vec<String> {
    let replies: Vec<String> = sink
        .packets_for(conn, room)
        .into_iter()
        .filter(|p| matches!(p, ServerPacket::DataPackage(_)))
        .map(|p| pahoa_proto::encode(std::slice::from_ref(p)))
        .collect();
    assert_eq!(replies.len(), 1, "expected exactly one DataPackage reply");

    let parsed: serde_json::Value = serde_json::from_str(&replies[0]).expect("valid JSON");
    let mut names: Vec<String> = parsed[0]["data"]["games"]
        .as_object()
        .expect("the reply carries a games object even when it is empty")
        .keys()
        .cloned()
        .collect();
    names.sort();
    names
}

fn ask(room: &mut Room, conn: ConnId, games: Option<Vec<String>>) -> Recorder {
    let mut sink = Recorder::default();
    room.handle(
        conn,
        ClientPacket::GetDataPackage(cmd::GetDataPackage { games }),
        &mut sink,
    );
    sink
}

/// **A request that names nothing selects nothing**, which is 0.6.8 dropping
/// the whole-package fallback (`MultiServer.py:2026-2031`).
///
/// It reads like a bug because the protocol doc still calls `games` merely
/// optional, and it is not one: the commit that did it says "the back compat
/// for `GetDataPackage` without games was finally dropped". An empty object is
/// the answer, not an error and not a missing key, so a client that asks wrong
/// gets a well-formed reply it can see is empty.
#[test]
fn a_request_naming_no_games_selects_none_of_them() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let all: Vec<String> = data.games().into_iter().collect();
    let one = all.first().expect("fixture has games").clone();
    let mut room = room_for(data, RoomOptions::default());

    let conn = ConnId(1);
    room.on_connect(conn, &mut Recorder::default());

    // The control first, so a test that returned nothing for *everything*
    // could not pass: naming a game still works.
    let sink = ask(&mut room, conn, Some(vec![one.clone()]));
    assert_eq!(
        games_in_reply(&sink, conn, &room),
        vec![one.clone()],
        "a named game should come back"
    );

    let sink = ask(&mut room, conn, None);
    assert!(
        games_in_reply(&sink, conn, &room).is_empty(),
        "an absent `games` used to mean everything and now means nothing"
    );

    let sink = ask(&mut room, conn, Some(Vec::new()));
    assert!(
        games_in_reply(&sink, conn, &room).is_empty(),
        "an empty list selects nothing, as it always did"
    );

    // An unknown name is simply not in the intersection: the reference builds
    // this as a filter over what it holds, so there is nothing to refuse.
    let sink = ask(&mut room, conn, Some(vec!["No Such Game".to_string()]));
    assert!(
        games_in_reply(&sink, conn, &room).is_empty(),
        "an unknown game is absent from the reply rather than an error"
    );

    // And a mixed request yields only the half that exists.
    let sink = ask(
        &mut room,
        conn,
        Some(vec![one.clone(), "No Such Game".to_string()]),
    );
    assert_eq!(games_in_reply(&sink, conn, &room), vec![one]);
}
