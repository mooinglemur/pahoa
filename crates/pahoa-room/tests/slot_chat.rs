//! The admin API's `chat` verb: a slot speaking with no connection.
//!
//! The standard throughout is a client's own `Say`, so most of these run the
//! same line both ways in twin rooms and compare.

mod common;

use common::*;
use pahoa_proto::{Arg, ClientPacket, Permission, ServerPacket, client as cmd};
use pahoa_room::filter::Filter;
use pahoa_room::{AdminCommand, AdminOutcome, Event, Recorder, Room, RoomOptions};

const FIXTURE: &str = "AP_14318265276849580066.archipelago";

fn say(text: &str) -> ClientPacket {
    ClientPacket::Say(cmd::Say {
        text: Arg::Ok(text.to_string()),
    })
}

fn chat(room: &mut Room, slot: u32, text: &str, sink: &mut Recorder) -> AdminOutcome {
    room.admin(
        AdminCommand::Chat {
            slot,
            text: text.to_string(),
        },
        sink,
    )
}

/// A room with nobody in it, its first player slot, and that slot's identity.
fn empty_room(options: RoomOptions) -> Option<(Room, u32, String, String)> {
    let data = load(FIXTURE)?;
    let (slot, name, game) = first_player(&data);
    Some((room_for(data, options), slot, name, game))
}

fn cheap_hints() -> RoomOptions {
    RoomOptions {
        hint_cost: 0,
        ..Default::default()
    }
}

/// What reached the room at large, comparable across rooms.
fn broadcasts(sink: &Recorder) -> Vec<String> {
    sink.broadcasts().map(|b| format!("{b:?}")).collect()
}

fn journal(sink: &Recorder) -> Vec<String> {
    sink.journal_events
        .iter()
        .map(|e| e.as_value().to_string())
        .collect()
}

/// The lines sent privately to a connection, as `output` should carry them.
fn private_lines(sink: &Recorder) -> Vec<String> {
    sink.events
        .iter()
        .filter_map(|e| match e {
            Event::Send { msgs, .. } => Some(msgs),
            _ => None,
        })
        .flatten()
        .filter_map(|p| match p {
            ServerPacket::PrintJSON(m) => Some(m),
            _ => None,
        })
        .flat_map(|m| {
            let text: String = m.data.iter().filter_map(|p| p.text.as_deref()).collect();
            text.lines().map(str::to_string).collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn a_line_lands_exactly_as_a_clients_say_does() {
    if skip_without(FIXTURE) {
        return;
    }
    for line in [
        "hello everyone",
        "  padded",
        "!help",
        "!license",
        "!status",
        "!missing",
        "!checked",
        "!remaining",
        "!collect",
        "!countdown 5",
        "!alias Bob",
        "!hint",
        "!nonsense",
        "!adminfoo",
    ] {
        let (mut by_client, slot, name, game) = empty_room(RoomOptions::default()).unwrap();
        let (mut by_admin, ..) = empty_room(RoomOptions::default()).unwrap();
        // Connected in both, so that the only difference is who spoke.
        let conn = join(&mut by_client, 1, &name, &game, 0b111);
        join(&mut by_admin, 1, &name, &game, 0b111);

        let (mut said, mut sent) = (Recorder::default(), Recorder::default());
        by_client.handle(conn, say(line), &mut said);
        let outcome = chat(&mut by_admin, slot, line, &mut sent);

        assert!(outcome.ok, "{line}: {:?}", outcome.output);
        assert_eq!(broadcasts(&said), broadcasts(&sent), "{line}");
        assert_eq!(journal(&said), journal(&sent), "{line}");
        assert!(sent.journal_events_of("admin").is_empty(), "{line}");
        assert!(
            private_lines(&sent).is_empty(),
            "{line}: a sibling was told"
        );

        let mut expected = private_lines(&said);
        if line == "!hint" {
            // Precollected hints come as a broadcast to the slot.
            let hints = outcome.output.len() - expected.len();
            assert!(
                outcome.output[..hints]
                    .iter()
                    .all(|l| l.contains("[Hint]: "))
            );
            expected = [&outcome.output[..hints], &expected].concat();
        }
        assert_eq!(outcome.output, expected, "{line}");
    }
}

#[test]
fn plain_chat_is_answered_with_nothing_and_leaves_one_chat_record() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, slot, name, _) = empty_room(RoomOptions::default()).unwrap();
    let mut sink = Recorder::default();
    let outcome = chat(&mut room, slot, "hello", &mut sink);

    assert!(outcome.ok);
    assert!(outcome.output.is_empty(), "{:?}", outcome.output);
    assert_eq!(sink.journal_events.len(), 1);
    let row = sink.journal_events[0].as_value();
    assert_eq!(row["type"], "chat");
    assert_eq!(row["slot"], slot);
    assert_eq!(row["text"], format!("{name}: hello"));
}

#[test]
fn players_is_answered_with_nobody_connected() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, slot, ..) = empty_room(RoomOptions::default()).unwrap();
    let outcome = chat(&mut room, slot, "!players", &mut Recorder::default());
    assert!(
        outcome
            .output
            .iter()
            .any(|l| l.starts_with("0 players of ")),
        "speaking must not read as connecting: {:?}",
        outcome.output
    );
    assert_eq!(room.connections_for((0, slot)), 0);
}

/// The hints come back rendered, in the order a client on the slot is sent them.
#[test]
fn a_hint_is_shown_by_name_to_a_caller_with_no_connection() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let (slot, name, game) = richest_player(&data);
    let item = {
        let room = room_for(data.clone(), cheap_hints());
        most_owed_item(&room, slot).expect("an item to hint")
    };
    let line = format!("!hint {item}");

    let mut room = room_for(data.clone(), cheap_hints());
    let outcome = chat(&mut room, slot, &line, &mut Recorder::default());
    let hints: Vec<&String> = outcome
        .output
        .iter()
        .filter(|l| l.starts_with("[Hint]: "))
        .collect();
    assert!(!hints.is_empty(), "{:?}", outcome.output);
    assert!(
        hints
            .iter()
            .all(|l| l.starts_with(&format!("[Hint]: {name}'s {item} is at "))),
        "{hints:?}"
    );

    // The locations, in the order a connected client hears them.
    let mut twin = room_for(data.clone(), cheap_hints());
    let conn = join(&mut twin, 1, &name, &game, 0b111);
    let mut sink = Recorder::default();
    twin.handle(conn, say(&line), &mut sink);
    let heard: Vec<String> = sink
        .packets_for(conn, &twin)
        .into_iter()
        .filter_map(|p| match p {
            ServerPacket::PrintJSON(m) => m.item,
            _ => None,
        })
        .map(|i| {
            let game = &data.slot_info[&i.player].game;
            let names = twin.datapackage().get(game).expect("the finder's game");
            names.location_name(i.location)
        })
        .collect();
    assert_eq!(heard.len(), hints.len());
    for (line, location) in hints.iter().zip(&heard) {
        assert!(line.contains(&format!(" is at {location} in ")), "{line}");
    }
}

#[test]
fn a_mode_that_binds_the_player_binds_this() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, slot, ..) = empty_room(RoomOptions {
        release_mode: Permission::Disabled,
        item_cheat: false,
        ..Default::default()
    })
    .unwrap();
    let mut sink = Recorder::default();

    let outcome = chat(&mut room, slot, "!release", &mut sink);
    assert!(outcome.ok, "it ran and said no, as it would to a client");
    assert!(outcome.output[0].contains("releasing has been disabled"));
    assert!(sink.journal.is_empty() && sink.journal_events_of("release").is_empty());

    let outcome = chat(&mut room, slot, "!getitem Anything", &mut sink);
    assert_eq!(outcome.output, ["Cheating is disabled."]);
}

/// Asserts a line was not accepted, and that nothing at all came of it.
fn assert_refused(room: &mut Room, slot: u32, line: &str, reason: &str) {
    let mut sink = Recorder::default();
    let outcome = chat(room, slot, line, &mut sink);
    assert!(!outcome.ok, "{line:?} was accepted");
    assert_eq!(outcome.output.len(), 1);
    assert!(outcome.output[0].contains(reason), "{:?}", outcome.output);
    assert!(sink.events.is_empty(), "{line:?}: {:?}", sink.events);
    assert!(sink.journal_events.is_empty(), "{:?}", sink.journal_events);
}

#[test]
fn a_locked_slot_is_refused_until_it_is_unlocked() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, slot, ..) = empty_room(RoomOptions::default()).unwrap();
    room.lock_slot((0, slot), true);
    assert_refused(&mut room, slot, "hello", "locked");
    room.lock_slot((0, slot), false);
    assert!(chat(&mut room, slot, "hello", &mut Recorder::default()).ok);
}

#[test]
fn a_muted_slot_is_refused_and_its_commands_with_it() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, slot, ..) = empty_room(RoomOptions::default()).unwrap();
    let mute = Filter::from_json(&serde_json::json!([
        {"direction": "from_slot", "kind": "say"}
    ]))
    .unwrap();
    room.set_filter(Some((0, slot)), Some(mute), &mut Recorder::default());
    assert_refused(&mut room, slot, "hello", "muted");
    assert_refused(&mut room, slot, "!players", "muted");
}

#[test]
fn admin_is_refused_in_every_spelling_that_would_dispatch_to_it() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, slot, ..) = empty_room(RoomOptions {
        server_password: Some("hunter2".to_string()),
        ..Default::default()
    })
    .unwrap();
    for line in [
        "!admin",
        "!admin login hunter2",
        " !admin login hunter2",
        "\"!admin\" login hunter2",
        "'!admin' login hunter2",
        "\\!admin login hunter2",
        "!ADMIN login hunter2",
        "!ad\"min\" login hunter2",
    ] {
        assert_refused(&mut room, slot, line, "!admin");
    }
}

#[test]
fn unprintable_text_and_unknown_slots_are_refused() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, slot, ..) = empty_room(RoomOptions::default()).unwrap();
    assert_refused(&mut room, slot, "two\nlines", "cannot display");
    assert_refused(&mut room, 9999, "hello", "9999");
}
