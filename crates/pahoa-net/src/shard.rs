//! Fan-out shards.
//!
//! The room actor must not walk 6000 connections per broadcast. A mass release
//! emits ~3,500 broadcasts; iterating every connection for each would be over
//! twenty million sends on the one task that also owns all mutable state, and
//! everything else would stall behind it.
//!
//! So the actor sends each broadcast to K shard tasks (a handful of messages,
//! not thousands) and each shard expands the audience against the membership
//! it owns and writes to its own connections, in parallel, off the critical path.
//!
//! Shard assignment is `conn_id % K`, so the actor knows which shard owns a
//! connection without a lookup.

use crate::budget::{Budget, ConnHandle};
use crate::ws::Outgoing;
use crate::ws::deflate::Deflater;
use bytes::Bytes;
use pahoa_room::{ConnId, Recipients, SlotKey};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

/// What the writer task for one connection accepts.
#[derive(Debug, Clone)]
pub enum Outbound {
    /// An already-encoded frame. Cloning is a refcount bump, which is what makes
    /// "encode once, send to many" actually cheap.
    Frame(Bytes),
    Close(&'static str),
}

/// A close that does not depend on the queue it is closing.
///
/// **This exists because the obvious version deadlocks against itself.** A
/// connection is marked lagged precisely *because* its outbound queue
/// overflowed; queuing the close onto that same full queue therefore fails in
/// exactly the case the close exists for, and the room then forgets a client
/// that never learned it was dropped. The socket stays open, the player keeps
/// typing into a room that is no longer listening, and neither side can tell.
///
/// A capacity of one is the whole design: a second close is redundant, so a
/// full channel here means one is already on its way and dropping the duplicate
/// is correct rather than lossy.
pub type CloseSignal = mpsc::Sender<&'static str>;

/// Close `member`, preferring the ordered path and guaranteeing the outcome.
///
/// The queue is tried first so that anything already queued for this connection
/// still reaches it: an admin kick sends the player an explanation immediately
/// before closing, and jumping the queue would drop it. The out-of-band signal
/// is the fallback, and it only fires when the queue is full, which is when
/// those queued frames were never going to be delivered anyway.
fn close_member(member: &Member, reason: &'static str) {
    if member.tx.try_send(Outbound::Close(reason)).is_ok() {
        return;
    }
    // Full or gone. `try_send` failing here means either a close is already
    // pending or the writer has stopped; both end the connection.
    force_close(member, reason);
}

/// Close without going through the outbound queue at all.
///
/// For a connection already known not to be keeping up, and the distinction
/// from [`close_member`] is the whole fix rather than a refinement of it.
/// A queue that *accepts* a close is not a queue that will *deliver* one: the
/// common way to lag is to exhaust the byte budget while the writer sits in a
/// `write_all` against a peer that has stopped reading. The queue then has room,
/// the ordered close is happily accepted, and it waits behind frames that will
/// never be written. Every path that queues the close therefore succeeds and
/// nothing reaches the socket, which is exactly the state that looked, from
/// the room's side, like a completed disconnect.
///
/// A client that is not draining cannot read a courtesy close frame anyway, so
/// nothing is lost by skipping the queue for it.
fn force_close(member: &Member, reason: &'static str) {
    let _ = member.close.try_send(reason);
}

/// Membership the shard needs to expand [`Recipients`] locally.
#[derive(Debug, Clone)]
struct Member {
    tx: mpsc::Sender<Outbound>,
    /// The escape hatch for closing a connection whose queue is full. See
    /// [`CloseSignal`].
    close: CloseSignal,
    auth: bool,
    no_text: bool,
    slot: Option<SlotKey>,
    /// The window size this connection negotiated, if it took deflate at all.
    ///
    /// Carried as a size rather than a flag because a client may cap our window
    /// below the default and will then inflate with that smaller window;
    /// compressing with a larger one emits back-references it cannot resolve.
    deflate: Option<u8>,
    /// This connection's share of the outbound byte budget, shared with its
    /// writer task, which releases bytes as they reach the socket.
    budget: ConnHandle,
    /// Already dropped for falling behind; nothing more is queued for it.
    lagged: bool,
    /// The slot's send filter, if it has one.
    ///
    /// Held per connection rather than looked up per slot because the shard has
    /// no slot table beyond `by_slot` and the check runs once per recipient per
    /// broadcast: a pointer compare and at most a few rule tests, on the path
    /// a mass release walks. Shared behind an `Arc` so pushing a filter to a
    /// slot's six connections copies nothing.
    filter: Option<Arc<pahoa_room::filter::Filter>>,
    /// This connection arrived on the scoped port and receives only what
    /// concerns its own slot.
    ///
    /// Set once, on `Add`, and never by an `Update`: the policy comes from the
    /// port, and nothing a client sends may lower it. See
    /// `docs/scoped-feed.md`.
    scoped: bool,
}

/// Membership flags a shard needs to filter broadcasts without consulting the
/// actor: authenticated, `NoText`, and which slot (if any) the connection holds.
pub type Membership = (bool, bool, Option<SlotKey>);

#[derive(Debug)]
pub enum ShardMsg {
    Add {
        conn: ConnId,
        tx: mpsc::Sender<Outbound>,
        close: CloseSignal,
        deflate: Option<u8>,
        budget: ConnHandle,
        /// From the port this connection arrived on, and fixed for its life.
        scoped: bool,
    },
    Remove {
        conn: ConnId,
    },
    /// Authentication or tag change; shards keep these so they can filter
    /// without asking the actor.
    Update {
        conn: ConnId,
        auth: bool,
        no_text: bool,
        slot: Option<SlotKey>,
    },
    /// Replace this connection's send filter. Separate from `Update` because a
    /// filter changes for reasons that have nothing to do with membership (an
    /// operator editing it mid-game) and because the room pushes it to every
    /// connection of a slot at once.
    SetFilter {
        conn: ConnId,
        filter: Option<Arc<pahoa_room::filter::Filter>>,
    },
    Send {
        conn: ConnId,
        msg: Outgoing,
        /// What a filter rule may name this frame, if anything. `None` is
        /// unfilterable and always delivered. See
        /// `pahoa_room::filter::outbound_tag`.
        tag: Option<OutTag>,
    },
    Broadcast {
        to: Recipients,
        msg: Outgoing,
        tag: Option<OutTag>,
    },
    Close {
        conn: ConnId,
        reason: &'static str,
    },
    /// A frame for this shard was discarded, so whoever would have received it
    /// may be out of sync and cannot tell. Close them.
    ///
    /// `Some` is one connection, whose own `Send` was lost. `None` is every
    /// connection this shard owns, which is the answer for a lost broadcast:
    /// the audience is expanded *here*, so the actor that dropped it does not
    /// know who it was for, and finding out would mean doing the per-connection
    /// walk shards exist to avoid.
    Desynced {
        conn: Option<ConnId>,
    },
}

/// Why a connection is closed after a frame was discarded.
///
/// Not a lag disconnect and deliberately worded differently: the client did
/// nothing wrong and was keeping up fine.
const DESYNCED: &str = "server dropped a frame";

/// What a filter rule can match an outbound frame against.
///
/// Resolved once by the actor, from the packets, before they are encoded: the
/// shard sees only bytes by then. `Arc` because one broadcast hands the same
/// tag to every shard.
pub type OutTag = Arc<(pahoa_room::filter::Kind, Vec<String>)>;

impl ShardMsg {
    /// Whether this message changes what a shard *knows* rather than what it
    /// sends.
    ///
    /// The distinction decides which of a shard's two inboxes it takes, and the
    /// two have opposite failure modes. Dropping a frame under load is the
    /// design: that is what the bounded queue and the lag rule are for. **
    /// Dropping a membership change is silent corruption**: a lost `Remove`
    /// strands a member and the outbound budget it holds for the life of the
    /// process, a lost `Add` leaves a connection that never receives anything,
    /// and a lost `Update` leaves one filtered against stale flags. None of
    /// those recover, and none of them look like anything from outside.
    fn is_control(&self) -> bool {
        matches!(
            self,
            Self::Add { .. }
                | Self::Remove { .. }
                | Self::Update { .. }
                | Self::SetFilter { .. }
                // A close that does not arrive is a connection that should be
                // gone and is not: an admin kick reporting success while the
                // player keeps playing.
                | Self::Close { .. }
                // And the whole point of this one is that it is the answer to a
                // dropped message; sending it down the queue that just refused
                // one would be circular.
                | Self::Desynced { .. }
        )
    }
}

/// Handles for the actor to talk to its shards.
///
/// **Two inboxes per shard, and the split is load-bearing.** Frames go through
/// a bounded queue, because bounding it is the whole backpressure mechanism:
/// the room holds finite memory under a mass release precisely because that
/// queue can refuse. Membership changes go through an unbounded one, because
/// there is no useful way to refuse them. See [`ShardMsg::is_control`].
///
/// Unbounded is safe here in a way it would not be for frames: control traffic
/// is bounded by connection *churn* rather than by broadcast volume, each
/// message is a handful of bytes, and the actor never blocks on either.
#[derive(Debug, Clone)]
pub struct Shards {
    txs: Vec<mpsc::Sender<ShardMsg>>,
    control: Vec<mpsc::UnboundedSender<ShardMsg>>,
}

impl Shards {
    pub fn spawn(count: usize, queue_depth: usize, compression_level: u32, budget: Budget) -> Self {
        let mut txs = Vec::with_capacity(count);
        let mut control = Vec::with_capacity(count);
        for index in 0..count {
            let (tx, rx) = mpsc::channel(queue_depth);
            let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
            txs.push(tx);
            control.push(ctl_tx);
            tokio::spawn(run_shard(
                index,
                rx,
                ctl_rx,
                compression_level,
                budget.clone(),
            ));
        }
        Self { txs, control }
    }

    pub fn len(&self) -> usize {
        self.txs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.txs.is_empty()
    }

    fn shard_of(&self, conn: ConnId) -> &mpsc::Sender<ShardMsg> {
        &self.txs[conn.0 as usize % self.txs.len()]
    }

    /// Route to the one shard that owns this connection.
    ///
    /// Never awaits, on either inbox: the actor blocking on a shard would
    /// reintroduce exactly the head-of-line stall shards exist to prevent.
    /// Control messages take the unbounded queue so that "never awaits" does
    /// not have to mean "may be discarded", which it did, and which cost a
    /// live room 7 MiB of its outbound budget permanently.
    pub fn tell(&self, conn: ConnId, msg: ShardMsg) {
        if msg.is_control() {
            // Fails only once the shard task is gone, which is process
            // shutdown; there is nothing to strand at that point.
            let _ = self.control(conn).send(msg);
            return;
        }
        if self.shard_of(conn).try_send(msg).is_err() {
            // **The frame is gone, so the connection has to go too.** There is
            // no version of this where the room carries on: it advances a
            // slot's send index as it sends, so a discarded `ReceivedItems`
            // leaves the room believing that slot holds items it never
            // received, and the client has no way to notice. Closing is safe
            // where dropping is not, because the protocol resumes:
            // `Connect` resends `checked_locations` in full and replays the
            // item queue from zero. See `budget.rs`.
            crate::metrics::record_shard_overflow();
            let _ = self
                .control(conn)
                .send(ShardMsg::Desynced { conn: Some(conn) });
        }
    }

    /// The unbounded half of one shard's inbox.
    fn control(&self, conn: ConnId) -> &mpsc::UnboundedSender<ShardMsg> {
        &self.control[conn.0 as usize % self.control.len()]
    }

    /// Hand a broadcast to every shard. Cost to the actor is K sends.
    ///
    /// The message travels **uncompressed**: each shard compresses it at most
    /// once, covering all of its own deflate connections. That is O(shards)
    /// compressions rather than O(connections), and it keeps the work off the
    /// actor: measured at ~175µs for a full 140-packet chunk, which across a
    /// mass release would be half a second of mailbox stall.
    pub fn broadcast(&self, to: Recipients, msg: Outgoing, tag: Option<OutTag>) {
        for (index, tx) in self.txs.iter().enumerate() {
            if tx
                .try_send(ShardMsg::Broadcast {
                    to: to.clone(),
                    msg: msg.clone(),
                    tag: tag.clone(),
                })
                .is_err()
            {
                // Every connection this shard owns, because the audience is
                // expanded inside the shard and nothing here knows who the
                // broadcast was for. Over-closing costs those clients a
                // reconnect; under-closing costs one of them a game that
                // silently disagrees with the room. See `ShardMsg::Desynced`.
                crate::metrics::record_shard_overflow();
                let _ = self.control[index].send(ShardMsg::Desynced { conn: None });
            }
        }
    }
}

async fn run_shard(
    index: usize,
    mut rx: mpsc::Receiver<ShardMsg>,
    mut control: mpsc::UnboundedReceiver<ShardMsg>,
    level: u32,
    budget: Budget,
) {
    let mut members: HashMap<ConnId, Member> = HashMap::new();
    // Slot membership, so `Recipients::Slot` needs no scan.
    let mut by_slot: HashMap<SlotKey, Vec<ConnId>> = HashMap::new();
    // One compressor per negotiated window size, shareable across every
    // connection using that size precisely because `server_no_context_takeover`
    // makes it stateless. In practice this holds exactly one entry (a client
    // capping our window below the default is rare) so the linear scan is
    // cheaper than hashing, and it is bounded at the seven legal sizes.
    let mut deflaters: Vec<(u8, Deflater)> = Vec::new();
    // One generator per shard, seeded from the shard index so two shards do not
    // draw the same sequence. Independent streams are fine: a sampling rule is
    // a proportion over many messages, not a schedule.
    let mut sampler = pahoa_room::filter::Sampler::new(0x9E37_79B9_7F4A_7C15 ^ index as u64);
    // Whether every member currently held has already been closed by a
    // whole-population desync sweep. See the `Desynced { conn: None }` arm.
    let mut swept = false;

    loop {
        // **Membership first, deliberately.** A shard that is behind on frames
        // is still expected to know who is connected (that is what it is being
        // asked about) and every ordering the room depends on wants it this
        // way round: the transport must know a connection is authenticated
        // before the join broadcast it belongs in, and must have its filter
        // before anything filterable reaches it.
        //
        // Control cannot starve frames: it is bounded by connection churn,
        // while frames are bounded by broadcast volume, and a room generates
        // vastly more of the second.
        let msg = tokio::select! {
            biased;
            Some(msg) = control.recv() => msg,
            msg = rx.recv() => match msg {
                Some(msg) => msg,
                // The actor is gone. Drain whatever membership is still queued
                // so no reservation is stranded on the way out, then stop.
                None => match control.try_recv() {
                    Ok(msg) => msg,
                    Err(_) => break,
                },
            },
        };
        match msg {
            ShardMsg::Add {
                conn,
                tx,
                close,
                deflate,
                budget,
                scoped,
            } => {
                // A member the last sweep never saw, so the next dropped
                // broadcast has somebody new to close and the guard has to
                // stand down.
                swept = false;
                members.insert(
                    conn,
                    Member {
                        tx,
                        close,
                        auth: false,
                        no_text: false,
                        slot: None,
                        deflate,
                        budget,
                        lagged: false,
                        filter: None,
                        scoped,
                    },
                );
            }
            ShardMsg::Remove { conn } => {
                if let Some(m) = members.remove(&conn) {
                    // Whatever it never drained goes back to the global budget,
                    // or every disconnect leaks and the room eventually refuses
                    // to send anything at all.
                    Budget::release_all(&m.budget);
                    if let Some(slot) = m.slot
                        && let Some(list) = by_slot.get_mut(&slot)
                    {
                        list.retain(|c| *c != conn);
                    }
                }
            }
            ShardMsg::Update {
                conn,
                auth,
                no_text,
                slot,
            } => {
                if let Some(m) = members.get_mut(&conn) {
                    // **Where the two halves of the deflate question meet.**
                    // Whether a connection negotiated permessage-deflate is
                    // settled during the handshake, before `Connect` (so the
                    // game is not known yet) and the game arrives later, known
                    // only to the room. `Member` is the one place holding both.
                    //
                    // On the `None -> Some` transition only, which is exactly
                    // "this connection authenticated": it fires once per
                    // connection, and a `ConnectUpdate` (which trackers send
                    // routinely) is `Some -> Some` and does not count again.
                    if m.slot.is_none()
                        && let Some(key) = slot
                    {
                        crate::metrics::record_client_deflate(key, m.deflate.is_some());
                    }
                    if m.slot != slot {
                        if let Some(old) = m.slot
                            && let Some(list) = by_slot.get_mut(&old)
                        {
                            list.retain(|c| *c != conn);
                        }
                        if let Some(new) = slot {
                            by_slot.entry(new).or_default().push(conn);
                        }
                        m.slot = slot;
                    }
                    m.auth = auth;
                    m.no_text = no_text;
                }
            }
            ShardMsg::SetFilter { conn, filter } => {
                if let Some(m) = members.get_mut(&conn) {
                    m.filter = filter;
                }
            }
            ShardMsg::Send { conn, msg, tag } => {
                let mut lagged: Vec<(ConnId, &'static str)> = Vec::new();
                let mut gone = Vec::new();
                if let Some(m) = members.get(&conn)
                    && !m.lagged
                    && !filtered(m, tag.as_deref(), &mut sampler)
                {
                    let frame = variant(m, &msg, level, &mut deflaters, &mut Vec::new());
                    match deliver(m, frame, &budget) {
                        Delivery::Sent => {}
                        Delivery::Behind(why) => lagged.push((conn, why)),
                        Delivery::Gone => gone.push(conn),
                    }
                }
                mark_lagged(&mut members, &lagged);
                mark_gone(&mut members, &gone);
            }
            ShardMsg::Broadcast { to, msg, tag } => {
                // Memoized across this whole broadcast, per window size, and
                // never built at all unless a connection here wants it.
                let mut deflated: Vec<(u8, Bytes)> = Vec::new();
                let mut recipients: Vec<(&ConnId, &Member)> = Vec::new();
                match &to {
                    Recipients::All => {
                        recipients.extend(members.iter().filter(|(_, m)| m.auth));
                    }
                    Recipients::AllText => {
                        recipients.extend(members.iter().filter(|(_, m)| m.auth && !m.no_text));
                    }
                    Recipients::Slot(key) => {
                        recipients.extend(
                            by_slot
                                .get(key)
                                .into_iter()
                                .flatten()
                                .filter_map(|c| members.get_key_value(c)),
                        );
                    }
                    Recipients::SlotText(key) => {
                        recipients.extend(
                            by_slot
                                .get(key)
                                .into_iter()
                                .flatten()
                                .filter_map(|c| members.get_key_value(c))
                                .filter(|(_, m)| !m.no_text),
                        );
                    }
                    Recipients::AllTextAbout(key) => {
                        recipients.extend(members.iter().filter(|(_, m)| {
                            m.auth && !m.no_text && (!m.scoped || m.slot == Some(*key))
                        }));
                    }
                    Recipients::AllTextFull => {
                        recipients.extend(
                            members
                                .iter()
                                .filter(|(_, m)| m.auth && !m.no_text && !m.scoped),
                        );
                    }
                    Recipients::SlotScopedText(key) => {
                        recipients.extend(
                            by_slot
                                .get(key)
                                .into_iter()
                                .flatten()
                                .filter_map(|c| members.get_key_value(c))
                                .filter(|(_, m)| !m.no_text && m.scoped),
                        );
                    }
                    Recipients::These(list) => {
                        recipients.extend(list.iter().filter_map(|c| members.get_key_value(c)));
                    }
                }

                let mut lagged: Vec<(ConnId, &'static str)> = Vec::new();
                let mut gone = Vec::new();
                for (conn, m) in recipients {
                    if m.lagged {
                        continue;
                    }
                    // **After the audience, before the frame.** A filtered
                    // recipient costs a rule test and nothing else: the shared
                    // buffer is still compressed once for everyone who takes
                    // it, which is the property that makes filtering per
                    // recipient affordable at all.
                    if filtered(m, tag.as_deref(), &mut sampler) {
                        continue;
                    }
                    let frame = variant(m, &msg, level, &mut deflaters, &mut deflated);
                    match deliver(m, frame, &budget) {
                        Delivery::Sent => {}
                        Delivery::Behind(why) => lagged.push((*conn, why)),
                        Delivery::Gone => gone.push(*conn),
                    }
                }
                mark_lagged(&mut members, &lagged);
                mark_gone(&mut members, &gone);
            }
            ShardMsg::Close { conn, reason } => {
                if let Some(m) = members.get(&conn) {
                    // An admin kick most often lands on a client that is
                    // already struggling, which is exactly when a queued close
                    // would be dropped and the kick would report success while
                    // the client stayed connected.
                    close_member(m, reason);
                }
            }
            ShardMsg::Desynced { conn } => match conn {
                Some(conn) => {
                    if let Some(m) = members.get_mut(&conn)
                        && !m.lagged
                    {
                        tracing::warn!(%conn, "closing a connection whose frame was dropped");
                        m.lagged = true;
                        close_member(m, DESYNCED);
                    }
                }
                // **Once per population, not once per dropped broadcast.**
                // A shard whose queue is full drops a broadcast per attempt,
                // and every one of them lands here, on the *unbounded* control
                // queue, which is selected ahead of frames. Without the guard
                // the shard spends a full `O(members)` sweep per drop, in
                // preference to draining the queue that overflowed, re-closing
                // connections that are already closing. A dev-cluster run
                // recorded 195,971 overflows and 31,330 of these sweeps against
                // a room that only ever held ~5,000 connections: the response
                // to congestion was competing with its own recovery.
                //
                // `swept` is cleared by `Add` and by nothing else, which is
                // exactly right: a sweep closed everyone who was here when it
                // ran, so the only thing that can make another one necessary is
                // somebody new arriving.
                None if swept => {}
                None => {
                    swept = true;
                    crate::metrics::record_shard_sweep();
                    if !members.is_empty() {
                        tracing::warn!(
                            shard = index,
                            connections = members.len(),
                            "closing every connection on a shard whose broadcast was dropped"
                        );
                    }
                    for m in members.values_mut() {
                        if m.lagged {
                            continue;
                        }
                        m.lagged = true;
                        close_member(m, DESYNCED);
                    }
                }
            },
        }
    }
    tracing::debug!(shard = index, "shard stopped");
}

/// Whether this recipient's filter drops this frame.
///
/// `None` for any of the three means deliver: an untagged frame is one no rule
/// can name (everything carrying progression, among others), a member with no
/// filter takes everything, and a connection with no slot yet is nobody's
/// filter to apply. All are the common case and cost one comparison.
fn filtered(
    member: &Member,
    tag: Option<&(pahoa_room::filter::Kind, Vec<String>)>,
    sampler: &mut pahoa_room::filter::Sampler,
) -> bool {
    let (Some(filter), Some((kind, labels)), Some(key)) = (&member.filter, tag, member.slot) else {
        return false;
    };
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    filter.drops(
        key,
        pahoa_room::filter::Direction::ToSlot,
        *kind,
        &labels,
        &mut || sampler.roll(),
    )
}

/// Pick the frame this connection wants, compressing lazily.
///
/// `deflated` memoizes across the recipients of one broadcast, so a shard with
/// 800 deflate connections compresses once rather than 800 times. That memo is
/// only sound because `server_no_context_takeover` makes the output a pure
/// function of `(payload, window bits)`: with context takeover every
/// connection's compressor would be at a different point in its own stream.
///
/// Keyed on the window size, because that is the other half of the input.
fn variant(
    member: &Member,
    msg: &Outgoing,
    level: u32,
    deflaters: &mut Vec<(u8, Deflater)>,
    deflated: &mut Vec<(u8, Bytes)>,
) -> Bytes {
    let Some(bits) = member.deflate else {
        return msg.plain();
    };
    if let Some((_, frame)) = deflated.iter().find(|(b, _)| *b == bits) {
        return frame.clone();
    }
    let deflater = match deflaters.iter().position(|(b, _)| *b == bits) {
        Some(index) => &mut deflaters[index].1,
        None => {
            deflaters.push((bits, Deflater::new(level, bits)));
            &mut deflaters.last_mut().expect("just pushed").1
        }
    };
    let frame = msg.deflated(deflater);
    deflated.push((bits, frame.clone()));
    frame
}

/// What happened to one frame.
///
/// The distinction between the last two is the whole point. Both end the
/// connection's participation, but only [`Delivery::Behind`] is a *judgment*
/// about the client, and only that one should be counted and announced as one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Sent,
    /// The client is not keeping up. **Carries which bound bit**, because
    /// "over its own share", "the room is out of budget" and "its writer's
    /// queue is full" have completely different fixes and used to be logged
    /// identically, which cost three wrong diagnoses in a row on a live room.
    Behind(&'static str),
    /// The writer task has already exited, so this connection is over: the
    /// peer hung up, or it was closed. Nothing is owed to it and nothing is
    /// wrong with it; the shard has simply not seen its `Remove` yet.
    Gone,
}

/// Queue a frame. Never awaits.
///
/// **Dropping the frame and carrying on is not an option**, which is the subtle
/// part. `send_new_items` advances a slot's `send_index` as it sends, so a
/// discarded `ReceivedItems` leaves the server believing a client holds items it
/// never received, and the client cannot tell. Closing instead is safe because
/// the protocol is resumable: `Connect` resends `checked_locations` in full and
/// replays the item queue from index zero, so a lagged client reconnects into
/// correct state. Only chat scrollback is lost, which any disconnect loses.
fn deliver(member: &Member, frame: Bytes, budget: &Budget) -> Delivery {
    let size = frame.len();
    if let Err(refused) = budget.reserve_reported(&member.budget, size) {
        // Logged at debug so a busy room does not pay for it, but the *reason*
        // travels up to the info line that says the connection was dropped.
        tracing::debug!(?refused, "refusing a frame");
        return Delivery::Behind(refused.as_text());
    }
    match member.tx.try_send(Outbound::Frame(frame)) {
        Ok(()) => {
            // Counted only once the frame is the writer's problem. A delivery
            // refused for lag or a closed writer never reached a socket and
            // must not read as though it had.
            crate::metrics::record_delivery(member.slot, size);
            Delivery::Sent
        }
        Err(e) => {
            // Hand the reservation back rather than leaking it, whichever of
            // the two this was.
            Budget::release(&member.budget, size);
            match e {
                mpsc::error::TrySendError::Full(_) => {
                    Delivery::Behind("its writer's queue is full")
                }
                mpsc::error::TrySendError::Closed(_) => Delivery::Gone,
            }
        }
    }
}

/// Stop sending to connections whose writer has already exited.
///
/// **This is not a lag disconnect and must not be reported as one.** Every
/// ordinary disconnect passes through here: the writer task drops `out_rx` the
/// moment the peer hangs up, and any broadcast between then and the actor's
/// `Remove` arriving finds a closed channel. Counting those made
/// `lag_disconnects` (documented as "should be zero in a healthy room") climb
/// once per disconnect, and put an `INFO` line accusing a client of being too
/// slow into the log for what was a clean goodbye. On a room with reconnect
/// churn that is the whole log.
///
/// The flag is reused because the effect on the shard is identical: send it
/// nothing further and wait for `Remove`. There is nothing to close: the
/// writer is what closed.
fn mark_gone(members: &mut HashMap<ConnId, Member>, gone: &[ConnId]) {
    for conn in gone {
        if let Some(m) = members.get_mut(conn)
            && !m.lagged
        {
            m.lagged = true;
            tracing::debug!(%conn, "writer already gone; awaiting removal");
        }
    }
}

/// Count and log a lag disconnect. Shared with the connection's writer, which
/// reaches the same verdict about a backlog it already holds.
pub(crate) fn announce_lagged(conn: ConnId, why: &'static str) {
    crate::metrics::record_lag_disconnect();
    tracing::info!(%conn, reason = why, "dropping a connection that cannot keep up");
}

/// Close out the connections that could not keep up.
fn mark_lagged(members: &mut HashMap<ConnId, Member>, lagged: &[(ConnId, &'static str)]) {
    for (conn, why) in lagged {
        if let Some(m) = members.get_mut(conn) {
            if m.lagged {
                continue;
            }
            m.lagged = true;
            announce_lagged(*conn, why);
            // Out of band, unconditionally. This connection is lagged, so its
            // writer is by definition behind: queuing the close would put it
            // after work that is not moving. See `force_close`.
            force_close(m, "too slow");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every test here that builds a `Budget` or reads a process-wide counter
    // takes `crate::budget::testing`'s lock. **One lock rather than one per
    // counter**: these tests share `SHARD_SWEEPS` *and* the budget's `QUEUED`,
    // and two locks would only invite taking them in different orders.
    use crate::budget::testing::{exclusive, exclusive_async};

    /// Fill a depth-1 shard inbox and keep pushing, so the broadcasts past the
    /// first are refused and each asks for a sweep.
    ///
    /// Every one of these lands before the shard gets a turn: this is a
    /// current-thread runtime, so the shard task cannot be scheduled until the
    /// caller awaits.
    fn flood(shards: &Shards) {
        for _ in 0..64 {
            shards.broadcast(Recipients::All, crate::ws::Outgoing::text(b"x"), None);
        }
    }

    fn member_channels() -> (
        mpsc::Sender<Outbound>,
        mpsc::Receiver<Outbound>,
        CloseSignal,
        mpsc::Receiver<&'static str>,
    ) {
        // Deep enough that a second queued close would fit, so a repeat sweep
        // would be visible rather than silently dropped.
        let (tx, rx) = mpsc::channel(16);
        let (close_tx, close_rx) = mpsc::channel(1);
        (tx, rx, close_tx, close_rx)
    }

    fn closes(
        out: &mut mpsc::Receiver<Outbound>,
        close: &mut mpsc::Receiver<&'static str>,
    ) -> usize {
        let mut n = 0;
        while let Ok(msg) = out.try_recv() {
            if matches!(msg, Outbound::Close(_)) {
                n += 1;
            }
        }
        while close.try_recv().is_ok() {
            n += 1;
        }
        n
    }

    /// **One sweep per population, not one per dropped broadcast.**
    ///
    /// A shard whose inbox is full refuses every broadcast that follows, and
    /// each refusal asks it to close everyone it owns. But the first sweep
    /// already did that, so the rest are pure cost, and expensive cost: they
    /// arrive on the *unbounded* control queue, which `run_shard` selects ahead
    /// of frames, so the shard spends an `O(members)` walk per drop in
    /// preference to draining the queue that overflowed, re-closing connections
    /// that are already closing.
    ///
    /// Measured on the dev cluster as 195,971 overflows and 31,330 sweeps
    /// against a room that only ever held ~5,000 connections: the response to
    /// congestion was competing with its own recovery.
    #[tokio::test]
    async fn a_shard_sweeps_once_however_many_broadcasts_it_drops() {
        let _guard = exclusive_async().await;
        let budget = Budget::new(1 << 20, 1 << 16);
        let conn = ConnId(0);
        let (tx, mut out_rx, close_tx, mut close_rx) = member_channels();

        let shards = Shards::spawn(1, 1, 0, budget);
        let sweeps = crate::metrics::shard_sweeps();
        let overflows = crate::metrics::shard_overflow();

        shards.tell(
            conn,
            ShardMsg::Add {
                conn,
                tx,
                close: close_tx,
                deflate: None,
                budget: ConnHandle::default(),
                scoped: false,
            },
        );
        flood(&shards);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert!(
            crate::metrics::shard_overflow() - overflows > 1,
            "the flood should have been refused many times over"
        );
        assert_eq!(
            crate::metrics::shard_sweeps() - sweeps,
            1,
            "every dropped broadcast walked the whole membership again"
        );
        assert_eq!(
            closes(&mut out_rx, &mut close_rx),
            1,
            "a connection was closed more than once for the same desync"
        );
    }

    /// ...and the debounce stands down for anyone the sweep never saw.
    ///
    /// This is the half that makes it safe. A guard that latched would leave a
    /// connection that arrived after the sweep still receiving frames the shard
    /// had already given up on: silently out of sync, which is the exact state
    /// the sweep exists to prevent. `Add` is what clears it, and `Add` is the
    /// only thing that can.
    #[tokio::test]
    async fn a_connection_that_arrives_after_a_sweep_is_still_closed_by_the_next() {
        let _guard = exclusive_async().await;
        let budget = Budget::new(1 << 20, 1 << 16);
        let shards = Shards::spawn(1, 1, 0, budget);
        let sweeps = crate::metrics::shard_sweeps();

        let first = ConnId(0);
        let (tx, _out_rx, close_tx, _close_rx) = member_channels();
        shards.tell(
            first,
            ShardMsg::Add {
                conn: first,
                tx,
                close: close_tx,
                deflate: None,
                budget: ConnHandle::default(),
                scoped: false,
            },
        );
        flood(&shards);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(crate::metrics::shard_sweeps() - sweeps, 1);

        // A reconnect, which is exactly what an overflow provokes: the shed
        // connections all come back at once.
        let second = ConnId(1);
        let (tx, mut out_rx, close_tx, mut close_rx) = member_channels();
        shards.tell(
            second,
            ShardMsg::Add {
                conn: second,
                tx,
                close: close_tx,
                deflate: None,
                budget: ConnHandle::default(),
                scoped: false,
            },
        );
        flood(&shards);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert_eq!(
            crate::metrics::shard_sweeps() - sweeps,
            2,
            "the debounce latched, so a connection the first sweep never saw \
             kept a frame it should have been closed for"
        );
        assert_eq!(
            closes(&mut out_rx, &mut close_rx),
            1,
            "the connection that arrived after the first sweep was not closed"
        );
    }

    /// A member whose outbound queue is already full, which is the state every
    /// interesting case here starts from.
    fn wedged() -> (
        Member,
        mpsc::Receiver<&'static str>,
        mpsc::Receiver<Outbound>,
    ) {
        let (tx, held) = mpsc::channel(1);
        // Fill it, so any `try_send(Outbound::Close)` must fail.
        tx.try_send(Outbound::Frame(Bytes::from_static(b"x")))
            .expect("first send fits");
        let (close_tx, close_rx) = mpsc::channel(1);
        let member = Member {
            tx: tx.clone(),
            close: close_tx,
            auth: true,
            no_text: false,
            slot: Some((0, 1)),
            deflate: None,
            budget: ConnHandle::default(),
            lagged: false,
            filter: None,
            scoped: false,
        };
        // `held` is *returned*, not merely bound: a receiver dropped here would
        // close the channel, and `try_send` would then fail for the wrong
        // reason entirely: "this connection is gone" rather than "this
        // connection is behind". Those are the two cases these tests exist to
        // tell apart.
        (member, close_rx, held)
    }

    /// **A `Remove` that does not arrive strands the budget forever.**
    ///
    /// Seen on a live dev room: `pahoa_outbound_queued_bytes` sat at 7,288,655
    /// constant *to the byte* for over half an hour, across two complete load
    /// runs, through stretches where one client was connected, and while 19 MB
    /// of traffic flowed. It arrived in steps, during a run that
    /// lag-disconnected 165 of 200 connections, which is exactly when a
    /// shard's mailbox is under enough pressure to refuse one.
    ///
    /// The same shape as the `fetch_sub` wrap from the other side: a budget
    /// that walks down until the room refuses every reservation while holding
    /// no memory at all, on a pod that looks perfectly healthy.
    #[tokio::test]
    async fn a_removal_that_cannot_be_delivered_does_not_strand_the_budget() {
        let _guard = exclusive_async().await;
        let budget = Budget::new(1 << 20, 1 << 16);
        let conn = ConnId(0);
        let handle = ConnHandle::default();
        let (tx, _held) = mpsc::channel(4);
        let (close_tx, _close_rx) = mpsc::channel(1);

        // One shard with a one-deep frame queue, which is a shard under
        // pressure.
        let shards = Shards::spawn(1, 1, 0, budget.clone());
        let before = crate::budget::queued_bytes();

        shards.tell(
            conn,
            ShardMsg::Add {
                conn,
                tx,
                close: close_tx,
                deflate: None,
                budget: ConnHandle::clone(&handle),
                scoped: false,
            },
        );
        assert!(
            budget.reserve(&handle, 4096),
            "the connection queues a frame"
        );
        assert_eq!(crate::budget::queued_bytes(), before + 4096);

        // **Everything from here to the `await` runs without the shard getting
        // a turn**, which is what makes the frame queue reliably full rather
        // than a race: this is a current-thread runtime, so the shard task
        // cannot be scheduled until this one yields.
        for _ in 0..64 {
            shards.tell(
                conn,
                ShardMsg::Send {
                    conn,
                    msg: crate::ws::Outgoing::text(b"x"),
                    tag: None,
                },
            );
        }
        // The removal that hands those bytes back, asked for at the worst
        // moment, which is the moment it is always asked for, because a mass
        // lag-disconnect is what fills the queue in the first place.
        shards.tell(conn, ShardMsg::Remove { conn });

        // Give anything asynchronous a chance to happen before judging.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert_eq!(
            crate::budget::queued_bytes(),
            before,
            "the removal was refused and its reservation is stranded for the \
             life of the process"
        );
    }

    /// **A frame the shard could not accept closes whoever it was for.**
    ///
    /// Carrying on is not an option and never was: the room advances a slot's
    /// send index as it sends, so a discarded `ReceivedItems` leaves the room
    /// believing that slot holds items it never received, and the client has no
    /// way to notice. It would play a different game until it happened to
    /// reconnect. Closing is safe where dropping is not, because `Connect`
    /// resends `checked_locations` in full and replays the item queue from
    /// zero. See `budget.rs`.
    ///
    /// Before this, the frame was discarded and nothing else happened at all.
    #[tokio::test]
    async fn a_frame_the_shard_cannot_accept_closes_the_connection_it_was_for() {
        let _guard = exclusive_async().await;
        let budget = Budget::new(1 << 20, 1 << 16);
        let conn = ConnId(0);
        let (tx, mut held) = mpsc::channel(4);
        let (close_tx, mut close_rx) = mpsc::channel(1);

        let shards = Shards::spawn(1, 1, 0, budget);
        let before = crate::metrics::shard_overflow();

        shards.tell(
            conn,
            ShardMsg::Add {
                conn,
                tx,
                close: close_tx,
                deflate: None,
                budget: ConnHandle::default(),
                scoped: false,
            },
        );

        // Current-thread runtime, so the shard gets no turn until the await
        // below: every one of these lands while its inbox stays full.
        for _ in 0..64 {
            shards.tell(
                conn,
                ShardMsg::Send {
                    conn,
                    msg: crate::ws::Outgoing::text(b"an item delivery"),
                    tag: None,
                },
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert!(
            crate::metrics::shard_overflow() > before,
            "the shard's inbox should have refused something"
        );

        // The close reaches the connection by one route or the other: queued
        // ahead of whatever it still holds, or out of band if that is full.
        let mut closed = close_rx.try_recv().is_ok();
        while let Ok(out) = held.try_recv() {
            if matches!(out, Outbound::Close(_)) {
                closed = true;
            }
        }
        assert!(
            closed,
            "a connection that lost a frame was left connected and silently \
             out of sync"
        );
    }

    /// The bug in one assertion.
    ///
    /// A lagged connection's close must not be queued, because the queue is
    /// either full or, more often, accepting work its writer will never get
    /// through. Either way the client is never told, and the room forgets a
    /// socket that stays open.
    #[test]
    fn marking_a_connection_lagged_closes_it_out_of_band() {
        let (member, mut close_rx, _out_rx) = wedged();
        let mut members = HashMap::from([(ConnId(1), member)]);

        mark_lagged(&mut members, &[(ConnId(1), "test")]);

        assert_eq!(
            close_rx.try_recv(),
            Ok("too slow"),
            "a lagged connection was not closed out of band, so the client is \
             never told and its socket stays open"
        );
        assert!(members[&ConnId(1)].lagged);
    }

    /// **The subtle half, and the one the cluster actually hit.**
    ///
    /// The queue here has plenty of room, so a queued close would be accepted,
    /// and would then wait behind frames whose `write_all` is blocked against a
    /// peer that stopped reading. Accepting is not delivering. A lagged
    /// connection must therefore skip the queue *even when the queue looks
    /// healthy*, which is exactly what a naive reading of "the queue was full"
    /// would get wrong.
    #[test]
    fn a_lagged_close_skips_the_queue_even_when_the_queue_has_room() {
        let (close_tx, mut close_rx) = mpsc::channel(1);
        let (tx, mut rx) = mpsc::channel(64);
        let member = Member {
            tx,
            close: close_tx,
            auth: true,
            no_text: false,
            slot: Some((0, 1)),
            deflate: None,
            budget: ConnHandle::default(),
            lagged: false,
            filter: None,
            scoped: false,
        };
        let mut members = HashMap::from([(ConnId(1), member)]);

        mark_lagged(&mut members, &[(ConnId(1), "test")]);

        assert_eq!(
            close_rx.try_recv(),
            Ok("too slow"),
            "the close was queued instead of forced; a wedged writer will never \
             reach it and the client stays connected to a room that forgot it"
        );
        assert!(
            rx.try_recv().is_err(),
            "nothing should have been queued for a connection that is not draining"
        );
    }

    /// **An ordinary goodbye is not a lag disconnect.**
    ///
    /// The writer task drops `out_rx` the moment its peer hangs up, so any
    /// broadcast between then and the actor's `Remove` finds a closed channel.
    /// Reading that as "this client cannot keep up" accused every departing
    /// player of being too slow: on the dev cluster a room with reconnect churn
    /// logged one such line per disconnect and drove `lag_disconnects`, which
    /// the metric's own help text says should be zero in a healthy room,
    /// straight up, hiding the real congestion it exists to report.
    #[test]
    fn a_closed_writer_is_not_a_lagging_client() {
        let _guard = exclusive();
        let (close_tx, mut close_rx) = mpsc::channel(1);
        let (tx, rx) = mpsc::channel(64);
        drop(rx); // The writer task has exited; this is every clean disconnect.
        let member = Member {
            tx,
            close: close_tx,
            auth: true,
            no_text: false,
            slot: Some((0, 1)),
            deflate: None,
            budget: ConnHandle::default(),
            lagged: false,
            filter: None,
            scoped: false,
        };
        let budget = Budget::new(1 << 20, 1 << 16);

        assert_eq!(
            deliver(&member, Bytes::from_static(b"hello"), &budget),
            Delivery::Gone,
            "a closed queue is a finished connection, not a slow one"
        );
        // The reservation handback is asserted in `budget`'s own tests, which
        // serialize against the process-wide counters this one must not touch.

        let mut members = HashMap::from([(ConnId(1), member)]);
        mark_gone(&mut members, &[ConnId(1)]);

        assert!(
            members[&ConnId(1)].lagged,
            "the shard must stop sending to it and wait for its removal"
        );
        assert!(
            close_rx.try_recv().is_err(),
            "there is nothing to close: the writer is what closed"
        );
    }

    /// The other half of the distinction: a *full* queue really is a client
    /// that is not keeping up, and must still be treated as one.
    #[test]
    fn a_full_writer_queue_is_still_a_lagging_client() {
        let _guard = exclusive();
        let (member, _close_rx, _tx) = wedged();
        let budget = Budget::new(1 << 20, 1 << 16);

        assert_eq!(
            deliver(&member, Bytes::from_static(b"hello"), &budget),
            Delivery::Behind("its writer's queue is full"),
            "a full queue is the case the lag policy exists for"
        );
    }

    /// Twice is not twice as closed, and the second attempt must not panic or
    /// wedge on a full signal channel.
    #[test]
    fn a_second_lag_mark_is_harmless() {
        let (member, mut close_rx, _out_rx) = wedged();
        let mut members = HashMap::from([(ConnId(1), member)]);

        mark_lagged(&mut members, &[(ConnId(1), "test")]);
        mark_lagged(&mut members, &[(ConnId(1), "test")]);

        assert_eq!(close_rx.try_recv(), Ok("too slow"));
        // One signal is enough; the capacity-1 channel drops the duplicate.
        assert!(close_rx.try_recv().is_err());
    }

    /// A kick prefers the ordered path, so that the explanation the room just
    /// queued for the player still reaches them.
    #[test]
    fn a_kick_uses_the_queue_when_it_has_room() {
        let (close_tx, mut close_rx) = mpsc::channel(1);
        let (tx, mut rx) = mpsc::channel(4);
        let member = Member {
            tx,
            close: close_tx,
            auth: true,
            no_text: false,
            slot: Some((0, 1)),
            deflate: None,
            budget: ConnHandle::default(),
            lagged: false,
            filter: None,
            scoped: false,
        };

        close_member(&member, "kicked");

        assert!(
            matches!(rx.try_recv(), Ok(Outbound::Close("kicked"))),
            "an ordered close should travel with the frames it must follow"
        );
        assert!(
            close_rx.try_recv().is_err(),
            "the out-of-band path is a fallback, not the default"
        );
    }

    /// ...but falls back when it cannot, rather than reporting a disconnect it
    /// did not perform.
    #[test]
    fn a_kick_falls_back_out_of_band_when_the_queue_is_full() {
        let (member, mut close_rx, _out_rx) = wedged();

        close_member(&member, "kicked");

        assert_eq!(close_rx.try_recv(), Ok("kicked"));
    }

    /// The log has to name which bound bit, because three of them share one
    /// message and have different fixes.
    #[test]
    fn a_refusal_says_which_bound_it_hit() {
        let _guard = exclusive();
        // Small enough that a second share is past three quarters of the room.
        let budget = Budget::new(2048, 1024);
        let conn = ConnHandle::default();
        assert!(budget.reserve(&conn, 1024));
        let why = budget.reserve_reported(&conn, 1024).unwrap_err();
        assert_eq!(
            why.as_text(),
            "over its own share while the room is short of outbound budget"
        );

        let tight = Budget::new(512, 1 << 20);
        let other = ConnHandle::default();
        let why = tight.reserve_reported(&other, 4096).unwrap_err();
        assert_eq!(why.as_text(), "the room is out of outbound budget");
    }
}
