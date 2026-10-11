//! Data storage and Bounce, at the room level.

mod common;

use common::*;
use pahoa_proto::{Arg, ClientPacket, ServerPacket, client as cmd};
use pahoa_room::{ConnId, Recorder, Room, RoomOptions};
use serde_json::{Map, Value, json};

const FIXTURE: &str = "AP_14318265276849580066.archipelago";

fn raw(cmd_name: &str, fields: &[(&str, Value)]) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("cmd".into(), Value::String(cmd_name.into()));
    for (k, v) in fields {
        m.insert((*k).to_string(), v.clone());
    }
    m
}

fn get(keys: &[&str]) -> ClientPacket {
    let list: Vec<Value> = keys.iter().map(|k| json!(k)).collect();
    ClientPacket::Get(
        cmd::Get {
            keys: Arg::Ok(keys.iter().map(|k| json!(k)).collect()),
        },
        raw("Get", &[("keys", Value::Array(list))]),
    )
}

fn set(key: &str, ops: &[(&str, Value)], want_reply: bool) -> ClientPacket {
    let ops_json: Vec<Value> = ops
        .iter()
        .map(|(o, v)| json!({"operation": o, "value": v}))
        .collect();
    ClientPacket::Set(
        Box::new(cmd::Set {
            key: Arg::Ok(key.to_string()),
            default: None,
            want_reply,
            operations: Arg::Ok(ops_json.clone()),
        }),
        raw(
            "Set",
            &[
                ("key", json!(key)),
                ("want_reply", json!(want_reply)),
                ("operations", Value::Array(ops_json)),
            ],
        ),
    )
}

/// Extract the echo payloads a connection received.
fn echoes<'a>(sink: &'a Recorder, conn: ConnId, room: &Room) -> Vec<&'a Map<String, Value>> {
    sink.packets_for(conn, room)
        .into_iter()
        .filter_map(|p| match p {
            ServerPacket::Echo(m) => Some(m),
            _ => None,
        })
        .collect()
}

fn setup() -> Option<(Room, ConnId)> {
    let data = load(FIXTURE)?;
    let (_, name, game) = first_player(&data);
    let mut room = room_for(data, RoomOptions::default());
    let conn = join(&mut room, 1, &name, &game, 0b001);
    Some((room, conn))
}

#[test]
fn getting_an_absent_key_yields_null() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, conn) = setup().unwrap();
    let mut sink = Recorder::default();

    room.handle(conn, get(&["nothing_here"]), &mut sink);

    let replies = echoes(&sink, conn, &room);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["cmd"], json!("Retrieved"));
    assert_eq!(replies[0]["keys"], json!({"nothing_here": null}));
}

#[test]
fn retrieved_carries_unknown_client_fields_through() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, conn) = setup().unwrap();
    let mut sink = Recorder::default();

    // The reply is the request map mutated in place, so a client's own
    // correlation tag has to survive.
    let packet = ClientPacket::Get(
        cmd::Get {
            keys: Arg::Ok(vec![json!("k")]),
        },
        raw("Get", &[("keys", json!(["k"])), ("my_tag", json!(99))]),
    );
    room.handle(conn, packet, &mut sink);

    let replies = echoes(&sink, conn, &room);
    assert_eq!(replies[0]["my_tag"], json!(99));
    // And `cmd` keeps its original position.
    assert_eq!(replies[0].keys().next().map(String::as_str), Some("cmd"));
}

#[test]
fn a_set_stores_the_value_and_reports_both_sides() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, conn) = setup().unwrap();
    let mut sink = Recorder::default();

    room.handle(conn, set("counter", &[("add", json!(5))], true), &mut sink);

    let replies = echoes(&sink, conn, &room);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["cmd"], json!("SetReply"));
    // An absent key defaults to 0, not null.
    assert_eq!(replies[0]["original_value"], json!(0));
    assert_eq!(replies[0]["value"], json!(5));
    assert_eq!(*room.stored_data()["counter"], json!(5));
    assert!(sink.dirty);
}

#[test]
fn no_reply_is_sent_unless_asked_for() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, conn) = setup().unwrap();
    let mut sink = Recorder::default();

    room.handle(
        conn,
        set("quiet", &[("replace", json!(1))], false),
        &mut sink,
    );

    assert!(echoes(&sink, conn, &room).is_empty());
    assert_eq!(*room.stored_data()["quiet"], json!(1));
}

#[test]
fn subscribers_are_told_even_when_the_value_is_unchanged() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let (_, name, game) = first_player(&data);
    let mut room = room_for(data, RoomOptions::default());
    let writer = join(&mut room, 1, &name, &game, 0b001);
    let watcher = join(&mut room, 2, &name, &game, 0b001);

    room.handle(
        watcher,
        ClientPacket::SetNotify(cmd::SetNotify {
            keys: Arg::Ok(vec![json!("shared")]),
        }),
        &mut Recorder::default(),
    );

    let mut sink = Recorder::default();
    room.handle(
        writer,
        set("shared", &[("replace", json!(7))], false),
        &mut sink,
    );
    assert_eq!(
        echoes(&sink, watcher, &room).len(),
        1,
        "watcher should be notified"
    );

    // Setting it to the same value still notifies (`MultiServer.py:2195`).
    let mut sink = Recorder::default();
    room.handle(
        writer,
        set("shared", &[("replace", json!(7))], false),
        &mut sink,
    );
    assert_eq!(
        echoes(&sink, watcher, &room).len(),
        1,
        "unchanged writes still notify"
    );
}

#[test]
fn a_failing_operation_drops_the_connection_and_stores_nothing() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, conn) = setup().unwrap();
    let mut sink = Recorder::default();

    // Modulo by zero raises in Python, which drops the socket.
    room.handle(conn, set("bad", &[("mod", json!(0))], true), &mut sink);

    let closed = sink
        .events
        .iter()
        .filter(|e| matches!(e, pahoa_room::Event::Close { .. }))
        .count();
    assert_eq!(closed, 1, "should have closed the connection");
    assert!(
        !room.stored_data().contains_key("bad"),
        "nothing should be stored"
    );
}

#[test]
fn read_only_keys_cannot_be_written() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, conn) = setup().unwrap();
    let mut sink = Recorder::default();

    room.handle(
        conn,
        set("_read_race_mode", &[("replace", json!(1))], true),
        &mut sink,
    );

    let invalid = sink
        .packets_for(conn, &room)
        .into_iter()
        .filter(|p| matches!(p, ServerPacket::InvalidPacket(_)))
        .count();
    assert_eq!(invalid, 1);
}

#[test]
fn read_only_keys_expose_room_state() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let (slot, name, game) = first_player(&data);
    let race_mode = data.race_mode;
    let mut room = room_for(data, RoomOptions::default());
    let conn = join(&mut room, 1, &name, &game, 0b001);

    let mut sink = Recorder::default();
    let status_key = format!("_read_client_status_0_{slot}");
    let slot_data_key = format!("_read_slot_data_{slot}");
    room.handle(
        conn,
        get(&["_read_race_mode", &status_key, &slot_data_key]),
        &mut sink,
    );

    let replies = echoes(&sink, conn, &room);
    let keys = &replies[0]["keys"];
    assert_eq!(keys["_read_race_mode"], json!(u8::from(race_mode)));
    // Connected, since the client just joined.
    assert_eq!(keys[&status_key], json!(5));
    assert!(
        keys.get(&slot_data_key).is_some(),
        "slot_data key should resolve"
    );
}

/// A read key naming a team or slot that does not exist is **not a read key**.
///
/// The reference never parses these: it registers one closure per real
/// `(0, slot)` at load (`MultiServer.py:530-533`), so `hints_9_999` falls
/// through to ordinary datastorage and answers null. Parsing the numbers
/// without checking them answered a plausible empty hint list instead, which is
/// a different value for a key upstream says nothing about.
#[test]
fn a_read_key_for_a_team_or_slot_that_does_not_exist_is_not_special() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let (slot, name, game) = first_player(&data);
    let mut room = room_for(data, RoomOptions::default());
    let conn = join(&mut room, 1, &name, &game, 0b001);

    let real = format!("_read_hints_0_{slot}");
    let other_team = format!("_read_hints_1_{slot}");
    let no_slot = "_read_hints_0_9999".to_string();
    let other_team_status = format!("_read_client_status_1_{slot}");

    let mut sink = Recorder::default();
    room.handle(
        conn,
        get(&[&real, &other_team, &no_slot, &other_team_status]),
        &mut sink,
    );

    let replies = echoes(&sink, conn, &room);
    let keys = &replies[0]["keys"];
    // The control: the key that does exist resolves, so a reply where
    // everything is null cannot pass this test.
    assert_eq!(keys[&real], json!([]), "the real key should resolve");
    for absent in [&other_team, &no_slot, &other_team_status] {
        assert_eq!(
            keys[absent],
            json!(null),
            "{absent} should be an ordinary unset key"
        );
    }
}

#[test]
fn a_bounce_reaches_everyone_carrying_the_tag_including_the_sender() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let players: Vec<(u32, String, String)> = data
        .player_slots()
        .map(|(s, i)| (*s, i.name.clone(), i.game.clone()))
        .take(3)
        .collect();
    let mut room = room_for(data, RoomOptions::default());

    // Two DeathLink clients and one without the tag.
    let a = join(&mut room, 1, &players[0].1, &players[0].2, 0b001);
    let b = join(&mut room, 2, &players[1].1, &players[1].2, 0b001);
    let c = join(&mut room, 3, &players[2].1, &players[2].2, 0b001);
    for conn in [a, b] {
        room.handle(
            conn,
            ClientPacket::ConnectUpdate(cmd::ConnectUpdate {
                items_handling: Arg::Missing,
                tags: Some(vec!["AP".into(), "DeathLink".into()]),
            }),
            &mut Recorder::default(),
        );
    }

    let mut sink = Recorder::default();
    let data_payload = json!({"time": 1.0, "cause": "fell", "source": "someone"});
    room.handle(
        a,
        ClientPacket::Bounce(
            cmd::Bounce {
                teams: Arg::Missing,
                operator: Arg::Missing,
                games: Arg::Missing,
                slots: Arg::Missing,
                tags: Arg::Ok(vec!["DeathLink".into()]),
                data: data_payload.clone(),
            },
            raw(
                "Bounce",
                &[("tags", json!(["DeathLink"])), ("data", data_payload)],
            ),
        ),
        &mut sink,
    );

    // Python forwards to anyone matching, sender included.
    assert_eq!(
        echoes(&sink, a, &room).len(),
        1,
        "sender receives its own bounce"
    );
    assert_eq!(
        echoes(&sink, b, &room).len(),
        1,
        "other DeathLink client receives it"
    );
    assert_eq!(echoes(&sink, c, &room).len(), 0, "untagged client does not");

    let bounced = echoes(&sink, b, &room)[0];
    assert_eq!(bounced["cmd"], json!("Bounced"));
    assert_eq!(bounced["data"]["cause"], json!("fell"));
}

#[test]
fn a_bounce_with_no_filters_reaches_nobody() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, conn) = setup().unwrap();
    let mut sink = Recorder::default();

    room.handle(
        conn,
        ClientPacket::Bounce(
            cmd::Bounce {
                teams: Arg::Missing,
                operator: Arg::Missing,
                games: Arg::Missing,
                slots: Arg::Missing,
                tags: Arg::Missing,
                data: json!({}),
            },
            raw("Bounce", &[("data", json!({}))]),
        ),
        &mut sink,
    );

    // Matching is `any()` over the filters, so no filters matches nothing.
    assert!(echoes(&sink, conn, &room).is_empty());
}

// --- 0.6.8's `operator` and `teams` ---------------------------------------

/// Three clients, the first two tagged `DeathLink`, returned with their slots.
///
/// The shape every operator test wants: a tag that separates the room, so
/// "which clients matched" is a question with three different right answers
/// depending on how the conditions are chained.
fn three_clients(room: &mut Room, data: &pahoa_multidata::MultiData) -> Vec<(ConnId, u32)> {
    let players: Vec<(u32, String, String)> = data
        .player_slots()
        .map(|(s, i)| (*s, i.name.clone(), i.game.clone()))
        .take(3)
        .collect();
    let mut out = Vec::new();
    for (index, (slot, name, game)) in players.iter().enumerate() {
        let conn = join(room, index as u64 + 1, name, game, 0b001);
        if index < 2 {
            room.handle(
                conn,
                ClientPacket::ConnectUpdate(cmd::ConnectUpdate {
                    items_handling: Arg::Missing,
                    tags: Some(vec!["AP".into(), "DeathLink".into()]),
                }),
                &mut Recorder::default(),
            );
        }
        out.push((conn, *slot));
    }
    out
}

fn bounce(room: &mut Room, from: ConnId, fields: &[(&str, Value)]) -> Recorder {
    let mut args = cmd::Bounce {
        teams: Arg::Missing,
        operator: Arg::Missing,
        games: Arg::Missing,
        slots: Arg::Missing,
        tags: Arg::Missing,
        data: json!({}),
    };
    for (name, value) in fields {
        match *name {
            "teams" => args.teams = Arg::Ok(serde_json::from_value(value.clone()).unwrap()),
            "slots" => args.slots = Arg::Ok(serde_json::from_value(value.clone()).unwrap()),
            "tags" => args.tags = Arg::Ok(serde_json::from_value(value.clone()).unwrap()),
            "games" => args.games = Arg::Ok(serde_json::from_value(value.clone()).unwrap()),
            "operator" => args.operator = Arg::Ok(value.as_str().unwrap().to_string()),
            other => panic!("unknown field {other}"),
        }
    }
    let mut sink = Recorder::default();
    room.handle(
        from,
        ClientPacket::Bounce(args, raw("Bounce", fields)),
        &mut sink,
    );
    sink
}

/// **`or` chains `teams` in with the rest, and `teams` defaults to your own.**
///
/// So an `or` that names one narrow condition still reaches the whole team,
/// which reads like a bug and is what `MultiServer.py:2271-2275` does: the
/// teams condition is in the list, and `any()` is satisfied by it alone.
#[test]
fn an_or_bounce_reaches_the_senders_whole_team() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let mut room = room_for(data.clone(), RoomOptions::default());
    let clients = three_clients(&mut room, &data);

    let sink = bounce(
        &mut room,
        clients[0].0,
        &[("operator", json!("or")), ("tags", json!(["DeathLink"]))],
    );

    for (conn, slot) in &clients {
        assert_eq!(
            echoes(&sink, *conn, &room).len(),
            1,
            "slot {slot} is on the sender's team, so `or` reaches it"
        );
    }
}

/// `and` requires every condition the client *named*, and an absent key names
/// none: `all()` over an empty list is true, which is how the teams default
/// alone addresses a whole team.
#[test]
fn an_and_bounce_requires_every_named_condition() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let mut room = room_for(data.clone(), RoomOptions::default());
    let clients = three_clients(&mut room, &data);
    let (first, _) = clients[0];
    let (second, second_slot) = clients[1];
    let (third, _) = clients[2];

    // Tagged *and* that slot: only the second client is both.
    let sink = bounce(
        &mut room,
        first,
        &[
            ("operator", json!("and")),
            ("tags", json!(["DeathLink"])),
            ("slots", json!([second_slot])),
        ],
    );
    assert_eq!(echoes(&sink, second, &room).len(), 1, "tagged and named");
    assert!(
        echoes(&sink, first, &room).is_empty(),
        "tagged, but not the named slot"
    );
    assert!(
        echoes(&sink, third, &room).is_empty(),
        "the named slot would have matched, but the tag does not"
    );

    // No conditions but the defaulted team: `all([])` is true.
    let sink = bounce(&mut room, first, &[("operator", json!("and"))]);
    for (conn, _) in &clients {
        assert_eq!(
            echoes(&sink, *conn, &room).len(),
            1,
            "an `and` naming nothing is the whole team"
        );
    }
}

/// **The distinction `and` exists to expose**: a key that is absent is not a
/// condition, while a key that is present and empty is one nothing satisfies.
/// Under `legacy` the two are indistinguishable, which is why this is new.
#[test]
fn an_empty_list_is_not_the_same_as_an_absent_one() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let mut room = room_for(data.clone(), RoomOptions::default());
    let clients = three_clients(&mut room, &data);
    let first = clients[0].0;

    let sink = bounce(
        &mut room,
        first,
        &[("operator", json!("and")), ("tags", json!([]))],
    );
    for (conn, _) in &clients {
        assert!(
            echoes(&sink, *conn, &room).is_empty(),
            "an empty tag list matches nobody"
        );
    }

    // And an empty `teams` refuses everyone even though it is the condition
    // that otherwise defaults to the sender's own.
    let sink = bounce(
        &mut room,
        first,
        &[("teams", json!([])), ("tags", json!(["DeathLink"]))],
    );
    for (conn, _) in &clients {
        assert!(
            echoes(&sink, *conn, &room).is_empty(),
            "an empty team list matches nobody"
        );
    }
}

/// `isinstance(entry, int)` takes a boolean, because `bool` subclasses `int`
/// in Python. `[true]` is therefore a request for slot 1, not a malformed
/// list, and refusing it would be the strictness that keeps costing clients
/// their connection.
#[test]
fn a_boolean_slot_id_is_slot_one() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let mut room = room_for(data.clone(), RoomOptions::default());
    let clients = three_clients(&mut room, &data);
    let slot_one = clients
        .iter()
        .find(|(_, slot)| *slot == 1)
        .expect("the fixture's first player is slot 1");

    let sink = bounce(&mut room, clients[0].0, &[("slots", json!([true]))]);
    assert_eq!(
        echoes(&sink, slot_one.0, &room).len(),
        1,
        "`true` is 1, so slot 1 is the target"
    );
}

#[test]
fn subscriptions_are_dropped_when_a_connection_goes() {
    if skip_without(FIXTURE) {
        return;
    }
    let data = load(FIXTURE).unwrap();
    let (_, name, game) = first_player(&data);
    let mut room = room_for(data, RoomOptions::default());
    let writer = join(&mut room, 1, &name, &game, 0b001);
    let watcher = join(&mut room, 2, &name, &game, 0b001);

    room.handle(
        watcher,
        ClientPacket::SetNotify(cmd::SetNotify {
            keys: Arg::Ok(vec![json!("k")]),
        }),
        &mut Recorder::default(),
    );
    room.on_disconnect(watcher, "peer closed", &mut Recorder::default());

    let mut sink = Recorder::default();
    room.handle(writer, set("k", &[("replace", json!(1))], false), &mut sink);
    assert!(
        echoes(&sink, watcher, &room).is_empty(),
        "a departed subscriber must not be addressed"
    );
}

// --- integers wider than 64 bits -----------------------------------------
//
// Python's ints are unbounded, and a world packing its location checks into one
// number is not a thought experiment: a 71-bit bitfield reached a live room and
// came back mangled. Two separate failures, and the quieter one was worse: the
// value was *stored* as `2.3611832414348226e+21` with no error raised anywhere,
// so the client's own state was corrupted by reading it back.
//
// These drive whole frames through `decode`, because the digits were being lost
// in the JSON parser: before the room, before the data store, before anything
// that could have complained.

/// The 71-bit value from the report: `1 << 71` plus a low bit set.
const WIDE: &str = "2361183241434822606849";

/// Feed a raw frame to the room and hand back what it emitted.
fn feed(room: &mut Room, conn: ConnId, frame: &str) -> Recorder {
    let mut sink = Recorder::default();
    for packet in pahoa_proto::decode(frame).expect("frame is well-formed") {
        room.handle(conn, packet, &mut sink);
    }
    sink
}

#[test]
fn a_bitfield_wider_than_64_bits_survives_being_stored() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, conn) = setup().unwrap();

    let sink = feed(
        &mut room,
        conn,
        &format!(
            r#"[{{"cmd":"Set","key":"bits","want_reply":true,
                 "operations":[{{"operation":"replace","value":{WIDE}}}]}}]"#
        ),
    );

    let reply = echoes(&sink, conn, &room);
    assert_eq!(reply.len(), 1, "want a SetReply");
    assert_eq!(
        reply[0]["value"].to_string(),
        WIDE,
        "the digits must survive exactly, not to the nearest double"
    );
}

#[test]
fn a_wide_value_reads_back_through_get_unchanged() {
    if skip_without(FIXTURE) {
        return;
    }
    // The half that matters to the client: whatever it wrote is what it gets.
    let (mut room, conn) = setup().unwrap();
    feed(
        &mut room,
        conn,
        &format!(
            r#"[{{"cmd":"Set","key":"bits",
                 "operations":[{{"operation":"replace","value":{WIDE}}}]}}]"#
        ),
    );

    let sink = feed(&mut room, conn, r#"[{"cmd":"Get","keys":["bits"]}]"#);
    let retrieved = echoes(&sink, conn, &room);
    assert_eq!(retrieved.len(), 1);
    assert_eq!(retrieved[0]["keys"]["bits"].to_string(), WIDE);
}

#[test]
fn a_wide_value_survives_a_save_and_restore() {
    if skip_without(FIXTURE) {
        return;
    }
    // The save encoder is a separate path from the wire, and a room that
    // restored a rounded bitfield would corrupt the client's state on the next
    // restart rather than in the reply it could have noticed.
    let data = load(FIXTURE).unwrap();
    let (_, name, game) = first_player(&data);
    let mut room = room_for(data.clone(), RoomOptions::default());
    let conn = join(&mut room, 1, &name, &game, 0b001);
    feed(
        &mut room,
        conn,
        &format!(
            r#"[{{"cmd":"Set","key":"bits",
                 "operations":[{{"operation":"replace","value":{WIDE}}}]}}]"#
        ),
    );

    let encoded = room.snapshot().encode(false);
    let mut restored = room_for(data, RoomOptions::default());
    restored
        .restore(pahoa_room::Snapshot::decode(&encoded).expect("snapshot decodes"))
        .expect("snapshot restores");

    let conn = join(&mut restored, 1, &name, &game, 0b001);
    let sink = feed(&mut restored, conn, r#"[{"cmd":"Get","keys":["bits"]}]"#);
    let retrieved = echoes(&sink, conn, &restored);
    assert_eq!(retrieved.len(), 1);
    assert_eq!(retrieved[0]["keys"]["bits"].to_string(), WIDE);
}

#[test]
fn setting_a_bit_in_a_wide_bitfield_no_longer_drops_the_socket() {
    if skip_without(FIXTURE) {
        return;
    }
    // The reported symptom, end to end. `or` on a value this wide used to reach
    // `bitwise` with a float on both sides (the digits having been lost in the
    // JSON parser) which is a Python `TypeError`, which closes the connection.
    // A client was disconnected for setting a bit in its own bitfield.
    let (mut room, conn) = setup().unwrap();

    let sink = feed(
        &mut room,
        conn,
        &format!(
            r#"[{{"cmd":"Set","key":"bits","want_reply":true,"default":0,
                 "operations":[{{"operation":"or","value":{WIDE}}}]}}]"#
        ),
    );

    assert!(
        !sink
            .events
            .iter()
            .any(|e| matches!(e, pahoa_room::Event::Close { .. })),
        "the connection should survive: {:?}",
        sink.events
    );
    let reply = echoes(&sink, conn, &room);
    assert_eq!(reply.len(), 1, "want a SetReply");
    assert_eq!(reply[0]["value"].to_string(), WIDE);
}

#[test]
fn a_bitfield_can_be_built_and_read_one_bit_at_a_time() {
    if skip_without(FIXTURE) {
        return;
    }
    // What a world actually does across a session: shift a mask up to the bit
    // it wants, or it in, and later test it back out. Every step of this was
    // either a dropped connection or a rounded value.
    let (mut room, conn) = setup().unwrap();

    let sink = feed(
        &mut room,
        conn,
        r#"[{"cmd":"Set","key":"f","default":0,"want_reply":true,
             "operations":[{"operation":"or","value":1}]},
            {"cmd":"Set","key":"mask","default":1,"want_reply":true,
             "operations":[{"operation":"left_shift","value":70}]}]"#,
    );
    let replies = echoes(&sink, conn, &room);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[1]["value"].to_string(), "1180591620717411303424");

    // Set bit 70 on the field, then confirm it reads back.
    let sink = feed(
        &mut room,
        conn,
        r#"[{"cmd":"Set","key":"f","want_reply":true,
             "operations":[{"operation":"or","value":1180591620717411303424}]}]"#,
    );
    assert_eq!(
        echoes(&sink, conn, &room)[0]["value"].to_string(),
        "1180591620717411303425"
    );

    let sink = feed(
        &mut room,
        conn,
        r#"[{"cmd":"Set","key":"probe","default":1180591620717411303425,"want_reply":true,
             "operations":[{"operation":"and","value":1180591620717411303424},
                           {"operation":"right_shift","value":70}]}]"#,
    );
    assert_eq!(echoes(&sink, conn, &room)[0]["value"], json!(1));
}

// --- what the store costs -------------------------------------------------
//
// Data storage is the one part of a room's state clients grow directly:
// arbitrary keys, values up to `MAX_RESULT_LEN`, nothing ever deleted, and all
// of it written into every save. None of that was observable from outside, so a
// room accumulating a gigabyte of tracker state announced itself only by its
// saves getting slow.

#[test]
fn the_store_reports_what_it_would_cost_to_write_out() {
    if skip_without(FIXTURE) {
        return;
    }
    let (mut room, conn) = setup().unwrap();
    assert_eq!(
        room.stored_data_bytes(),
        0,
        "an untouched room holds nothing"
    );

    feed(
        &mut room,
        conn,
        r#"[{"cmd":"Set","key":"k","operations":[{"operation":"replace","value":[1,2,3]}]}]"#,
    );
    // `k` plus `[1,2,3]`.
    assert_eq!(room.stored_data_bytes(), 1 + 7);

    // Replacing a value adjusts rather than accumulates: the failure mode of
    // a running total is that it only ever goes up.
    feed(
        &mut room,
        conn,
        r#"[{"cmd":"Set","key":"k","operations":[{"operation":"replace","value":1}]}]"#,
    );
    assert_eq!(room.stored_data_bytes(), 1 + 1);

    feed(
        &mut room,
        conn,
        r#"[{"cmd":"Set","key":"second","operations":[{"operation":"replace","value":"ab"}]}]"#,
    );
    assert_eq!(room.stored_data_bytes(), 1 + 1 + 6 + 4);
    assert_eq!(room.stored_data().len(), 2);
}

#[test]
fn the_running_total_agrees_with_measuring_the_whole_store() {
    if skip_without(FIXTURE) {
        return;
    }
    // The property the incremental bookkeeping has to hold, checked against the
    // thing it exists to avoid doing: a full walk. Drift here is silent, and it
    // compounds: every subsequent write is relative to a wrong number.
    let (mut room, conn) = setup().unwrap();
    for (key, value) in [
        ("a", r#"{"nested":{"deep":[1,2,3]}}"#),
        ("b", r#""héllo ☃""#),
        ("a", "null"),
        ("c", "2361183241434822606849"),
        ("b", "[]"),
        ("a", r#"[1,"two",{"three":3}]"#),
    ] {
        feed(
            &mut room,
            conn,
            &format!(
                r#"[{{"cmd":"Set","key":"{key}",
                     "operations":[{{"operation":"replace","value":{value}}}]}}]"#
            ),
        );
    }

    let measured: u64 = room
        .stored_data()
        .iter()
        .map(|(k, v)| (k.len() + serde_json::to_string(&**v).unwrap().len()) as u64)
        .sum();
    assert_eq!(room.stored_data_bytes(), measured);
}

#[test]
fn a_restored_room_reports_the_size_it_restored() {
    if skip_without(FIXTURE) {
        return;
    }
    // Restore replaces the map wholesale, so it is the one path that has to
    // measure rather than adjust. A room that came back reporting zero would
    // look like a room that had lost its data store.
    let data = load(FIXTURE).unwrap();
    let (_, name, game) = first_player(&data);
    let mut room = room_for(data.clone(), RoomOptions::default());
    let conn = join(&mut room, 1, &name, &game, 0b001);
    feed(
        &mut room,
        conn,
        r#"[{"cmd":"Set","key":"k","operations":[{"operation":"replace","value":[1,2,3]}]}]"#,
    );
    let before = room.stored_data_bytes();
    assert!(before > 0);

    let encoded = room.snapshot().encode(false);
    let mut restored = room_for(data, RoomOptions::default());
    restored
        .restore(pahoa_room::Snapshot::decode(&encoded).expect("snapshot decodes"))
        .expect("snapshot restores");
    assert_eq!(restored.stored_data_bytes(), before);
}

#[test]
fn subscriptions_are_counted_apart_from_the_keys_they_watch() {
    if skip_without(FIXTURE) {
        return;
    }
    // The two differ by fan-out, and fan-out is the whole point: one key watched
    // by many clients turns each `Set` on it into that many deliveries, which
    // otherwise appears in the outbound byte counters with nothing to explain
    // it.
    let data = load(FIXTURE).unwrap();
    let (_, name, game) = first_player(&data);
    let mut room = room_for(data, RoomOptions::default());
    let a = join(&mut room, 1, &name, &game, 0b001);
    let b = join(&mut room, 2, &name, &game, 0b001);
    assert_eq!(room.stored_data_subscriptions(), (0, 0));

    feed(
        &mut room,
        a,
        r#"[{"cmd":"SetNotify","keys":["shared","mine"]}]"#,
    );
    feed(&mut room, b, r#"[{"cmd":"SetNotify","keys":["shared"]}]"#);
    assert_eq!(
        room.stored_data_subscriptions(),
        (2, 3),
        "two keys, three subscriptions"
    );

    // A departing client takes its subscriptions with it.
    room.on_disconnect(b, "peer closed", &mut Recorder::default());
    assert_eq!(room.stored_data_subscriptions().1, 2);
}
