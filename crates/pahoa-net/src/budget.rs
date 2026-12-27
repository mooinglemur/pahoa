//! The outbound memory budget.
//!
//! # Why this is not the reference's behavior, on purpose
//!
//! Python's `websockets.broadcast` is fire-and-forget: it writes into each
//! transport buffer and never awaits, so a client that stops reading causes
//! **unbounded server-side memory growth**. At 6000 connections and a mass
//! release that is a room that dies rather than a client that does.
//!
//! Blocking the actor on a full queue would be worse still: one slow client
//! would stall the whole room. So the policy is: bound the queue, and when a
//! connection cannot keep up, **drop the connection rather than the frame**.
//!
//! # Dropping frames is not an option, and that is the subtle part
//!
//! It is tempting to skip a frame for a client that is behind and carry on.
//! That is wrong here: `send_new_items` advances the slot's `send_index` as it
//! sends, so a dropped `ReceivedItems` leaves the server believing the client
//! holds items it never received, and the client cannot tell. It would silently
//! play a different game until it happened to reconnect.
//!
//! Closing is safe precisely because the protocol is resumable (`Connect`
//! resends `checked_locations` in full and replays the item queue from index
//! zero) so a lagged client reconnects into correct state. The only thing lost
//! is chat scrollback, which any disconnect already loses.
//!
//! # Bytes, not messages
//!
//! A 140-packet `PrintJSON` chunk and a `Retrieved` reply differ by orders of
//! magnitude, so a queue bounded by message count bounds nothing in particular.
//! The cap is a **global** byte budget with a small per-connection share: at
//! 6000 connections a naive 8 MiB each would be 48 GB, so the per-connection
//! number has to stay small and the global one is what actually protects the
//! process.
//!
//! The share is therefore what a connection is *guaranteed*, not a line it is
//! dropped for crossing: while the room has budget to spare it may burst past
//! it, and only when budget runs short do the connections over their share give
//! way first.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

/// Milliseconds a connection may go without a single byte reaching its socket,
/// while it is holding a backlog, before it is judged to have stopped draining.
///
/// # Why a deadline and not a depth
///
/// **Queue depth is mostly a statement about what the server just handed the
/// client, not about the client.** Answering a data-package fetch puts
/// megabytes into one connection's queue in a handful of frames; faulting it
/// for not having drained them yet blames the peer for the room's own burst,
/// and that is precisely what dropped healthy players on a live room: clients
/// closed moments after connecting, having done nothing but ask which games
/// were in it.
///
/// A client that is *draining* is keeping up however deep its queue is. A
/// client that is not draining is behind however shallow. This measures the
/// thing that distinguishes them.
///
/// Generous, because it has to exceed the time a single large frame takes to
/// reach a slow peer: progress is recorded per completed frame, so a client
/// part-way through a six-megabyte write has legitimately reported nothing yet.
/// The keepalive catches a peer that is simply gone, in a fifth of this; what
/// this catches is the rarer case of a peer that answers pings and never reads.
const STALL_DEADLINE_MS: u64 = 120_000;

/// The same deadline for a connection that is **over its share while the room
/// is crowded**: the one that has to give something up first.
///
/// Still a deadline rather than an immediate cutoff, because bytes queued a few
/// milliseconds ago say nothing about whether the client will read them. Long
/// enough for one large frame to reach an ordinary link, since progress is only
/// recorded when a frame completes.
const CROWDED_DEADLINE_MS: u64 = 10_000;

/// Monotonic milliseconds since the process started.
///
/// A plain counter rather than a timestamp so it fits an atomic and so nothing
/// here depends on the wall clock, which an operator can move.
fn now_ms() -> u64 {
    /// Offset so the counter never starts near zero.
    ///
    /// Nothing in production depends on it: stall simply cannot be detected in
    /// the first `STALL_DEADLINE_MS` of a process either way, because no
    /// connection has existed long enough to have stalled. It is here so that
    /// "this connection last moved bytes two minutes ago" is expressible at all
    /// times, including in a test whose process is a millisecond old.
    const BASE: u64 = 3_600_000;

    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    BASE + START.elapsed().as_millis() as u64
}

static QUEUED: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// Bytes currently sitting in outbound queues across every connection.
pub fn queued_bytes() -> usize {
    QUEUED.load(Ordering::Relaxed)
}

/// High-water mark, which is the number worth watching: the budget is doing its
/// job when this stays well under the limit during a mass release.
pub fn peak_bytes() -> usize {
    PEAK.load(Ordering::Relaxed)
}

/// Why a reservation was refused, so the log can say which bound bit.
///
/// **The distinction is the whole point.** Over its own share means one client
/// is accumulating and the room is fine; out of room budget means the room is
/// full and this client may be blameless. They are logged the same way today
/// and they are not the same problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// This connection is past its share of ordinary traffic **and** the room is
    /// short enough of budget for that to matter. Never the share alone.
    Share {
        counted: usize,
        size: usize,
        share: usize,
        /// What the room would have held with this frame admitted.
        room: usize,
        limit: usize,
        stalled_ms: u64,
    },
    /// The room as a whole is out of outbound budget.
    RoomBudget {
        queued: usize,
        size: usize,
        limit: usize,
    },
    /// This connection has held a backlog without draining any of it. The only
    /// one of the three that is a statement about the *client*.
    Stalled { stalled_ms: u64, deadline_ms: u64 },
}

impl Refused {
    pub fn as_text(self) -> &'static str {
        match self {
            Self::Share { .. } => "over its own share while the room is short of outbound budget",
            Self::RoomBudget { .. } => "the room is out of outbound budget",
            Self::Stalled { .. } => "it has not drained anything in two minutes",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Budget {
    limit: usize,
    per_connection: usize,
}

/// One connection's share, held by both its shard and its writer task.
#[derive(Debug)]
pub struct ConnBudget {
    queued: AtomicUsize,
    /// Bytes admitted above the per-connection share by the progress guarantee
    /// below, so they do not lock out the traffic queued behind them.
    oversize: AtomicUsize,
    /// When this connection last got bytes onto its socket, in [`now_ms`].
    ///
    /// The only evidence that separates a client which is behind from one which
    /// was simply handed a lot at once. Updated by the writer as frames
    /// complete; read here to decide whether a backlog is this client's fault.
    last_progress: AtomicU64,
}

impl Default for ConnBudget {
    /// **A new connection starts having just made progress**, which is not
    /// merely tidy. Deriving this would leave `last_progress` at zero, and the
    /// stall test reads `now - last_progress`, so on a process that had been
    /// up longer than the deadline, every connection would be born already
    /// stalled and dropped the moment anything queued for it. The failure would
    /// arrive two minutes after each restart and look exactly like the bug this
    /// whole mechanism exists to fix.
    fn default() -> Self {
        Self {
            queued: AtomicUsize::new(0),
            oversize: AtomicUsize::new(0),
            last_progress: AtomicU64::new(now_ms()),
        }
    }
}

impl ConnBudget {
    /// Record that bytes reached the socket. Called by the writer.
    pub fn made_progress(&self) {
        self.last_progress.store(now_ms(), Ordering::Relaxed);
    }

    /// Pretend the last completed write was `ms` ago.
    ///
    /// The stall deadline is minutes long and depends on a monotonic clock, so
    /// without this a test could only exercise it by waiting. Test-only, so the
    /// shipped type has no way to lie about its own progress.
    #[cfg(test)]
    fn backdate(&self, ms: u64) {
        self.last_progress
            .store(now_ms().saturating_sub(ms), Ordering::Relaxed);
    }

    /// How long this connection has held a backlog without draining any of it.
    /// `None` when it has nothing queued.
    fn stalled_for(&self) -> Option<u64> {
        if self.queued.load(Ordering::Relaxed) == 0 {
            return None;
        }
        Some(now_ms().saturating_sub(self.last_progress.load(Ordering::Relaxed)))
    }
}

impl Budget {
    pub fn new(limit: usize, per_connection: usize) -> Self {
        Self {
            limit,
            per_connection,
        }
    }

    /// Claim room for a frame, or report that this connection is too far behind.
    ///
    /// Never blocks and never waits: the caller is the shard, on the path that
    /// must not stall for any one client.
    pub fn reserve(&self, conn: &ConnBudget, size: usize) -> bool {
        self.reserve_reported(conn, size).is_ok()
    }

    /// As [`reserve`](Self::reserve), but says **why** it refused.
    ///
    /// The plain boolean cost three wrong diagnoses in a row on a live room:
    /// "cannot keep up" is logged identically whether a connection is over its
    /// own share, whether the room is out of budget, or whether its writer's
    /// queue is full, and those have completely different fixes. Reading it off
    /// a log line beats reasoning about which one it must have been.
    pub fn reserve_reported(&self, conn: &ConnBudget, size: usize) -> Result<(), Refused> {
        // The oversize allowance is what makes a large *single* message
        // deliverable at all. Without it any packet bigger than the share was
        // undeliverable by construction, and one routinely is: `GetDataPackage`
        // on a 35-game seed is 2.5 MiB against a 256 KiB share. The budget
        // exists to bound *accumulation*; capping one legitimate payload is a
        // correctness bug wearing its clothes.
        //
        // **The gate is "is this connection behind", not "is its queue empty".**
        // It was the second, and that made the allowance a race against the
        // writer rather than a rule: a client whose `RoomInfo` had not yet
        // reached the socket (two kilobytes, against a 256 KiB share) was
        // refused its data package and dropped as "too slow" while completely
        // idle. Seen on a live room as a reconnect loop, every client cycling
        // every few seconds, with room-wide queued bytes never above 3.28 MiB
        // of a 64 MiB budget. The busier the room the likelier it was, because
        // the ordinary feed keeps something in the queue.
        //
        // A connection that is genuinely behind is one at its share, which is
        // what `counted` measures. Anything below that is mid-drain and is
        // exactly who the allowance is for.
        let queued = conn.queued.load(Ordering::Relaxed);
        let counted = queued.saturating_sub(conn.oversize.load(Ordering::Relaxed));
        // **Large payloads accumulate; the global cap is what bounds them.**
        // Requiring the previous one to have drained was the obvious guard and
        // it was wrong for the traffic that actually exists: a client asks for
        // the data package once per game and pipelines the requests, so the
        // second arrives while the first is still on the wire. Measured on a
        // live 189-slot, 106-game room (1,825 `GetDataPackage` across 130
        // connections, one reply of 6.19 MB against a 256 KiB share) that rule
        // closed healthy clients in a reconnect loop.
        //
        // So anything larger than a share is not accumulation but a single
        // legitimate payload, and `counted` excludes it. The room is still
        // bounded by `limit`, the cap documented as the one that protects the
        // process.
        //
        // **The judgement about the client**, as opposed to the two limits
        // below it, which are judgements about memory. A connection draining
        // steadily is keeping up no matter how deep its queue; one that has
        // moved nothing in two minutes is not, however shallow.
        let stalled_ms = conn.stalled_for().unwrap_or(0);
        if stalled_ms > STALL_DEADLINE_MS {
            return Err(Refused::Stalled {
                stalled_ms,
                deadline_ms: STALL_DEADLINE_MS,
            });
        }
        let total = QUEUED.fetch_add(size, Ordering::Relaxed) + size;
        // **Being over the share costs nothing while the room has budget to
        // spare.** The share used to be a hard cutoff, which dropped a client
        // for the size of what the server had queued to it milliseconds
        // earlier. Refunct found that by fetching the data package twice at
        // once: some 700 KB queued against a 522 KB share, in a room with
        // 64 MiB of budget and nothing else to spend it on.
        //
        // So the share decides who gives way when budget is short:
        //
        // - past half the budget, a connection over its share has to be moving,
        //   on the shorter of the two deadlines;
        // - the last quarter is closed to a backlog over its share, so it
        //   cannot run the budget out from under everyone else.
        //
        // Checked ahead of the global limit, so the refusal is attributed to
        // the connection that is over rather than to the room.
        let oversized = size > self.per_connection && counted < self.per_connection;
        let over_share = !oversized && counted + size > self.per_connection;
        if over_share && self.must_give_way(total, stalled_ms) {
            QUEUED.fetch_sub(size, Ordering::Relaxed);
            return Err(Refused::Share {
                counted,
                size,
                share: self.per_connection,
                room: total,
                limit: self.limit,
                stalled_ms,
            });
        }
        if total > self.limit {
            QUEUED.fetch_sub(size, Ordering::Relaxed);
            return Err(Refused::RoomBudget {
                queued: total - size,
                size,
                limit: self.limit,
            });
        }
        PEAK.fetch_max(total, Ordering::Relaxed);
        // **An empty queue is proof of health, and has to count as progress.**
        //
        // Without this the clock only advances when bytes *drain*, so a client
        // in a quiet room (an async where a slot hears nothing for an hour)
        // keeps a progress timestamp from whenever it last received something.
        // The first frame after that is admitted, because an empty queue is
        // never stalled; the *second* frame of the same burst sees a non-empty
        // queue and an hour-old clock, and the client is dropped for being
        // idle. Every client in the room, on the room's first activity.
        //
        // The keepalive does not save it: pings are written straight to the
        // socket, bypassing this queue, so they never release anything.
        //
        // Refreshing here makes the deadline measure what it should (time
        // since the connection was last empty *or* draining) and cannot
        // whitewash a genuinely stuck client, whose queue never reaches zero.
        if queued == 0 {
            conn.made_progress();
        }
        conn.queued.fetch_add(size, Ordering::Relaxed);
        if oversized {
            conn.oversize.fetch_add(size, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Whether a connection **already known to be over its share** has to go,
    /// with the room holding `total`.
    fn must_give_way(&self, total: usize, stalled_ms: u64) -> bool {
        let crowded = total > self.limit / 2;
        let last_quarter = total > self.limit - self.limit / 4;
        last_quarter || (crowded && stalled_ms > CROWDED_DEADLINE_MS)
    }

    /// Whether the backlog this connection **already holds** has become a
    /// problem, by the same rule that admits new frames.
    ///
    /// Admission alone is not enough. A connection let past its share while the
    /// room was quiet may be draining slowly when the room fills up, and it is
    /// only judged again when something new is queued for it. Until then the
    /// budget it sits on is taken from everyone else. Its writer asks instead,
    /// because the writer is what a slow connection keeps busy.
    pub fn backlog_must_go(&self, conn: &ConnBudget) -> Option<Refused> {
        let queued = conn.queued.load(Ordering::Relaxed);
        let counted = queued.saturating_sub(conn.oversize.load(Ordering::Relaxed));
        let room = queued_bytes();
        let stalled_ms = conn.stalled_for().unwrap_or(0);
        (counted > self.per_connection && self.must_give_way(room, stalled_ms)).then_some(
            Refused::Share {
                counted,
                size: 0,
                share: self.per_connection,
                room,
                limit: self.limit,
                stalled_ms,
            },
        )
    }

    /// Give the room back, once the bytes have reached the socket.
    ///
    /// **The global counter is decremented by what this connection actually
    /// gave back, never by what the caller asked to give back**, and the two
    /// differ in a race that a live room hits constantly. A disconnecting
    /// connection is reconciled by [`release_all`] from its shard, while its
    /// writer task may already have taken a frame off the queue and be sitting
    /// in `write_all`. `release_all` counts that frame (it is still in
    /// `queued`) and the writer then releases it a second time. Subtracting
    /// blindly wraps `usize`, and because the check is `total > limit`, a
    /// counter one byte below zero reads as sixteen exabytes: every reservation
    /// in the room fails from that moment on, for every connection, forever.
    /// The room drops all of its clients at once and refuses every reconnect,
    /// while holding no memory at all.
    ///
    /// Clamping to what is held makes the two orderings agree. Whichever runs
    /// first frees the bytes; the other finds nothing left and frees nothing.
    pub fn release(conn: &ConnBudget, size: usize) {
        let mut freed = 0;
        let mut left = 0;
        let _ = conn
            .queued
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                freed = held.min(size);
                left = held - freed;
                Some(left)
            });
        QUEUED.fetch_sub(freed, Ordering::Relaxed);
        if freed > 0 {
            conn.made_progress();
        }
        // **The allowance is cleared only when the connection is empty, never
        // drawn down by whatever happened to drain.**
        //
        // Subtracting each release from it looks equivalent and is not: the
        // releases are mostly *ordinary* frames, so a client holding one large
        // payload watched its allowance erode by the room's feed until
        // `counted` (which is `queued` minus the allowance) reached the whole
        // size of the payload it was still being sent. Then it was refused and
        // dropped, having drained every single frame it was ever given.
        //
        // Measured: with a 340 KB compressed data package in flight, 65 feed
        // frames of 4 KB were enough. That is seconds on a live room, which is
        // why this looked like the earlier connect-burst bug and was not: it
        // is steady state, and it is why clients kept cycling after that fix.
        //
        // Nothing is left to erode once `queued` is zero, so clearing there is
        // both correct and the only point at which the allowance is meaningless.
        if left == 0 {
            conn.oversize.store(0, Ordering::Relaxed);
        }
    }

    /// Release everything a connection still holds, when it goes away without
    /// draining. Without this the global budget leaks on every disconnect and
    /// the room slowly refuses to send anything at all.
    ///
    /// Safe to interleave with [`release`] in either order: this takes whatever
    /// is left and leaves zero behind, so a writer still owing a release for a
    /// frame counted here will find nothing to free rather than double-freeing
    /// it.
    pub fn release_all(conn: &ConnBudget) {
        let held = conn.queued.swap(0, Ordering::Relaxed);
        conn.oversize.store(0, Ordering::Relaxed);
        QUEUED.fetch_sub(held, Ordering::Relaxed);
    }
}

/// Shared handle for a connection's accounting.
pub type ConnHandle = Arc<ConnBudget>;

/// The one lock every test in this binary must hold before touching the
/// process-wide budget counters.
///
/// **`QUEUED` and `PEAK` are process-wide statics**, so `cargo test` (which
/// runs one binary's tests concurrently) shares them across modules, not just
/// within one. `budget`'s own tests were serialized; `shard`'s were not, and
/// they build a `Budget` with a one-megabyte limit that is checked against the
/// *global* counter. A budget test that reserved several megabytes and did not
/// release them therefore made every shard test fail with "the room is out of
/// outbound budget", but only when the scheduler interleaved them that way,
/// so it passed locally and failed in CI.
///
/// A `tokio` mutex rather than a `std` one because the tests needing it are a
/// mix: synchronous ones take it with `exclusive`, `#[tokio::test]` ones with
/// `exclusive_async`, and the async ones hold it across an await, which a `std`
/// guard must not do.
#[cfg(test)]
pub(crate) mod testing {
    use super::{PEAK, QUEUED};
    use std::sync::atomic::Ordering;

    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn reset() {
        QUEUED.store(0, Ordering::Relaxed);
        PEAK.store(0, Ordering::Relaxed);
    }

    /// For a synchronous `#[test]`.
    pub(crate) fn exclusive() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = SERIAL.blocking_lock();
        reset();
        guard
    }

    /// For a `#[tokio::test]`, which cannot block to take it.
    pub(crate) async fn exclusive_async() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = SERIAL.lock().await;
        reset();
        guard
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::testing::exclusive;

    /// Have the rest of the room hold `bytes` of the budget.
    ///
    /// The share only binds when the room is short, so a test about the share
    /// has to make it short. Undone by the next `exclusive()`.
    fn others_hold(bytes: usize) {
        QUEUED.fetch_add(bytes, Ordering::Relaxed);
    }

    /// **Size alone never drops a client while the room has budget to spare.**
    #[test]
    fn a_connection_may_burst_past_its_share_in_a_quiet_room() {
        let _guard = exclusive();
        let budget = Budget::new(64 << 20, 256 * 1024);
        let conn = ConnBudget::default();

        // Sixteen shares, none of it drained, and even a slow start forgiven.
        for frame in 0..64 {
            assert!(budget.reserve(&conn, 64 * 1024), "frame {frame} refused");
        }
        conn.backdate(CROWDED_DEADLINE_MS * 2);
        assert!(budget.reserve(&conn, 64 * 1024));
    }

    /// **In a crowded room, over its share is judged on the clock.** What was
    /// queued a moment ago is not evidence; ten seconds of nothing moving is.
    #[test]
    fn a_crowded_room_drops_a_connection_over_its_share_only_once_it_stops_moving() {
        let _guard = exclusive();
        const LIMIT: usize = 1 << 20;
        let budget = Budget::new(LIMIT, 1024);
        others_hold(LIMIT / 2);

        let over = ConnBudget::default();
        assert!(budget.reserve(&over, 1024));
        assert!(
            budget.reserve(&over, 512),
            "dropped for the size of what was queued a moment ago"
        );

        over.backdate(CROWDED_DEADLINE_MS + 1_000);
        let refused = budget.reserve_reported(&over, 512).unwrap_err();
        assert!(matches!(refused, Refused::Share { .. }), "{refused:?}");

        // Draining anything at all buys it another ten seconds.
        Budget::release(&over, 256);
        assert!(budget.reserve(&over, 512));

        // And one within its share is not held to the shorter deadline.
        let within = ConnBudget::default();
        assert!(budget.reserve(&within, 512));
        within.backdate(CROWDED_DEADLINE_MS + 1_000);
        assert!(budget.reserve(&within, 512));
    }

    /// **The last quarter is not available to a hoarder**, however recently it
    /// moved, so everyone else can still be sent their own traffic.
    #[test]
    fn a_connection_over_its_share_cannot_exhaust_the_room() {
        let _guard = exclusive();
        const LIMIT: usize = 1 << 20;
        let budget = Budget::new(LIMIT, 1024);

        let hoarder = ConnBudget::default();
        while budget.reserve(&hoarder, 1024) {}
        assert_eq!(queued_bytes(), LIMIT - LIMIT / 4);

        let neighbor = ConnBudget::default();
        assert!(
            budget.reserve(&neighbor, 1024),
            "a client within its share was refused because of another's backlog"
        );
    }

    /// `GetDataPackage` on a 35-game seed is 2.5 MiB against a 256 KiB share.
    /// Before the progress guarantee it could never be sent, so asking for the
    /// data package disconnected the client for being "too slow" while idle.
    #[test]
    fn one_message_larger_than_the_share_is_still_deliverable() {
        let _guard = exclusive();
        let budget = Budget::new(1 << 20, 1024);
        let conn = ConnBudget::default();

        assert!(
            budget.reserve(&conn, 4096),
            "an idle connection must be able to make progress on any one message"
        );

        // And it must not lock out what queues up behind it: the oversize
        // message is not counted against the share for later admissions.
        others_hold(3 << 18);
        assert!(budget.reserve(&conn, 512));
        assert!(budget.reserve(&conn, 512));
        assert!(!budget.reserve(&conn, 1), "the share itself still applies");
    }

    #[test]
    fn the_oversize_allowance_is_cleared_by_the_message_that_claimed_it() {
        let _guard = exclusive();
        let budget = Budget::new(1 << 20, 1024);
        let conn = ConnBudget::default();

        assert!(budget.reserve(&conn, 4096));
        Budget::release(&conn, 4096);
        assert_eq!(conn.queued.load(Ordering::Relaxed), 0);
        assert_eq!(conn.oversize.load(Ordering::Relaxed), 0);

        // Back to an ordinary share, with no leftover allowance.
        others_hold(3 << 18);
        assert!(budget.reserve(&conn, 1024));
        assert!(!budget.reserve(&conn, 1));
    }

    /// The allowance is for a connection that is not **behind**, which is not
    /// the same as one that is *empty*, and the difference was a live bug.
    ///
    /// This test used to assert the opposite: that 512 bytes in the queue was
    /// enough to forfeit the allowance. That made admission a race against the
    /// writer rather than a rule, and on a real room it dropped healthy clients
    /// in a loop: a `RoomInfo` not yet on the wire was enough to have the data
    /// package refused and the client closed as "too slow" while idle.
    ///
    /// Behind means *at the share*. That is still refused, and that is the
    /// protection this was reaching for.
    #[test]
    fn only_a_connection_at_its_share_is_refused_the_oversize_allowance() {
        let _guard = exclusive();
        let budget = Budget::new(1 << 20, 1024);
        others_hold(3 << 18);

        // Mid-drain: a little queued, nowhere near the share.
        let draining = ConnBudget::default();
        assert!(budget.reserve(&draining, 512));
        assert!(
            budget.reserve(&draining, 4096),
            "a connection with room left in its share is not behind, and \
             refusing it here is what dropped live clients in a reconnect loop"
        );

        // Genuinely behind: nothing of its share remains.
        let stalled = ConnBudget::default();
        assert!(budget.reserve(&stalled, 1024));
        assert!(
            !budget.reserve(&stalled, 4096),
            "a connection that has used its whole share must still be refused"
        );
    }

    /// **Pipelined data-package requests, which is what real clients send.**
    ///
    /// A client asks per game and does not wait for each reply, so the second
    /// large payload arrives while the first is still on the wire. This test
    /// asserted the opposite (one in flight at a time) and that rule closed
    /// healthy clients in a reconnect loop on a live 189-slot, 106-game room.
    #[test]
    fn pipelined_large_payloads_are_all_admitted() {
        let _guard = exclusive();
        let budget = Budget::new(64 << 20, 256 * 1024);
        let conn = ConnBudget::default();

        assert!(budget.reserve(&conn, 9_058), "RoomInfo");
        assert!(budget.reserve(&conn, 400_000), "first data package");
        assert!(
            budget.reserve(&conn, 380_000),
            "a second data package, requested before the first drained"
        );
        assert!(
            budget.reserve(&conn, 6_193_114),
            "and the whole-room package"
        );
    }

    /// **A client that drains everything it is given is never refused.**
    ///
    /// The steady-state failure, and the one that survived two earlier fixes.
    /// A connection holding one large payload (a compressed data package, say)
    /// also receives the room's ordinary feed, and each of those releases
    /// used to draw down the oversize allowance. `counted` is `queued` minus
    /// that allowance, so it climbed by 4 KB per feed frame until it reached
    /// the share and the client was dropped, having kept up with every byte.
    ///
    /// Measured on a live room: 65 frames of 4 KB was enough. Seconds of play.
    ///
    /// The loop runs far past that, and the assertion is about the client's
    /// *behavior* (it drained everything) rather than about any counter, so
    /// it holds however the accounting is rearranged underneath.
    #[test]
    fn a_client_draining_everything_is_never_refused_behind_a_large_payload() {
        let _guard = exclusive();
        let budget = Budget::new(64 << 20, 256 * 1024);
        let conn = ConnBudget::default();

        // Still on the wire for the whole test, which is the point: a big
        // write takes time, and the feed does not stop while it happens.
        assert!(budget.reserve(&conn, 340_000), "the data package");

        for frame in 0..1_000 {
            assert!(
                budget.reserve(&conn, 4_000),
                "feed frame {frame} refused after {} bytes, every one of which \
                 this client had already drained",
                frame * 4_000
            );
            Budget::release(&conn, 4_000);
        }

        // And the allowance is still doing its job at the end rather than
        // having quietly become permanent: once the payload drains, the
        // connection is back to an ordinary share.
        Budget::release(&conn, 340_000);
        others_hold(48 << 20);
        assert!(budget.reserve(&conn, 262_144), "a full ordinary share");
        assert!(
            !budget.reserve(&conn, 1),
            "the share must still cap ordinary traffic afterwards"
        );
    }

    /// **A data package fetched in pieces must not drop the client.**
    ///
    /// The failure that survived three fixes, because none of them touched this
    /// path. Clients ask for the data package per game (1,825 requests across
    /// 130 connections on the live room, about fourteen each) and each reply
    /// is its own frame. None is individually larger than the share, so none
    /// takes the oversize allowance; they simply add up, pass 256 KiB, and the
    /// client is dropped moments after connecting having asked for nothing but
    /// the names of the games.
    ///
    /// It needs no item feed, which is what ruled out every earlier
    /// explanation: the room was quiet and it still happened.
    #[test]
    fn a_data_package_fetched_in_pieces_does_not_drop_the_client() {
        let _guard = exclusive();
        // The live room: a 6.19 MB package, so this is the share it now gets.
        let share = crate::per_connection_budget_for(6_193_114);
        let budget = Budget::new(128 << 20, share);
        let conn = ConnBudget::default();

        assert!(budget.reserve(&conn, 9_058), "RoomInfo");
        // Fourteen replies at the *compressed* size the wire actually carries:
        // 340 KB of package split fourteen ways. **Each is comfortably under
        // even the old 256 KiB share**, which is the whole point: none of them
        // is individually oversize, so none takes the allowance and every one
        // counts. Nothing drains in between because the writer is still working
        // through the first.
        const PIECE: usize = 24_000;
        const {
            assert!(
                PIECE < 256 * 1024,
                "the test must exercise the ordinary path, not the allowance"
            );
        }
        for piece in 0..14 {
            assert!(
                budget.reserve(&conn, PIECE),
                "data-package piece {piece} refused; the client is dropped for \
                 asking what games are in the room"
            );
        }

        // And uncompressed, which is what a client without deflate receives.
        let plain = ConnBudget::default();
        for piece in 0..14 {
            assert!(
                budget.reserve(&plain, 442_000),
                "uncompressed data-package piece {piece} refused"
            );
        }
    }

    /// **A client that fetches the package twice at once must not be dropped.**
    ///
    /// Refunct requests every game in one burst and also walks the same list
    /// backwards, one more request per reply. On a live five-slot room where
    /// one game was four fifths of the package, the third reply asked for that
    /// game again with its first copy still in flight, and the client was
    /// dropped half a second after every connect.
    #[test]
    fn a_data_package_fetched_twice_at_once_does_not_drop_the_client() {
        let _guard = exclusive();
        // Reply sizes measured from that room, in the order it lists its games.
        const REPLIES: [usize; 6] = [200, 1_772, 9_740, 56_752, 341_632, 7_303];
        let share = crate::per_connection_budget_for(REPLIES.iter().sum());
        let budget = Budget::new(64 << 20, share);
        let conn = ConnBudget::default();

        // The burst, and the walk's first request, which waits for nothing.
        let mut walk = REPLIES.iter().rev();
        for size in REPLIES.iter().chain(walk.next()) {
            assert!(budget.reserve(&conn, *size), "burst reply refused");
        }
        // Each small reply that lands asks for one more. The large one is
        // still being written, so nothing behind it drains.
        for landed in &REPLIES[..4] {
            Budget::release(&conn, *landed);
            let size = *walk.next().expect("six games, five requests at most");
            assert!(
                budget.reserve(&conn, size),
                "second copy of a {size}-byte reply refused; the client is \
                 dropped for fetching the data package twice"
            );
        }
    }

    /// **A connection is born having just made progress.**
    ///
    /// The stall test reads `now - last_progress`, so a zero there would mean
    /// every connection on a process older than the deadline is born already
    /// stalled, and dropped the instant anything queued for it. That failure
    /// would begin two minutes after each restart and look exactly like the bug
    /// the deadline exists to fix.
    #[test]
    fn a_new_connection_is_not_born_stalled() {
        let _guard = exclusive();
        let budget = Budget::new(64 << 20, 256 * 1024);
        let conn = ConnBudget::default();
        assert_eq!(conn.stalled_for(), None, "nothing queued yet");

        assert!(budget.reserve(&conn, 4_000));
        let stalled = conn.stalled_for().expect("now holding a backlog");
        assert!(
            stalled < 1_000,
            "a connection that has only just been created reports {stalled}ms of \
             stall, so it will be dropped as soon as anything is sent to it"
        );
    }

    /// **Depth is not the test; progress is.**
    ///
    /// A client handed megabytes in a burst (a data-package fetch) and
    /// draining every one of them is keeping up, however deep the queue got.
    /// Judging it on depth blames the peer for the room's own burst.
    #[test]
    fn a_client_that_keeps_draining_is_never_judged_behind() {
        let _guard = exclusive();
        let budget = Budget::new(128 << 20, crate::per_connection_budget_for(6_193_114));
        let conn = ConnBudget::default();

        for round in 0..200 {
            assert!(
                budget.reserve(&conn, 442_000),
                "round {round}: refused a client that has drained everything"
            );
            Budget::release(&conn, 442_000);
        }
        assert_eq!(conn.stalled_for(), None);
    }

    /// **A client that has genuinely stopped reading is still dropped**, which
    /// is what keeps the deadline from being a way to hoard the room's budget.
    ///
    /// The keepalive catches a peer that is simply gone. This catches the
    /// rarer one that answers pings (they are written straight to the socket,
    /// bypassing this queue) while never draining a byte of what it asked for.
    #[test]
    fn a_client_that_has_stopped_draining_is_refused_however_shallow_its_queue() {
        let _guard = exclusive();
        let budget = Budget::new(64 << 20, 8 << 20);
        let conn = ConnBudget::default();

        // A trivial backlog, far under any depth limit: depth is not the test.
        assert!(budget.reserve(&conn, 100));
        conn.backdate(STALL_DEADLINE_MS + 1_000);

        let refused = budget
            .reserve_reported(&conn, 100)
            .expect_err("a connection that has moved nothing must be refused");
        assert!(
            matches!(refused, Refused::Stalled { .. }),
            "refused for the wrong reason, so the log will mislead: {refused:?}"
        );
        assert_eq!(
            refused.as_text(),
            "it has not drained anything in two minutes"
        );
    }

    /// ...and one byte of progress clears it. The deadline measures movement,
    /// not how long the connection has been busy.
    #[test]
    fn any_progress_clears_the_stall() {
        let _guard = exclusive();
        let budget = Budget::new(64 << 20, 8 << 20);
        let conn = ConnBudget::default();

        // **Two frames, and only one drains.** The queue must still hold
        // something afterwards, or this passes for the wrong reason: an empty
        // queue is never stalled, so a release that empties it would clear the
        // refusal even if progress were not being recorded at all.
        assert!(budget.reserve(&conn, 4_000));
        assert!(budget.reserve(&conn, 4_000));
        conn.backdate(STALL_DEADLINE_MS + 1_000);
        assert!(budget.reserve_reported(&conn, 100).is_err());

        // The writer completes one of them; the other is still queued.
        Budget::release(&conn, 4_000);
        assert!(conn.stalled_for().is_some(), "still holding a backlog");
        assert!(
            budget.reserve(&conn, 100),
            "a connection that just got bytes onto its socket is not stalled"
        );
    }

    /// The global cap is now the only thing bounding a client that hoards large
    /// payloads, so it has to actually bind.
    #[test]
    fn the_global_cap_still_stops_a_client_hoarding_large_payloads() {
        let _guard = exclusive();
        let budget = Budget::new(4 << 20, 256 * 1024);
        let conn = ConnBudget::default();

        let mut admitted = 0;
        for _ in 0..64 {
            if budget.reserve(&conn, 1 << 20) {
                admitted += 1;
            }
        }
        assert_eq!(
            admitted, 4,
            "one connection took more than the room's whole budget"
        );
    }

    #[test]
    fn the_global_limit_still_binds_an_oversize_message() {
        let _guard = exclusive();
        let budget = Budget::new(2048, 1024);
        let conn = ConnBudget::default();

        assert!(
            !budget.reserve(&conn, 4096),
            "the process-wide cap is not something one connection may exceed"
        );
        assert_eq!(
            queued_bytes(),
            0,
            "a refused reservation must leave no trace"
        );
    }

    #[test]
    fn a_connection_is_capped_by_its_own_share_when_budget_is_short() {
        let _guard = exclusive();
        let budget = Budget::new(1 << 20, 1024);
        let conn = ConnBudget::default();
        others_hold(3 << 18);

        assert!(budget.reserve(&conn, 512));
        assert!(budget.reserve(&conn, 512));
        assert!(
            !budget.reserve(&conn, 1),
            "past its share, this connection must be refused"
        );

        // And draining frees it up again.
        Budget::release(&conn, 512);
        assert!(budget.reserve(&conn, 512));
    }

    #[test]
    fn the_global_ceiling_holds_even_when_each_connection_is_within_its_share() {
        let _guard = exclusive();
        // Ten connections each entitled to 1 KiB, but only 4 KiB in total:
        // the shape that matters at 6000 connections, where per-connection
        // shares vastly oversubscribe the process.
        let budget = Budget::new(4096, 1024);
        let conns: Vec<ConnBudget> = (0..10).map(|_| ConnBudget::default()).collect();

        let mut accepted = 0;
        for conn in &conns {
            if budget.reserve(conn, 1024) {
                accepted += 1;
            }
        }
        assert_eq!(
            accepted, 4,
            "the global cap should bind before the per-connection one"
        );
        assert_eq!(queued_bytes(), 4096);
    }

    #[test]
    fn a_refused_reservation_does_not_consume_budget() {
        let _guard = exclusive();
        let budget = Budget::new(1024, 1024);
        let conn = ConnBudget::default();
        assert!(budget.reserve(&conn, 1024));
        assert!(!budget.reserve(&ConnBudget::default(), 1));
        // The failed attempt must not leave its bytes behind, or the budget
        // ratchets down until nothing can be sent.
        assert_eq!(queued_bytes(), 1024);
    }

    /// **The room-killer, in one assertion.**
    ///
    /// A connection disconnects. Its shard reconciles the whole reservation
    /// with `release_all`, but its writer task had already taken that frame off
    /// the queue and was inside `write_all`; when the write returns, the writer
    /// releases the same bytes again. Subtracting them twice wrapped the
    /// process-wide counter to just under `usize::MAX`, and since admission is
    /// `total > limit`, *every* reservation in the room failed from then on:
    /// all clients dropped in the same instant, every reconnect dropped on
    /// arrival, and the process held no memory to show for it. Seen live as
    /// `pahoa_outbound_queued_bytes 18446744073709548046`: 3570 bytes below
    /// zero was enough to end the room.
    #[test]
    fn releasing_a_frame_a_disconnect_already_reconciled_does_not_wrap() {
        let _guard = exclusive();
        let budget = Budget::new(1 << 20, 1 << 16);
        let conn = ConnBudget::default();

        assert!(budget.reserve(&conn, 3570));
        assert_eq!(queued_bytes(), 3570);

        // The shard sees the disconnect and hands back everything outstanding.
        Budget::release_all(&conn);
        assert_eq!(queued_bytes(), 0);

        // The writer's `write_all` returns and it releases the frame it had
        // already popped: the same bytes, a second time.
        Budget::release(&conn, 3570);

        assert_eq!(
            queued_bytes(),
            0,
            "the global counter wrapped; every reservation in the room would \
             now fail forever"
        );
    }

    /// The same race with the halves reversed, which is equally reachable: the
    /// writer finishes first and the shard reconciles afterwards.
    #[test]
    fn a_disconnect_after_the_writer_released_frees_nothing_twice() {
        let _guard = exclusive();
        let budget = Budget::new(1 << 20, 1 << 16);
        let conn = ConnBudget::default();

        assert!(budget.reserve(&conn, 1024));
        assert!(budget.reserve(&conn, 512));
        Budget::release(&conn, 1024);
        assert_eq!(queued_bytes(), 512);

        Budget::release_all(&conn);
        assert_eq!(
            queued_bytes(),
            0,
            "only the undrained remainder should come back"
        );
    }

    /// Partial credit, not blind subtraction: a release larger than what is
    /// held frees what is held and stops there.
    #[test]
    fn a_release_never_frees_more_than_the_connection_holds() {
        let _guard = exclusive();
        let budget = Budget::new(1 << 20, 1 << 16);
        let conn = ConnBudget::default();

        assert!(budget.reserve(&conn, 256));
        Budget::release(&conn, 4096);
        assert_eq!(queued_bytes(), 0);

        // And a release against a connection holding nothing is a no-op rather
        // than a hole in the global counter.
        Budget::release(&conn, 4096);
        assert_eq!(queued_bytes(), 0);
    }

    #[test]
    fn a_disconnect_returns_what_it_was_holding() {
        let _guard = exclusive();
        let budget = Budget::new(1 << 20, 1 << 20);
        let conn = ConnBudget::default();
        budget.reserve(&conn, 4096);
        Budget::release_all(&conn);
        assert_eq!(
            queued_bytes(),
            0,
            "a dropped connection must not leak budget"
        );
    }
    /// **The live-room failure, in the shape it actually took.**
    ///
    /// Every real client requests the data package on connect when its cached
    /// checksums miss, and the reply is megabytes against a 256 KiB share. The
    /// allowance exists for exactly that, but gated on an empty queue it only
    /// fired if the writer had already drained the `RoomInfo` sent moments
    /// before, which on a busy room it usually had not.
    ///
    /// The result was a reconnect loop: connect, ask, get dropped as "cannot
    /// keep up" while completely idle, reconnect five seconds later. Room-wide
    /// queued bytes never exceeded 3.28 MiB of a 64 MiB budget, which is what
    /// ruled out the global cap and pointed here.
    #[test]
    fn a_data_package_is_deliverable_behind_an_undrained_room_info() {
        let _guard = exclusive();
        let budget = Budget::new(64 << 20, 256 * 1024);
        let conn = ConnBudget::default();

        assert!(budget.reserve(&conn, 2_000), "RoomInfo queues fine");
        assert!(
            budget.reserve(&conn, 3_200_000),
            "the data package must reach a client that is not behind; refusing \
             it here closes an idle client as too slow"
        );
    }

    /// **An idle client is not a slow one, and a quiet room must not drop the
    /// whole population the moment it says something.**
    ///
    /// This is the failure the stall deadline introduced and very nearly
    /// shipped. Nothing queued means no stall (that part was right) but the
    /// progress clock only advanced when bytes *drained*, so a slot that heard
    /// nothing for an hour kept an hour-old timestamp. The first frame of the
    /// next burst was admitted, because the queue was empty; the **second** saw
    /// a non-empty queue against that stale clock and the client was dropped.
    ///
    /// On an async room, where a slot can idle for a long time and then get two
    /// frames at once, that is every client on the room's first activity.
    ///
    /// The keepalive does not cover it: pings are written straight to the
    /// socket, bypassing this queue, so they release nothing and move no clock.
    #[test]
    fn a_client_idle_in_a_quiet_room_survives_the_next_burst() {
        let _guard = exclusive();
        let budget = Budget::new(64 << 20, 8 << 20);
        let conn = ConnBudget::default();

        // Connected, and told nothing for far longer than the deadline.
        conn.backdate(STALL_DEADLINE_MS * 10);
        assert_eq!(conn.stalled_for(), None, "an empty queue is never stalled");

        // The room finally speaks: several frames, closer together than the
        // writer drains them.
        for frame in 0..8 {
            assert!(
                budget.reserve(&conn, 4_000),
                "frame {frame} of a burst to a client that has been idle, not slow"
            );
        }
    }

    /// ...and the refresh cannot whitewash a client that is genuinely stuck,
    /// because its queue never reaches empty for the refresh to fire on.
    #[test]
    fn a_stuck_client_is_still_caught_after_the_idle_fix() {
        let _guard = exclusive();
        let budget = Budget::new(64 << 20, 8 << 20);
        let conn = ConnBudget::default();

        assert!(
            budget.reserve(&conn, 4_000),
            "first frame, on an empty queue"
        );
        // It never drains, so nothing refreshes the clock from here.
        conn.backdate(STALL_DEADLINE_MS + 1_000);

        let refused = budget
            .reserve_reported(&conn, 100)
            .expect_err("a client holding a backlog it never moves is behind");
        assert!(matches!(refused, Refused::Stalled { .. }), "{refused:?}");
    }
}
