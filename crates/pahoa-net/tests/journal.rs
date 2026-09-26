//! The journal writer: what reaches the file, and what happens when it cannot.

use pahoa_multidata::MultiData;
use pahoa_net::journal::{FILE_NAME, Journal};
use pahoa_room::CheckRecord;
use std::path::PathBuf;
use std::sync::Arc;

const FIXTURE: &str = "AP_14318265276849580066.archipelago";

fn seed() -> Option<(Arc<MultiData>, Arc<pahoa_multidata::DataPackage>)> {
    let dir = std::env::var_os("PAHOA_FIXTURE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(|p| p.parent())
                .expect("crate is two levels below the workspace root")
                .join("crates/pahoa-pickle/tests/fixtures")
        });
    let raw = std::fs::read(dir.join(FIXTURE)).ok()?;
    let data = Arc::new(MultiData::parse(&raw).expect("fixture parses"));
    let (names, _) = data.resolve_datapackage();
    Some((data, Arc::new(names)))
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pahoa-journal-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn record(location: i64, finder: u32, receiver: u32) -> CheckRecord {
    CheckRecord {
        at: 1_787_000_000.5,
        finder,
        receiver,
        item: 5_606_235,
        location,
        flags: 1,
    }
}

/// The property the journal exists for: one file, continuing across restarts.
#[test]
fn a_second_run_appends_to_the_first_rather_than_replacing_it() {
    let Some((data, names)) = seed() else {
        eprintln!("SKIP: fixture {FIXTURE} not present");
        return;
    };
    let dir = temp_dir("append");

    for run in 0..2 {
        let (journal, writer) =
            Journal::open(&dir, Arc::clone(&data), Arc::clone(&names)).expect("opens");
        for i in 0..3 {
            journal.record(record(5_606_192 + run * 100 + i, 1, 1));
        }
        // Dropping every handle is what closes the channel and stops the
        // writer; joining before that would hang.
        drop(journal);
        writer.finish();
    }

    let body = std::fs::read_to_string(dir.join(FILE_NAME)).expect("journal exists");
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 6, "a restart truncated the history: {body}");
    for line in &lines {
        serde_json::from_str::<serde_json::Value>(line).expect("each line is JSON");
    }
}

/// **A quiet room's tail reaches the disk on its own.**
///
/// The count trigger scales the wrong way for anything reading this file. A
/// busy room passes `FLUSH_EVERY` constantly and is always fresh; a quiet room
/// used to reach the disk only when the actor called `flush()` on the save
/// tick, which puna deploys at 30 seconds. So a room with somebody watching the
/// feed (one check every few seconds, nowhere near a thousand) was the room
/// whose file was worst: half a minute of nothing, then a burst.
///
/// Deliberately no `journal.flush()` and no `writer.finish()` before the read.
/// Both would flush, and either would make this pass with the timer removed.
#[test]
fn a_tail_below_the_batch_size_is_flushed_without_anybody_asking() {
    let Some((data, names)) = seed() else {
        eprintln!("SKIP: fixture {FIXTURE} not present");
        return;
    };
    let dir = temp_dir("idle-flush");

    let (journal, writer) = Journal::open(&dir, data, names).expect("opens");
    // Three records: a real room's cadence, and three orders of magnitude
    // under the batch that would flush them.
    for i in 0..3 {
        journal.record(record(5_606_192 + i, 1, 1));
    }

    // Long enough for the idle tick to fire, and short enough to be nothing
    // like the save interval this is replacing as the effective cadence.
    std::thread::sleep(std::time::Duration::from_millis(2500));

    let body = std::fs::read_to_string(dir.join(FILE_NAME)).expect("journal exists");
    let lines = body.lines().count();
    assert_eq!(
        lines, 3,
        "a quiet room's records were still sitting in the writer's buffer, so \
         anything reading this file is as stale as the save interval: {body}"
    );

    // The handles are still live, which is the whole point: this is a running
    // room, not a shutdown.
    drop(journal);
    writer.finish();
}

/// **The gap the idle tick leaves: a room that never goes idle.**
///
/// The test above proves a *quiet* room's tail reaches the disk. The case that
/// does not is the one in between, and it is the one somebody is actually
/// watching: records arriving steadily, faster than the idle window but far
/// slower than the batch. A sync is exactly that shape.
///
/// Reported from a web tail sitting minutes behind a busy room, which is what
/// the arithmetic predicts: at this cadence the batch is twenty minutes away
/// and the save tick is the only other thing that flushes.
#[test]
fn a_busy_room_does_not_hold_its_tail_until_the_batch_fills() {
    let Some((data, names)) = seed() else {
        eprintln!("SKIP: fixture {FIXTURE} not present");
        return;
    };
    let dir = temp_dir("busy-flush");

    let (journal, writer) = Journal::open(&dir, data, names).expect("opens");

    // Eight records at 250 ms: every gap is under the idle window, so a timer
    // restarted per record never fires, and eight is three orders of magnitude
    // below the batch. Two seconds of a busy room.
    for i in 0..8 {
        journal.record(record(5_606_192 + i, 1, 1));
        std::thread::sleep(std::time::Duration::from_millis(250));
    }

    let body = std::fs::read_to_string(dir.join(FILE_NAME)).expect("journal exists");
    let lines = body.lines().count();
    assert!(
        lines >= 4,
        "after two seconds of steady checks the file holds {lines} of 8: the \
         flush window is being restarted by each arrival instead of running \
         from the last flush, so a room that never falls quiet reaches the \
         disk only on the save tick"
    );

    drop(journal);
    writer.finish();
}

#[test]
fn a_record_carries_resolved_names_for_both_sides() {
    let Some((data, names)) = seed() else {
        eprintln!("SKIP: fixture {FIXTURE} not present");
        return;
    };
    let dir = temp_dir("names");

    let (journal, writer) = Journal::open(&dir, Arc::clone(&data), names).expect("opens");
    // A real location from slot 1, so the names resolve rather than falling
    // back to "Unknown".
    journal.record(record(5_606_192, 1, 1));
    drop(journal);
    writer.finish();

    let body = std::fs::read_to_string(dir.join(FILE_NAME)).unwrap();
    let row: serde_json::Value = serde_json::from_str(body.lines().next().unwrap()).unwrap();

    assert_eq!(row["type"], "check");
    assert_eq!(row["finder"], 1);
    assert_eq!(row["location"], 5_606_192);
    let expected = &data.slot_info[&1].name;
    assert_eq!(row["finder_name"], expected.as_str());
    // Resolved, not a fallback: the point of doing this in the writer rather
    // than storing the string per record.
    let location_name = row["location_name"].as_str().unwrap();
    assert!(
        !location_name.starts_with("Unknown location"),
        "names did not resolve: {location_name}"
    );
}

/// A player name containing a quote must not make the file unparseable: the
/// worst place to discover an escaping bug is a history nobody reads until
/// months later.
#[test]
fn a_name_needing_escapes_still_produces_valid_json() {
    let Some((data, names)) = seed() else {
        eprintln!("SKIP: fixture {FIXTURE} not present");
        return;
    };
    let dir = temp_dir("escape");

    let (journal, writer) = Journal::open(&dir, data, names).expect("opens");
    // An unknown receiver takes the fallback path, which builds its name from
    // the id, and the escaping still has to hold for every field.
    journal.record(record(5_606_192, 1, u32::MAX));
    drop(journal);
    writer.finish();

    let body = std::fs::read_to_string(dir.join(FILE_NAME)).unwrap();
    for line in body.lines() {
        serde_json::from_str::<serde_json::Value>(line)
            .unwrap_or_else(|e| panic!("unparseable line ({e}): {line}"));
    }
}

/// Nothing recorded still leaves a well-formed, empty file rather than no
/// file: an organizer asking for a quiet room's history should get an empty answer,
/// not a missing one.
#[test]
fn a_room_with_no_checks_still_has_a_journal() {
    let Some((data, names)) = seed() else {
        eprintln!("SKIP: fixture {FIXTURE} not present");
        return;
    };
    let dir = temp_dir("empty");

    let (journal, writer) = Journal::open(&dir, data, names).expect("opens");
    drop(journal);
    writer.finish();

    let body = std::fs::read_to_string(dir.join(FILE_NAME)).expect("journal exists");
    assert!(body.is_empty(), "{body}");
}

/// **The buffer must still swallow the worst burst the seed can express.**
///
/// This is the guarantee the old `1 << 19` constant bought, and the reason it
/// mattered: `release_player` feeds every location a slot owns through the
/// check path in one call, so a channel smaller than that would put the drop
/// path (documented as reserved for a disk that has genuinely stopped) on the
/// ordinary release of a large room, silently losing history.
///
/// Sizing from the seed keeps it exactly, because a location can only ever
/// produce one `check`: `register_location_checks` filters the ones already
/// checked, so a whole-room release is the worst case that exists.
#[test]
fn the_buffer_always_covers_a_whole_room_release() {
    for locations in [0usize, 97, 23_404, 120_027, 341_851] {
        assert!(
            pahoa_net::journal::capacity_for(locations) > locations,
            "a seed with {locations} locations could lose records to a release \
             it can produce itself"
        );
    }

    // And the real fixture, since that is what the tests above drive.
    if let Some((data, _)) = seed() {
        let locations = data.locations.len();
        assert!(
            pahoa_net::journal::capacity_for(locations) > locations,
            "{locations}"
        );
    }
}

/// **A small room must not reserve a large room's buffer.**
///
/// `sync_channel` allocates its whole ring up front and stamps every slot, so
/// this is resident from startup whether or not anything is ever queued. At the
/// old flat constant a 1-slot, 97-location room held 524,288 slots of 56
/// bytes: 28 MiB, about half the process's RSS, for a seed whose every location
/// together is 97 records.
#[test]
fn a_tiny_seed_does_not_reserve_a_huge_seeds_buffer() {
    let tiny = pahoa_net::journal::capacity_for(97);
    let huge = pahoa_net::journal::capacity_for(341_851);
    assert!(
        tiny * 8 < huge,
        "a 97-location seed reserved {tiny} slots against a 341,851-location \
         seed's {huge}; the buffer is not following the room"
    );

    // The ceiling still binds, so no seed can ask for an unbounded ring.
    assert_eq!(
        pahoa_net::journal::capacity_for(usize::MAX),
        pahoa_net::journal::capacity_for(1 << 19),
    );
}
