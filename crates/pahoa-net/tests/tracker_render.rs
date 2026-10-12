//! That a cold tracker cache is rendered once however many requests want it.
//!
//! **Its own test binary on purpose.** `pahoa_tracker_renders_total` is
//! process-global, as every metric here is, and the claim is an exact count:
//! run alongside the other tracker tests in `http.rs` the delta picks up their
//! renders too, and the assertion becomes either wrong or so loose it proves
//! nothing. A separate integration test file is a separate process, which
//! makes the counter this file's alone.
//!
//! The failure this guards against was reported from int-k8s: a 204-slot room
//! OOM-killed five times in two days on a 441.6 MiB limit. A render holds the
//! whole document, and before the gate they stacked, measured at 409 MiB for
//! four concurrent renders against ~117 MiB for one.

use pahoa_multidata::{LocationStore, MultiData, NetworkSlot, SlotType, Version};
use pahoa_net::{NetConfig, Server};
use pahoa_room::{Room, RoomOptions};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TOKEN: &str = "test-token-of-at-least-thirty-two-bytes";

fn room() -> Room {
    let mut slot_info = BTreeMap::new();
    let mut connect_names = HashMap::new();
    for i in 1..=4u32 {
        slot_info.insert(
            i,
            NetworkSlot {
                name: format!("P{i}"),
                game: "Archipelago".to_string(),
                slot_type: SlotType::Player,
                group_members: Vec::new(),
            },
        );
        connect_names.insert(format!("P{i}"), (0, i));
    }

    let data = Arc::new(MultiData {
        seed_name: "56807069331869547085".to_string(),
        generator_version: Version::new(0, 6, 8),
        minimum_server_version: Version::new(0, 1, 6),
        minimum_client_versions: HashMap::new(),
        slot_info,
        connect_names,
        locations: LocationStore::default(),
        precollected_items: HashMap::new(),
        precollected_hints: HashMap::new(),
        er_hint_data: HashMap::new(),
        spheres: Vec::new(),
        race_mode: false,
        slot_data: HashMap::new(),
        server_options: None,
        embedded_datapackage: BTreeMap::new(),
    });

    let (names, _) = data.resolve_datapackage();
    Room::new(
        data,
        Arc::new(names),
        RoomOptions::default(),
        1_700_000_000.0,
    )
}

async fn authed(addr: SocketAddr, path: &str) -> String {
    let raw = format!(
        "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Length: 0\r\n\r\n"
    );
    let mut stream = TcpStream::connect(addr).await.expect("connects");
    stream.write_all(raw.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

/// **Concurrent requests on a cold cache produce one render, not one each.**
///
/// Counted rather than timed: "they did not run together" is the claim, and a
/// timing assertion would pass on a machine that merely happened to run them
/// in sequence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cold_tracker_requests_render_once() {
    let server = Server::start(
        room(),
        NetConfig {
            port: 0,
            admin_token: Some(TOKEN.to_string()),
            ..Default::default()
        },
    )
    .await
    .expect("binds");
    let addr = server.local_addr;

    assert_eq!(
        pahoa_net::metrics::tracker_renders(),
        0,
        "this file owns the counter, so nothing should have rendered yet"
    );

    // All eight arrive before any can finish, which is the burst a room gets
    // when a tracker page is open in several tabs and the window expires.
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        tasks.spawn(async move { authed(addr, "/api/tracker").await });
    }
    let mut answered = 0;
    while let Some(response) = tasks.join_next().await {
        let response = response.expect("the request task should not panic");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("player_checks_done"), "{response}");
        answered += 1;
    }
    assert_eq!(answered, 8);

    assert_eq!(
        pahoa_net::metrics::tracker_renders(),
        1,
        "eight concurrent requests on a cold cache rendered more than once; \
         each render holds the whole document, so they stack in memory"
    );

    // The static document has its own gate and its own cache, so asking for it
    // renders exactly once more rather than being served the live one.
    let stat = authed(addr, "/api/static_tracker").await;
    assert!(stat.contains("player_locations_total"), "{stat}");
    assert_eq!(pahoa_net::metrics::tracker_renders(), 2);

    server.shutdown().await;
}
