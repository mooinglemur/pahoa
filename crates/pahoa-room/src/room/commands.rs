//! The `!` command processor.
//!
//! Ports `MultiServer.CommandProcessor` and its `ClientMessageProcessor`
//! subclass (`MultiServer.py:1325-1836`). Two things about the shape are worth
//! knowing before reading the handlers:
//!
//! - **Every `Say` is chat first and a command second.** The reference
//!   broadcasts the raw line to the room *before* looking at whether it starts
//!   with `!`, so `!hint Lamp` appears in chat exactly as typed. The single
//!   exception is `!admin`, which is suppressed so a password never reaches the
//!   room (`MultiServer.py:1420-1424`).
//! - **Arguments are parsed two different ways.** Most commands get
//!   shell-style word splitting; the ones marked `@mark_raw` in the reference
//!   get the entire remainder of the line, unsplit and unquoted, because item
//!   and location names contain spaces, quotes and apostrophes.
//!
//! Command *output* goes only to the caller, as `PrintJSON` with type
//! `CommandResult`, and is dropped entirely for `NoText` clients
//! (`MultiServer.py:456-460`).

use super::*;
use crate::fuzzy;
use std::cell::RefCell;

/// Who issued a `!` command, and so where its private replies go.
#[derive(Clone, Copy)]
pub(super) enum Caller<'a> {
    Conn(ConnId),
    /// A slot speaking through the admin API, with no connection. Bound by
    /// everything a player is; only the replies differ.
    Slot {
        key: SlotKey,
        replies: &'a RefCell<Vec<String>>,
    },
}

/// How a cheated item is announced to the room.
///
/// **The reference announces the same event two different ways depending on who
/// asked, and the difference is on the wire.** `!getitem` sends a typed
/// `ItemCheat` carrying the `NetworkItem` and the receiving slot
/// (`MultiServer.py:1679-1681`), while `/send` and `/send_multiple` call
/// `broadcast_text_all` with no additional arguments at all
/// (`MultiServer.py:2389-2392`): a bare `PrintJSON` with a `text` part and
/// nothing else: no `type`, no `receiving`, no `item`.
///
/// That looks like an oversight upstream and may well be one, but a client
/// keying off `type == "ItemCheat"` behaves differently between the two, so
/// "improving" the console path would be a protocol difference no client asked
/// for. Matching upstream is the contract; the shapes are kept apart here
/// rather than at the call sites so the distinction is visible in one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CheatAnnounce {
    /// `!getitem`: typed, carrying the item.
    Typed,
    /// `/send`, `/send_multiple` and the admin API's equivalents: plain text.
    Plain,
}

/// Lines one command may print before it gives up and asks for a filter.
///
/// A deliberate divergence: `!missing` on a fresh 2000-location slot would
/// otherwise emit 2000 `PrintJSON` packets, and the reference has no cap at
/// all. Bounded output is worth a truncation notice at this scale.
const MAX_LIST_LINES: usize = 500;

/// Name, argument spec, and help text: the listing `!help` prints.
///
/// The reference generates this by reflecting over each handler's signature
/// (`MultiServer.py:1359-1381`); reproducing the format by hand keeps the
/// output familiar without dragging a macro in for one string.
const HELP: &[(&str, &str, &str)] = &[
    ("help", "", "Returns the help listing"),
    ("license", "", "Returns the licensing information"),
    (
        "options",
        "",
        "List all current options. Warning: lists password.",
    ),
    (
        "admin",
        "[command] ",
        "Allow remote administration of the multiworld server\n    \
         Usage: \"!admin login <password>\" in order to log in to the remote interface.",
    ),
    (
        "players",
        "",
        "Get information about connected and missing players.",
    ),
    (
        "status",
        "[tag] ",
        "Get status information about your team.\n    \
         Optionally mention a Tag name and get information on who has that Tag.\n    \
         For example: DeathLink or EnergyLink.",
    ),
    (
        "release",
        "",
        "Sends remaining items in your world to their recipients.",
    ),
    ("collect", "", "Send your remaining items to yourself"),
    ("countdown", "seconds=10 ", "Start a countdown in seconds"),
    (
        "remaining",
        "",
        "List remaining items in your game, but not their location or recipient",
    ),
    (
        "missing",
        "[filter_text] ",
        "List all missing location checks from the server's perspective.\n    \
         Can be given text, which will be used as filter.",
    ),
    (
        "checked",
        "[filter_text] ",
        "List all done location checks from the server's perspective.\n    \
         Can be given text, which will be used as filter.",
    ),
    (
        "alias",
        "[alias_name] ",
        "Set your alias to the passed name.",
    ),
    (
        "getitem",
        "item_name ",
        "Cheat in an item, if it is enabled on this server",
    ),
    (
        "hint",
        "[item_name] ",
        "Use !hint {item_name},\n    \
         for example !hint Lamp to get a spoiler peek for that item.\n    \
         If hint costs are on, this will only give you one new result,\n    \
         you can rerun the command to get more in that case.",
    ),
    (
        "hint_location",
        "[location] ",
        "Use !hint_location {location_name},\n    \
         for example !hint_location atomic-bomb to get a spoiler peek for that location.",
    ),
];

/// Commands that take the raw remainder of the line as their one argument.
///
/// `@mark_raw` in the reference. Everything else has its arguments split into
/// words (`MultiServer.py:1346-1353`).
fn takes_raw_argument(name: &str) -> bool {
    matches!(
        name,
        "admin" | "missing" | "checked" | "alias" | "getitem" | "hint" | "hint_location"
    )
}

impl Room {
    // --- entry point -----------------------------------------------------

    pub(super) fn handle_say(&mut self, conn: ConnId, args: cmd::Say, out: &mut dyn EffectSink) {
        // One guard, three ways to fail it: absent, not a string, or not
        // printable (`MultiServer.py:2176-2180`).
        let Some(text) = args.text.as_ok().filter(|t| is_printable(t)) else {
            self.bad_arguments(conn, "Say", "Say".into(), out);
            return;
        };
        let text = text.clone();
        self.process_message(Caller::Conn(conn), &text, out);
    }

    /// A `Say` from a slot with no connection behind it, returning the private
    /// replies a client would have been sent, one entry per line.
    ///
    /// `!admin` must have been refused already: a session belongs to a
    /// connection.
    pub(super) fn say_as(
        &mut self,
        key: SlotKey,
        text: &str,
        out: &mut dyn EffectSink,
    ) -> Vec<String> {
        let replies = RefCell::default();
        let caller = Caller::Slot {
            key,
            replies: &replies,
        };
        self.process_message(caller, text, out);
        replies.into_inner()
    }

    /// `ClientMessageProcessor.__call__`: broadcast, then dispatch.
    fn process_message(&mut self, caller: Caller<'_>, raw: &str, out: &mut dyn EffectSink) {
        let Some(key) = self.slot_of(caller) else {
            return;
        };

        let name = command_name(raw);

        // `!admin` is echoed by its own handler, with the password masked. The
        // reference tests only the prefix, so there ` !admin login pw` and
        // `"!admin" login pw` are broadcast in clear and then dispatched.
        if !raw.starts_with("!admin") && name.as_deref() != Some("admin") {
            self.broadcast_chat(key, raw, raw, out);
        }

        let Some(name) = name else {
            // Plain chat. The reference's `default` for a client is a no-op:
            // the line was already broadcast above.
            return;
        };

        if takes_raw_argument(&name) {
            // `raw.split(maxsplit=1)[1]`: leading whitespace is dropped on both
            // sides of the command word, and the rest is verbatim. `cmd_admin`
            // masks by prefix, so a stray space here would defeat it.
            let argument = raw
                .trim_start()
                .split_once(char::is_whitespace)
                .map_or("", |(_, rest)| rest.trim_start());
            self.run_raw_command(caller, &name, argument, out);
        } else {
            let words: Vec<String> = shell_split(raw).into_iter().skip(1).collect();
            self.run_word_command(caller, &name, &words, out);
        }
    }

    fn run_word_command(
        &mut self,
        caller: Caller<'_>,
        name: &str,
        args: &[String],
        out: &mut dyn EffectSink,
    ) {
        let first = args.first().map(String::as_str).unwrap_or("");
        match name {
            "help" => self.cmd_help(caller, out),
            "license" => self.cmd_license(caller, out),
            "options" => self.cmd_options(caller, out),
            "players" => self.cmd_players(caller, out),
            "status" => self.cmd_status(caller, first, out),
            "release" => self.cmd_release(caller, out),
            "collect" => self.cmd_collect(caller, out),
            "countdown" => self.cmd_countdown(caller, first, out),
            "remaining" => self.cmd_remaining(caller, out),
            _ => self.unknown_command(caller, name, out),
        }
    }

    fn run_raw_command(
        &mut self,
        caller: Caller<'_>,
        name: &str,
        argument: &str,
        out: &mut dyn EffectSink,
    ) {
        match name {
            "admin" => self.cmd_admin(caller, argument, out),
            "missing" => self.cmd_location_list(caller, argument, true, out),
            "checked" => self.cmd_location_list(caller, argument, false, out),
            "alias" => self.cmd_alias(caller, argument, out),
            "getitem" => self.cmd_getitem(caller, argument, out),
            "hint" => self.cmd_hint(caller, argument, false, out),
            "hint_location" => self.cmd_hint(caller, argument, true, out),
            _ => self.unknown_command(caller, name, out),
        }
    }

    fn unknown_command(&self, caller: Caller<'_>, name: &str, out: &mut dyn EffectSink) {
        let known: Vec<&str> = HELP.iter().map(|(c, _, _)| *c).collect();
        self.notify(
            caller,
            format!(
                "Could not find command {name}. Known commands: {}",
                known.join(", ")
            ),
            out,
        );
    }

    // --- output ----------------------------------------------------------

    /// `notify_client`: one line, to the caller only, skipped for `NoText`.
    ///
    /// Logged, and [`Room::notify_multiple`] deliberately is not, which is the
    /// reference's split too (`MultiServer.py:460` against `:463-468`, where
    /// `notify_client_multiple` has no logging line). It reads as an oversight
    /// and is not one: `!missing` on a fresh slot answers with hundreds of
    /// lines, and an operator watching a room does not want each of them.
    pub(super) fn notify(&self, caller: Caller<'_>, text: String, out: &mut dyn EffectSink) {
        if self.hears_replies(caller)
            && let Some(key) = self.slot_of(caller)
        {
            tracing::info!(
                slot = key.1,
                team = key.0,
                player = %self.slot_alias(key),
                %text,
                "notice"
            );
        }
        self.notify_multiple(caller, vec![text], out);
    }

    /// `notify_client_multiple`: several lines in one batch, so a long listing
    /// is one frame rather than hundreds.
    pub(super) fn notify_multiple(
        &self,
        caller: Caller<'_>,
        texts: Vec<String>,
        out: &mut dyn EffectSink,
    ) {
        self.notify_typed(caller, texts, PrintJsonType::CommandResult, out);
    }

    /// As [`Room::notify_multiple`], for the `/` command set.
    ///
    /// Its replies carry `AdminCommandResult` rather than `CommandResult`,
    /// because the two processors have different `output` methods in the
    /// reference (`MultiServer.py:1432` against `:2227-2230`). Clients render
    /// them differently, so the distinction is visible rather than cosmetic,
    /// and `!admin`'s *own* replies, the login and usage lines, stay
    /// `CommandResult`: they come from the client-side processor.
    ///
    /// **Not logged, and this is the one place pahoa is quieter than the
    /// reference on purpose.** `ServerCommandProcessor.output` goes through
    /// `notify_client`, so the reference logs every `/` reply. One of those
    /// replies is `/options`, which prints the real `server_password`: safe to
    /// show the administrator who just typed it, and not safe to write into a
    /// log that gets shipped and indexed. The administrative *action* is
    /// already on the record either way: `cmd_admin` masks and broadcasts the
    /// command before running it, and that broadcast is logged as chat.
    pub(super) fn notify_admin(&self, conn: ConnId, texts: Vec<String>, out: &mut dyn EffectSink) {
        let caller = Caller::Conn(conn);
        self.notify_typed(caller, texts, PrintJsonType::AdminCommandResult, out);
    }

    fn hears_replies(&self, caller: Caller<'_>) -> bool {
        match caller {
            Caller::Conn(conn) => self
                .clients
                .get(&conn)
                .is_some_and(|c| c.auth && !c.no_text),
            Caller::Slot { .. } => true,
        }
    }

    fn notify_typed(
        &self,
        caller: Caller<'_>,
        texts: Vec<String>,
        print_type: PrintJsonType,
        out: &mut dyn EffectSink,
    ) {
        if !self.hears_replies(caller) || texts.is_empty() {
            return;
        }
        let conn = match caller {
            Caller::Conn(conn) => conn,
            Caller::Slot { replies, .. } => {
                replies
                    .borrow_mut()
                    .extend(texts.iter().flat_map(|t| t.lines()).map(str::to_string));
                return;
            }
        };
        let msgs: Vec<ServerPacket> = texts
            .into_iter()
            .map(|text| {
                ServerPacket::PrintJSON(PrintJson {
                    data: vec![JsonMessagePart::text(text)],
                    print_type: Some(print_type),
                    ..Default::default()
                })
            })
            .collect();
        out.send(conn, &msgs);
    }

    /// The chat line every `Say` produces, whether or not it is a command.
    fn broadcast_chat(&self, key: SlotKey, display: &str, message: &str, out: &mut dyn EffectSink) {
        let text = format!("{}: {display}", self.slot_alias(key));
        // Logged and journaled from `text`, which is built from `display`.
        // That matters for `!admin`: its caller masks the password *before*
        // calling here and passes the masked form, so what reaches the log and
        // the history is what reached the room. Anything that recorded the
        // pre-masked line would undo the masking, into a file that outlives
        // the room, in the journal's case, which is the worst place for a
        // password to reappear.
        tracing::info!(slot = key.1, team = key.0, %text, "chat");
        out.journal_event(crate::effect::JournalEvent::chat(self.clock, key, &text));
        out.broadcast(
            Recipients::AllText,
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::Chat),
                team: Some(key.0),
                slot: Some(key.1),
                message: Some(message.to_string()),
                ..Default::default()
            })],
        );
    }

    /// An announcement *from the server*, as the reference sends one
    /// (`MultiServer.py:2233`).
    ///
    /// Two things distinguish this from a `CommandResult`, and both matter to
    /// somebody reading the room:
    ///
    /// - **`ServerChat`, not `CommandResult`.** Upstream, `CommandResult` is the
    ///   reply to *your own* command, so a client that colors or channels server
    ///   messages will not treat a `CommandResult` as one.
    /// - **The `[Server]: ` prefix**, without which an announcement arrives as
    ///   bare unattributed text and is indistinguishable from a player having
    ///   typed it.
    ///
    /// The prefix is applied *here* rather than left to callers on purpose. The
    /// admin API is public and has more than one caller (a token holder with
    /// `curl` is one) so a caller that forgot it would produce a message that
    /// **impersonates a player**. That is a trust property of the room rather
    /// than a formatting preference, so it belongs on the side that cannot be
    /// bypassed.
    ///
    /// The unprefixed original travels in `message`, as upstream does, so a
    /// client may render either.
    pub(crate) fn broadcast_server_chat(&self, text: &str, out: &mut dyn EffectSink) {
        tracing::info!(%text, "server announcement");
        let line = format!("[Server]: {text}");
        out.journal_event(crate::effect::JournalEvent::server_chat(self.clock, &line));
        out.broadcast(
            Recipients::AllText,
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(line)],
                print_type: Some(PrintJsonType::ServerChat),
                message: Some(text.to_string()),
                ..Default::default()
            })],
        );
    }

    /// A room-wide `CommandResult`, for the commands that answer everybody.
    pub(crate) fn broadcast_result(&self, text: String, out: &mut dyn EffectSink) {
        tracing::info!(%text, "notice");
        out.broadcast(
            Recipients::AllText,
            &[ServerPacket::PrintJSON(PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::CommandResult),
                ..Default::default()
            })],
        );
    }

    // --- informational ---------------------------------------------------

    fn cmd_help(&self, caller: Caller<'_>, out: &mut dyn EffectSink) {
        let mut s = String::new();
        for (command, args, doc) in HELP {
            s.push_str(&format!("!{command} {args}\n    {doc}\n"));
        }
        self.notify(caller, s, out);
    }

    fn cmd_license(&self, caller: Caller<'_>, out: &mut dyn EffectSink) {
        self.notify(caller, LICENSE.to_string(), out);
    }

    /// The reference masks the server password with 4-16 random asterisks so
    /// its *length* does not leak either (`MultiServer.py:1410-1417`). The
    /// count comes from the room's PRNG rather than a fresh one, which means
    /// it is reproducible for a seed: the point is only that it is not the
    /// real length.
    fn cmd_options(&mut self, caller: Caller<'_>, out: &mut dyn EffectSink) {
        let masked = {
            let n = 4 + self.rng.randbelow(13) as usize;
            "*".repeat(n)
        };
        let o = &self.options;
        let texts = vec![
            "Current options:".to_string(),
            format!("Option hint_cost is set to {}", o.hint_cost),
            format!(
                "Option location_check_points is set to {}",
                o.location_check_points
            ),
            format!("Option server_password is set to {masked}"),
            format!("Option password is set to {}", opt_str(&o.password)),
            format!("Option release_mode is set to {}", o.release_mode.as_text()),
            format!(
                "Option remaining_mode is set to {}",
                o.remaining_mode.as_text()
            ),
            format!("Option collect_mode is set to {}", o.collect_mode.as_text()),
            format!(
                "Option countdown_mode is set to {}",
                o.countdown_mode.as_text()
            ),
            format!("Option item_cheat is set to {}", py_bool(o.item_cheat)),
            format!("Option compatibility is set to {}", o.compatibility),
        ];
        self.notify_multiple(caller, texts, out);
    }

    /// `get_players_string` (`MultiServer.py:1855-1873`).
    ///
    /// Broadcast to the room when the seed is small enough for that to be
    /// polite, private otherwise: the reference's own concession to scale.
    fn cmd_players(&self, caller: Caller<'_>, out: &mut dyn EffectSink) {
        let text = self.players_string();
        if self.data.slot_info.len() < 10 {
            // Nothing to receive the broadcast on, so it is a reply as well.
            if matches!(caller, Caller::Slot { .. }) {
                self.notify_multiple(caller, vec![text.clone()], out);
            }
            self.broadcast_result(text, out);
        } else {
            self.notify(caller, text, out);
        }
    }

    fn players_string(&self) -> String {
        let connected: HashSet<SlotKey> = self
            .clients
            .values()
            .filter(|c| c.auth)
            .map(|c| (c.team, c.slot))
            .collect();

        let mut text = String::new();
        let mut total = 0;
        let mut current_team: i64 = -1;
        // `sorted(ctx.player_names.keys())` is a (team, slot) walk, and the
        // team header exists because it can change part way through. `teams()`
        // outside a `slot_info` BTreeMap walk is the same ordering.
        for (team, (slot, info)) in self
            .data
            .teams()
            .flat_map(|team| self.data.slot_info.iter().map(move |s| (team, s)))
        {
            if info.slot_type != SlotType::Player {
                continue;
            }
            total += 1;
            let key = (team, *slot);
            if current_team != key.0 as i64 {
                text.push_str(&format!(":: Team #{}: ", key.0 + 1));
                current_team = key.0 as i64;
            }
            // Aliases are deliberately absent here: this is a roll call of seed
            // names, which is what a player needs to type into `!hint`.
            if connected.contains(&key) {
                text.push_str(&format!("{} ", self.slot_name(key)));
            } else {
                text.push_str(&format!("({}) ", self.slot_name(key)));
            }
        }
        // Python drops the trailing space with `text[:-1]`, which on an empty
        // string is still empty.
        let trimmed = text.strip_suffix(' ').unwrap_or(&text);
        format!("{} players of {total} connected {trimmed}", connected.len())
    }

    /// `get_status_string` (`MultiServer.py:1876-1891`).
    fn cmd_status(&self, caller: Caller<'_>, tag: &str, out: &mut dyn EffectSink) {
        let team = self
            .slot_of(caller)
            .map_or(pahoa_multidata::ONLY_TEAM, |key| key.0);
        let mut text = format!("Player Status on team {team}:");
        for slot in self.data.slot_info.keys() {
            let key = (team, *slot);
            let conns: Vec<&Client> = self
                .by_slot
                .get(&key)
                .into_iter()
                .flatten()
                .filter_map(|c| self.clients.get(c))
                .collect();
            let connected = conns.len();
            let tagged = conns
                .iter()
                .filter(|c| c.tags.iter().any(|t| t == tag))
                .count();

            let tag_text = if connected > 0 && !tag.is_empty() {
                format!(" {tagged} of which are tagged {tag}")
            } else {
                String::new()
            };
            let status_text = match self.status(key) {
                ClientStatus::Goal => " and has finished.",
                ClientStatus::Ready => " and is ready.",
                _ => ".",
            };
            text.push_str(&format!(
                "\n{} has {connected} connection{}{tag_text}{status_text} ({}/{})",
                self.slot_alias(key),
                if connected == 1 { "" } else { "s" },
                self.checked_count(key),
                self.data.locations.count_for(*slot),
            ));
        }
        self.notify(caller, text, out);
    }

    /// `!missing` and `!checked`, which differ only in which list they walk.
    fn cmd_location_list(
        &self,
        caller: Caller<'_>,
        filter: &str,
        missing: bool,
        out: &mut dyn EffectSink,
    ) {
        let Some(key) = self.slot_of(caller) else {
            return;
        };
        let (label, noun) = if missing {
            ("Missing", "missing")
        } else {
            ("Checked", "done")
        };

        let locations = if missing {
            self.missing_locations(key)
        } else {
            self.checked_locations(key)
        };
        if locations.is_empty() {
            self.notify(caller, format!("No {noun} location checks found."), out);
            return;
        }

        let game = self.slot_game(key.1);
        let names = self.datapackage.get(&game);
        let mut display: Vec<String> = locations
            .iter()
            .map(|id| {
                names
                    .map(|n| n.location_name(*id))
                    .unwrap_or_else(|| format!("Unknown location (ID:{id})"))
            })
            .collect();

        if !filter.is_empty() {
            let groups = names.map(|n| &n.package.location_name_groups);
            match groups.and_then(|g| g.get(filter)) {
                // An exact group name selects that group's members...
                Some(members) => display.retain(|name| members.contains(name)),
                // ...anything else is a substring match.
                None => display.retain(|name| name.contains(filter)),
            }
        }

        let shown = display.len();
        let truncated = shown > MAX_LIST_LINES;
        display.truncate(MAX_LIST_LINES);

        let mut texts: Vec<String> = display
            .into_iter()
            .map(|name| format!("{label}: {name}"))
            .collect();
        if filter.is_empty() {
            texts.push(format!("Found {} {noun} location checks", locations.len()));
        } else {
            texts.push(format!(
                "Found {} {noun} location checks, displaying {shown} of them.",
                locations.len()
            ));
        }
        if truncated {
            texts.push(format!(
                "Output was capped at {MAX_LIST_LINES} lines; narrow it with \
                 !{} <filter text or location group>.",
                if missing { "missing" } else { "checked" }
            ));
        }
        self.notify_multiple(caller, texts, out);
    }

    // --- release, collect, countdown, remaining ---------------------------
    //
    // These four are gated by a `Permission`, and the reference tests those
    // modes two different ways. `!release` and `!collect` use a **substring**
    // check (`"enabled" in release_mode`) which is also true for
    // `auto-enabled`; `!remaining` and `!countdown` use **equality**, so
    // `auto-enabled` matches neither `enabled` nor `disabled` and falls through
    // to the goal-gated branch. The bits in `Permission` capture the substring
    // form, so the equality cases match on the variant instead. It looks like an
    // inconsistency in the reference because it is one, and copying it is the
    // point.

    fn cmd_release(&mut self, caller: Caller<'_>, out: &mut dyn EffectSink) {
        let Some(key) = self.slot_of(caller) else {
            return;
        };
        // An administrator's one-off grant beats the mode entirely.
        if self.release_allowed(key) || self.options.release_mode.allows_manual() {
            self.release_player(key, crate::effect::Trigger::Player, out);
            out.mark_dirty();
            return;
        }
        if self.options.release_mode == Permission::Disabled {
            self.notify(
                caller,
                "Sorry, client item releasing has been disabled on this server. \
                 You can ask the server admin for a /release"
                    .to_string(),
                out,
            );
            return;
        }
        // auto or goal: allowed once the player has finished.
        if self.status(key) == ClientStatus::Goal {
            self.release_player(key, crate::effect::Trigger::Player, out);
            out.mark_dirty();
        } else {
            self.notify(
                caller,
                "Sorry, client item releasing requires you to have beaten the game on this \
                 server. You can ask the server admin for a /release"
                    .to_string(),
                out,
            );
        }
    }

    fn cmd_collect(&mut self, caller: Caller<'_>, out: &mut dyn EffectSink) {
        let Some(key) = self.slot_of(caller) else {
            return;
        };
        if self.options.collect_mode.allows_manual() {
            self.collect_player(key, crate::effect::Trigger::Player, out);
            out.mark_dirty();
            return;
        }
        if self.options.collect_mode == Permission::Disabled {
            self.notify(
                caller,
                "Sorry, client collecting has been disabled on this server. You can ask the \
                 server admin for a /collect"
                    .to_string(),
                out,
            );
            return;
        }
        if self.status(key) == ClientStatus::Goal {
            self.collect_player(key, crate::effect::Trigger::Player, out);
            out.mark_dirty();
        } else {
            self.notify(
                caller,
                "Sorry, client collecting requires you to have beaten the game on this server. \
                 You can ask the server admin for a /collect"
                    .to_string(),
                out,
            );
        }
    }

    /// `!countdown`, which needs a clock the room does not own.
    ///
    /// The time comes from `start_time` plus however far the transport says the
    /// room has got; tests drive it directly.
    fn cmd_countdown(&mut self, caller: Caller<'_>, seconds: &str, out: &mut dyn EffectSink) {
        let disabled = self.options.countdown_mode == Permission::Disabled
            // `auto` turns itself off once the room is too big for a countdown
            // to mean anything (`MultiServer.py:1552-1553`).
            || (self.options.countdown_mode == Permission::Auto
                && self.data.slot_info.len() >= 30);
        if disabled {
            self.notify(
                caller,
                "Sorry, client countdowns have been disabled on this server. You can ask the \
                 server admin for a /countdown"
                    .to_string(),
                out,
            );
            return;
        }

        // Unparseable falls back to ten; the reference does the same rather
        // than complaining (`MultiServer.py:1556-1558`).
        let timer: i64 = seconds.parse().unwrap_or(10);
        if timer > 60 * 60 {
            // The reference raises here, and its handler prints the resulting
            // Python traceback to the client. A plain refusal instead: a
            // traceback is an information leak and tells the player nothing.
            self.notify(
                caller,
                format!("{timer} is invalid. Maximum is 1 hour."),
                out,
            );
            return;
        }

        let now = self.clock;
        self.start_countdown(timer, now, out);
    }

    fn cmd_remaining(&mut self, caller: Caller<'_>, out: &mut dyn EffectSink) {
        let Some(key) = self.slot_of(caller) else {
            return;
        };
        match self.options.remaining_mode {
            Permission::Enabled => self.report_remaining(caller, key, out),
            Permission::Disabled => self.notify(
                caller,
                "Sorry, !remaining has been disabled on this server.".to_string(),
                out,
            ),
            // goal, auto, and, because the reference compares strings,
            // auto-enabled too.
            _ => {
                if self.status(key) == ClientStatus::Goal {
                    self.report_remaining(caller, key, out);
                } else {
                    self.notify(
                        caller,
                        "Sorry, !remaining requires you to have beaten the game on this server"
                            .to_string(),
                        out,
                    );
                }
            }
        }
    }

    /// What is still sitting in this slot's world, by item name only: no
    /// location and no recipient, so it spoils the inventory and nothing else.
    fn report_remaining(&self, caller: Caller<'_>, key: SlotKey, out: &mut dyn EffectSink) {
        let checked = self.location_checks.get(&key);
        // Sorted by `(receiving player, item id)`, matching
        // `_LocationStore.get_remaining`. The order is a mild spoiler in
        // itself, so it must not leak the location order.
        let mut rest: Vec<(u32, i64)> = self
            .data
            .locations
            .for_slot(key.1)
            .iter()
            .filter(|e| checked.is_none_or(|c| !c.contains(&e.location)))
            .map(|e| (e.receiver, e.item))
            .collect();
        rest.sort_unstable();

        if rest.is_empty() {
            self.notify(caller, "No remaining items found.".to_string(), out);
            return;
        }
        let names: Vec<String> = rest
            .iter()
            .map(|(receiver, item)| {
                let game = self.slot_game(*receiver);
                self.datapackage
                    .get(&game)
                    .map(|n| n.item_name(*item))
                    .unwrap_or_else(|| format!("Unknown item (ID:{item})"))
            })
            .collect();
        self.notify(
            caller,
            format!("Remaining items: {}", names.join(", ")),
            out,
        );
    }

    fn slot_of(&self, caller: Caller<'_>) -> Option<SlotKey> {
        match caller {
            Caller::Conn(conn) => self.clients.get(&conn).map(|c| (c.team, c.slot)),
            Caller::Slot { key, .. } => Some(key),
        }
    }

    // --- alias -----------------------------------------------------------

    fn cmd_alias(&mut self, caller: Caller<'_>, name: &str, out: &mut dyn EffectSink) {
        let Some(key) = self.slot_of(caller) else {
            return;
        };

        // Python takes the first 16 *characters* and then strips, so a name
        // padded with spaces can end up shorter than 16.
        let trimmed: String = name.chars().take(16).collect();
        let trimmed = trimmed.trim().to_string();

        if !trimmed.is_empty() {
            self.name_aliases.insert(key, trimmed.clone());
            self.notify(caller, format!("Hello, {trimmed}"), out);
        } else if self.name_aliases.remove(&key).is_some() {
            self.notify(caller, "Removed Alias".to_string(), out);
        } else {
            // No alias to remove: the reference returns False and says nothing.
            return;
        }

        // Aliases are part of `NetworkPlayer`, so everyone needs the new list.
        out.broadcast(
            Recipients::All,
            &[ServerPacket::RoomUpdate(Box::new(RoomUpdate {
                players: Some(self.players_package()),
                ..Default::default()
            }))],
        );
        out.mark_dirty();
    }

    // --- cheats ----------------------------------------------------------

    fn cmd_getitem(&mut self, caller: Caller<'_>, item_name: &str, out: &mut dyn EffectSink) {
        if !self.options.item_cheat {
            self.notify(caller, "Cheating is disabled.".to_string(), out);
            return;
        }
        let Some(key) = self.slot_of(caller) else {
            return;
        };

        match self.grant_item(key, item_name, out) {
            Ok(_) => out.mark_dirty(),
            // A fuzzy match that found nothing at all says nothing, matching the
            // reference; one that found something too different explains itself.
            Err(message) if message.is_empty() => {}
            Err(message) => self.notify(caller, message, out),
        }
    }

    /// Put an item into a slot's queue, as the cheat console does.
    ///
    /// Shared with the admin API, which aims it at a slot rather than at the
    /// caller. Returns the item's resolved name, or the message explaining why
    /// nothing happened, empty when the reference server would say nothing.
    pub(super) fn grant_item(
        &mut self,
        key: SlotKey,
        item_name: &str,
        out: &mut dyn EffectSink,
    ) -> Result<String, String> {
        self.grant_items(key, item_name, 1, CheatAnnounce::Typed, out)
    }

    // (see `CheatAnnounce` above `Room` for why these two differ)

    /// Cheat `count` copies of an item into a slot.
    ///
    /// The reference has this exact shape (`_cmd_send` *is*
    /// `_cmd_send_multiple(1, …)`, `MultiServer.py:2400-2402`) so one
    /// implementation with a count is the faithful arrangement rather than a
    /// generalization of it. Granting one and granting five differ only in how
    /// many copies are queued and in the wording of the single announcement.
    pub(super) fn grant_items(
        &mut self,
        key: SlotKey,
        item_name: &str,
        count: usize,
        announce: CheatAnnounce,
        out: &mut dyn EffectSink,
    ) -> Result<String, String> {
        let (team, slot) = key;
        let game = self.slot_game(slot);
        let Some(names) = self.datapackage.get(&game) else {
            return Err(format!("No item names are known for {game}."));
        };

        let candidates: Vec<&str> = names
            .package
            .item_name_to_id
            .keys()
            .map(String::as_str)
            .collect();
        let Some(matched) = fuzzy::intended(item_name, &candidates) else {
            return Err(String::new());
        };
        let name = match &matched {
            fuzzy::Match::Accepted { name, .. } => name.clone(),
            fuzzy::Match::Rejected { message, .. } => return Err(message.clone()),
        };
        let id = names.item_id(&name).expect("matched an existing name");

        // The cheat sentinel: location -1, sender is the receiving slot itself
        // (`MultiServer.py:1672`). Queued on *both* streams directly rather
        // than through the group-expanding path, which is what the reference
        // does: a cheated item is not an item link event.
        let item = NetworkItem {
            item: id,
            location: -1,
            player: slot,
            flags: 0,
        };
        for remote in [false, true] {
            let queue = Arc::make_mut(self.received_items.entry((team, slot, remote)).or_default());
            queue.extend(std::iter::repeat_n(item, count));
        }

        // The only item movement with no location behind it, so the `check`
        // records cannot account for it. Without this line the history reads as
        // a complete account of where every item came from and quietly is not.
        //
        // One record per copy, because that is what the journal counts
        // everywhere else (`journal_check` writes a line per location, not per
        // packet) and five items arriving is five item movements however many
        // commands caused them.
        for _ in 0..count {
            out.journal_event(crate::effect::JournalEvent::cheat(
                self.clock,
                key,
                &self.slot_alias(key),
                id,
                &name,
            ));
        }

        // "5 of" only when there is more than one, matching the reference's own
        // conditional (`MultiServer.py:2390-2392`) so a single grant reads
        // identically however it was issued.
        let text = format!(
            "Cheat console: sending {}\"{name}\" to {}",
            if count == 1 {
                String::new()
            } else {
                format!("{count} of ")
            },
            self.slot_alias((team, slot))
        );
        let print = match announce {
            CheatAnnounce::Typed => PrintJson {
                data: vec![JsonMessagePart::text(text)],
                print_type: Some(PrintJsonType::ItemCheat),
                receiving: Some(slot),
                item: Some(item),
                team: Some(team),
                ..Default::default()
            },
            CheatAnnounce::Plain => PrintJson {
                data: vec![JsonMessagePart::text(text)],
                ..Default::default()
            },
        };
        out.broadcast(
            // Attributable to the receiving slot, so a scoped feed hears about
            // items granted to it and not about everyone else's. This is a
            // routing decision made here, not a field on the wire, so it holds
            // for the plain announcement too.
            Recipients::AllTextAbout((team, slot)),
            &[ServerPacket::PrintJSON(print)],
        );

        self.send_new_items(&HashSet::from([slot]), out);
        Ok(name)
    }

    // --- admin -----------------------------------------------------------

    /// The remote-administration shell (`MultiServer.py:1445-1491`).
    ///
    /// Three layers, in this order, and the order is the point: the echo is
    /// masked and broadcast *first*, so what a client typed reaches the room
    /// whether or not the command is accepted, exists, or was even allowed to
    /// run. Then the room-level refusal when no server password is configured.
    /// Then login state, and only then dispatch into the `/` command set,
    /// which is [`Room::server_command`].
    fn cmd_admin(&mut self, caller: Caller<'_>, command: &str, out: &mut dyn EffectSink) {
        // `Room::admin_chat` refuses `!admin` before it gets this far.
        let Caller::Conn(conn) = caller else {
            return;
        };
        let Some(key) = self.slot_of(caller) else {
            return;
        };

        // Mask before echoing, whether or not the password was correct: the
        // room must not learn it from a failed attempt either.
        //
        // The `/option` password arms mask commands pahoa will never
        // implement, and are **not** dead code: masking happens before the
        // refusal below, so what a client types is echoed to the room either
        // way. Deleting one because the command does not exist is exactly
        // backwards: an unimplemented setter is still a string someone types a
        // real password into.
        //
        // Matched on words, since that is how `server_command` will read it and
        // a doubled space must not decide whether a password is masked.
        let lower = command
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let masked = if lower.starts_with("login") {
            let n = 4 + self.rng.randbelow(13) as usize;
            format!("!admin login {}", "*".repeat(n))
        } else if lower.starts_with("/option server_password") {
            let n = 4 + self.rng.randbelow(13) as usize;
            format!("!admin /option server_password {}", "*".repeat(n))
        } else if lower.starts_with("/option password") {
            // The reference echoes this one in clear. A fixed width hides the
            // length as well, without a draw from the hint PRNG that the
            // reference would not make.
            format!("!admin /option password {}", "*".repeat(8))
        } else {
            format!("!admin {command}")
        };
        self.broadcast_chat(key, &masked, &masked, out);

        let Some(server_password) = self.options.server_password.clone() else {
            self.notify(
                caller,
                "Sorry, Remote administration is disabled".to_string(),
                out,
            );
            return;
        };

        let authenticated = self.admin_conn == Some(conn);

        if command.is_empty() {
            let usage = if authenticated {
                vec![
                    "Usage: !admin [Server command].".to_string(),
                    "Use !admin /help for help.".to_string(),
                    "Use !admin logout to log out of the current session.".to_string(),
                ]
            } else {
                vec!["Usage: !admin login [password]".to_string()]
            };
            self.notify_multiple(caller, usage, out);
            return;
        }

        // Any case, as the mask above matches it: `Login pw` from a logged-in
        // administrator would otherwise be announced to the room as plain text.
        if let Some((word, supplied)) = command.split_once(' ')
            && word.eq_ignore_ascii_case("login")
        {
            // Constant-time, like every other password comparison here. The
            // reference compares the whole `f"login {password}"` string, which
            // is the same test; splitting the prefix off first is what lets the
            // secret go through `ct_eq` rather than through `==`.
            if crate::secret::ct_eq(supplied.as_bytes(), server_password.as_bytes()) {
                // Replaces whoever held it, matching the reference's single
                // `commandprocessor.client` slot. Worth telling the displaced
                // administrator, which the reference does not do: silently
                // losing the session is the sort of thing that reads as a bug.
                if let Some(previous) = self.admin_conn.replace(conn)
                    && previous != conn
                {
                    self.notify(
                        Caller::Conn(previous),
                        "Another client has logged in for remote administration; \
                         your session has ended."
                            .to_string(),
                        out,
                    );
                }
                self.notify(
                    caller,
                    "Login successful. You can now issue server side commands.".to_string(),
                    out,
                );
            } else {
                self.notify(caller, "Password incorrect.".to_string(), out);
            }
            return;
        }

        if !authenticated {
            self.notify(
                caller,
                "You must first login using !admin login [password]".to_string(),
                out,
            );
            return;
        }

        if command == "logout" {
            self.admin_conn = None;
            self.notify(
                caller,
                "Logout successful. You can no longer issue server side commands.".to_string(),
                out,
            );
            return;
        }

        self.server_command(conn, command, out);
    }

    // --- hints -----------------------------------------------------------

    /// `get_hints` (`MultiServer.py:1690-1817`), behind `!hint` and
    /// `!hint_location`.
    fn cmd_hint(
        &mut self,
        caller: Caller<'_>,
        input: &str,
        for_location: bool,
        out: &mut dyn EffectSink,
    ) {
        let Some(key) = self.slot_of(caller) else {
            return;
        };
        let slot = key.1;
        let points_available = self.slot_points(key);
        let cost = self
            .options
            .hint_cost_for(self.data.locations.count_for(slot));

        // Bare `!hint` re-shows what you already know and quotes the price.
        if input.is_empty() {
            let owned: Vec<Hint> = self.hints.get(key).to_vec();
            self.show_hints(Some(caller), key, owned, Some(&[slot]), out);
            self.notify(
                caller,
                format!("A hint costs {cost} points. You have {points_available} points."),
                out,
            );
            return;
        }

        let game = self.slot_game(slot);
        let Some(names) = self.datapackage.get(&game) else {
            self.notify(
                caller,
                "Can't look up item/location for unknown game. Hint for ID instead.".to_string(),
                out,
            );
            return;
        };

        // What was asked for, and whether it is hintable at all.
        let (candidates, subject) = if input.chars().all(|c| c.is_numeric()) {
            // An id, used directly. An id the game does not know still
            // resolves, to the "Unknown item (ID:…)" placeholder, which the
            // blacklist will never contain, so it falls through to a lookup
            // that finds nothing.
            let Ok(id) = input.parse::<i64>() else {
                self.notify(caller, format!("{input} is not a usable id."), out);
                return;
            };
            let name = if for_location {
                names.location_name(id)
            } else {
                names.item_name(id)
            };
            if !names.is_hintable(&name) {
                self.notify(
                    caller,
                    format!("Sorry, \"{name}\" is marked as non-hintable."),
                    out,
                );
                return;
            }
            (self.collect_hints_by_id(key, id, for_location), name)
        } else {
            let pool = if for_location {
                names.location_and_group_names()
            } else {
                names.item_and_group_names()
            };
            let Some(matched) = fuzzy::intended(input, &pool) else {
                self.notify(
                    caller,
                    "Can't look up item/location for unknown game. Hint for ID instead."
                        .to_string(),
                    out,
                );
                return;
            };
            let name = match &matched {
                fuzzy::Match::Accepted { name, .. } => name.clone(),
                fuzzy::Match::Rejected { message, .. } => {
                    self.notify(caller, message.clone(), out);
                    return;
                }
            };
            if !names.is_hintable(&name) {
                self.notify(
                    caller,
                    format!("Sorry, \"{name}\" is marked as non-hintable."),
                    out,
                );
                return;
            }
            (self.collect_hints_by_name(key, &name, for_location), name)
        };

        if candidates.is_empty() {
            let text = if points_available >= cost {
                let kind = if for_location { "location" } else { "item" };
                format!(
                    "Nothing found for recognized {kind} name \"{subject}\". \
                     {} appears to not exist in this multiworld.",
                    if for_location { "Location" } else { "Item" }
                )
            } else {
                format!(
                    "You can't afford the hint. You have {points_available} points and \
                     need at least {cost}."
                )
            };
            self.notify(caller, text, out);
            return;
        }

        self.pay_for_hints(Some(caller), key, candidates, points_available, cost, out);
    }

    /// Split candidates into already-known and new, charge for the new ones,
    /// and announce whatever the player ended up with.
    /// `caller` is `None` for an administrator's hint: the economy applies exactly
    /// as it would to the player, but there is no caller to explain it to. The
    /// count of hints actually granted comes back for the admin API's response.
    pub(super) fn pay_for_hints(
        &mut self,
        caller: Option<Caller<'_>>,
        key: SlotKey,
        candidates: Vec<Hint>,
        points_available: i64,
        cost: i64,
        out: &mut dyn EffectSink,
    ) -> usize {
        let team = key.0;
        let (known, fresh): (Vec<Hint>, Vec<Hint>) = candidates
            .into_iter()
            .partition(|h| self.hints.contains(key, &h.identity()));

        if fresh.is_empty() {
            if !known.is_empty() {
                self.show_hints(caller, key, known, None, out);
                if let Some(caller) = caller {
                    self.notify(
                        caller,
                        "Hint was previously used, no points deducted.".to_string(),
                        out,
                    );
                }
            }
            return 0;
        }

        let (found, unfound): (Vec<Hint>, Vec<Hint>) = fresh.into_iter().partition(|h| h.found);
        let budget = crate::hints::budget(cost, points_available, !unfound.is_empty());

        // Split the borrow: the sphere lookup reads the multidata while the
        // shuffle advances the room's PRNG.
        let (granted, remaining) = {
            let Self { rng, data, .. } = self;
            let spheres = |player: u32, location: i64| sphere_of(data, player, location);
            crate::hints::choose(rng, unfound, &spheres, budget)
        };

        let granted_count = granted.len();
        // Everything the slot *newly* learns: the paid ones and the free ones
        // alike. A hint for an item at an already-checked location costs
        // nothing and takes the `found` path, but the player still walks away
        // knowing something they did not: recording only what was paid for
        // would leave the history disagreeing with the player about what they
        // were told. `known` is excluded because they had it already.
        //
        // Described before `hints_used` moves, since that is what `slot_points`
        // reads and the "after" balance has to be taken on the far side of it.
        let described: Vec<String> = found
            .iter()
            .chain(granted.iter())
            .map(|hint| {
                // Item names belong to the receiver's game and location names to
                // the finder's; crossing them over is the classic way to render
                // a multiworld wrong.
                let item = self
                    .datapackage
                    .get(&self.slot_game(hint.receiving_player))
                    .map(|n| n.item_name(hint.item))
                    .unwrap_or_else(|| format!("Unknown item (ID:{})", hint.item));
                let location = self
                    .datapackage
                    .get(&self.slot_game(hint.finding_player))
                    .map(|n| n.location_name(hint.location))
                    .unwrap_or_else(|| format!("Unknown location (ID:{})", hint.location));
                format!(
                    "{}'s {item} at {location} ({})",
                    self.slot_name((team, hint.receiving_player)),
                    self.slot_name((team, hint.finding_player)),
                )
            })
            .collect();
        *self.hints_used.entry(key).or_insert(0) += granted.len() as i64;
        if !described.is_empty() {
            out.journal_event(crate::effect::JournalEvent::hints(
                self.clock,
                key,
                &self.slot_alias(key),
                described,
                cost,
                points_available,
                self.slot_points(key),
            ));
        }

        // Already-found hints are free, so they ride along with whatever was
        // paid for, and the ones the player already had are re-announced.
        let mut announce = found;
        announce.extend(known);
        announce.extend(granted);
        // The follow-up message turns on whether the player got *anything*,
        // not on whether they paid (`MultiServer.py:1792-1804`).
        let got_something = !announce.is_empty();
        self.show_hints(caller, key, announce, None, out);

        if !remaining.is_empty() {
            let now = self.slot_points(key);
            // Floored division, like Python's `//`: with a negative balance the
            // truncating form would report "you can't afford any more" as
            // "rerun for more".
            let broke = cost != 0 && now.div_euclid(cost) == 0;
            let text = if got_something && broke {
                format!(
                    "There may be more hintables, however, you cannot afford to pay for \
                     any more.  You have {now} and need at least {cost}."
                )
            } else if got_something {
                "There may be more hintables, you can rerun the command to find more.".to_string()
            } else {
                format!(
                    "You can't afford the hint. You have {now} points and need at least \
                     {cost}."
                )
            };
            if let Some(caller) = caller {
                self.notify(caller, text, out);
            }
        }
        out.mark_dirty();
        granted_count
    }

    /// [`Room::notify_hints`] for a hint somebody asked for.
    ///
    /// Delivery goes to the slot's connections, which a [`Caller::Slot`] is not
    /// one of, so it is given the same lines as text, in the same order.
    fn show_hints(
        &mut self,
        caller: Option<Caller<'_>>,
        key: SlotKey,
        hints: Vec<Hint>,
        recipients: Option<&[u32]>,
        out: &mut dyn EffectSink,
    ) {
        let (team, slot) = key;
        if let Some(caller @ Caller::Slot { .. }) = caller {
            let mut shown: Vec<&Hint> = hints
                .iter()
                .filter(|h| {
                    h.finding_player == slot || self.slot_set(h.receiving_player).contains(&slot)
                })
                .collect();
            shown.sort_by_key(|h| (h.finding_player != slot, !h.found));
            let lines = shown.iter().map(|h| self.hint_text(team, h)).collect();
            self.notify_multiple(caller, lines, out);
        }
        self.notify_hints(team, hints, false, false, recipients, out);
    }

    /// A hint as a client would render it, names and all.
    fn hint_text(&self, team: u32, hint: &Hint) -> String {
        let ServerPacket::PrintJSON(message) = Self::hint_message(hint) else {
            return String::new();
        };
        message
            .data
            .into_iter()
            .map(|part| {
                let text = part.text.unwrap_or_default();
                let names = part
                    .player
                    .and_then(|owner| self.datapackage.get(&self.slot_game(owner)));
                match part.part_type.as_deref() {
                    Some("player_id") => text
                        .parse()
                        .map(|slot| self.slot_alias((team, slot)))
                        .unwrap_or(text),
                    Some("item_id") => match (text.parse(), names) {
                        (Ok(id), Some(names)) => names.item_name(id),
                        _ => format!("Unknown item (ID:{text})"),
                    },
                    Some("location_id") => match (text.parse(), names) {
                        (Ok(id), Some(names)) => names.location_name(id),
                        _ => format!("Unknown location (ID:{text})"),
                    },
                    _ => text,
                }
            })
            .collect()
    }

    pub(super) fn collect_hints_by_id(
        &self,
        key: SlotKey,
        id: i64,
        for_location: bool,
    ) -> Vec<Hint> {
        if for_location {
            self.collect_location_hints(key, key.1, id, Some(HintStatus::Unspecified))
        } else {
            self.collect_item_hints(key, id)
        }
    }

    /// Resolve an accepted name, which may be a single item/location or a
    /// group standing for many (`MultiServer.py:1736-1751`).
    pub(super) fn collect_hints_by_name(
        &self,
        key: SlotKey,
        name: &str,
        for_location: bool,
    ) -> Vec<Hint> {
        let game = self.slot_game(key.1);
        let Some(names) = self.datapackage.get(&game) else {
            return Vec::new();
        };

        if !for_location {
            if let Some(members) = names.package.item_name_groups.get(name) {
                return members
                    .iter()
                    .filter_map(|m| names.item_id(m))
                    .flat_map(|id| self.collect_item_hints(key, id))
                    .collect();
            }
            if let Some(id) = names.item_id(name) {
                return self.collect_item_hints(key, id);
            }
        }
        if let Some(members) = names.package.location_name_groups.get(name) {
            return members
                .iter()
                .filter_map(|m| names.location_id(m))
                .flat_map(|id| {
                    self.collect_location_hints(key, key.1, id, Some(HintStatus::Unspecified))
                })
                .collect();
        }
        match names.location_id(name) {
            Some(id) => self.collect_location_hints(key, key.1, id, Some(HintStatus::Unspecified)),
            None => Vec::new(),
        }
    }

    fn collect_item_hints(&self, key: SlotKey, item: i64) -> Vec<Hint> {
        crate::hints::collect_for_item(
            &self.data,
            &self.hints,
            key,
            key.1,
            item,
            None,
            &|s, loc| {
                self.location_checks
                    .get(&(key.0, s))
                    .is_some_and(|c| c.contains(&loc))
            },
        )
    }
}

/// `get_sphere` (`MultiServer.py:762-771`).
///
/// A free function so the hint shuffle can borrow the PRNG and the sphere
/// table at the same time.
fn sphere_of(data: &MultiData, player: u32, location: i64) -> usize {
    if data.spheres.is_empty() {
        // Python returns -1 here; the ordering only ever compares spheres
        // against each other, so a single shared value is equivalent.
        return 0;
    }
    data.spheres
        .iter()
        .position(|s| s.get(&player).is_some_and(|set| set.contains(&location)))
        // The reference raises for a location outside every sphere. Sorting it
        // last is friendlier and cannot corrupt anything.
        .unwrap_or(data.spheres.len())
}

/// Python's `str.isprintable`, approximately.
///
/// Rejects control characters and any whitespace other than a plain space,
/// which is what keeps a chat line from carrying newlines or terminal escapes.
/// Python also rejects the format, surrogate, private-use and unassigned
/// categories; matching that needs a Unicode-category table, and the gap only
/// covers things like zero-width joiners that no client sends today. Worth
/// revisiting alongside the other anti-griefing work.
pub(super) fn is_printable(s: &str) -> bool {
    s.chars()
        .all(|c| !c.is_control() && (c == ' ' || !c.is_whitespace()))
}

/// The `!` command a line dispatches to, or `None` for plain chat.
///
/// Only the *first* word decides, and it is taken from the shell-split form
/// even for commands whose argument is raw.
pub(super) fn command_name(raw: &str) -> Option<String> {
    let first = shell_split(raw).into_iter().next()?;
    Some(first.strip_prefix('!')?.to_lowercase())
}

/// `shlex.split(raw, comments=False)`, with Python's own fallback.
///
/// POSIX mode: single quotes are literal, double quotes allow backslash
/// escapes, and a bare backslash escapes the next character. An unterminated
/// quote raises in Python and the caller falls back to plain whitespace
/// splitting (`MultiServer.py:1340-1343`), reproduced by returning that here.
fn shell_split(raw: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut has_word = false;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if has_word {
                    words.push(std::mem::take(&mut current));
                    has_word = false;
                }
            }
            '\'' => {
                has_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => current.push(c),
                        None => return raw.split_whitespace().map(str::to_string).collect(),
                    }
                }
            }
            '"' => {
                has_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            // Only these four are escapes inside double quotes;
                            // any other backslash stays literal.
                            Some(e @ ('"' | '\\' | '$' | '`')) => current.push(e),
                            Some(other) => {
                                current.push('\\');
                                current.push(other);
                            }
                            None => {
                                return raw.split_whitespace().map(str::to_string).collect();
                            }
                        },
                        Some(c) => current.push(c),
                        None => return raw.split_whitespace().map(str::to_string).collect(),
                    }
                }
            }
            '\\' => {
                has_word = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            c => {
                has_word = true;
                current.push(c);
            }
        }
    }
    if has_word {
        words.push(current);
    }
    words
}

/// How Python renders an optional option value in `!options`.
pub(super) fn opt_str(v: &Option<String>) -> String {
    match v {
        Some(s) => s.clone(),
        None => "None".to_string(),
    }
}

pub(super) fn py_bool(v: bool) -> &'static str {
    if v { "True" } else { "False" }
}

const LICENSE: &str = "\
pahoa is a reimplementation of the Archipelago MultiServer.
Archipelago is available under the MIT license at
https://github.com/ArchipelagoMW/Archipelago.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_split_handles_quotes_the_way_shlex_does() {
        assert_eq!(shell_split("!status DeathLink"), ["!status", "DeathLink"]);
        assert_eq!(
            shell_split("!status \"Death Link\""),
            ["!status", "Death Link"]
        );
        assert_eq!(
            shell_split("!status 'Death Link'"),
            ["!status", "Death Link"]
        );
        // Quotes vanish even mid-word, as in the shell.
        assert_eq!(shell_split("a\"b c\"d"), ["ab cd"]);
        assert_eq!(shell_split("a\\ b"), ["a b"]);
        assert_eq!(shell_split("   "), Vec::<String>::new());
        // Escapes inside double quotes.
        assert_eq!(shell_split(r#""a\"b""#), [r#"a"b"#]);
        assert_eq!(shell_split(r#""a\nb""#), [r"a\nb"]);
    }

    #[test]
    fn an_unterminated_quote_falls_back_to_whitespace_splitting() {
        // shlex raises here and the reference catches it, so a player typing an
        // apostrophe does not get an error page instead of a command.
        assert_eq!(
            shell_split("!hint Farmer's Hat"),
            ["!hint", "Farmer's", "Hat"]
        );
        assert_eq!(shell_split("!hint \"unclosed"), ["!hint", "\"unclosed"]);
    }

    #[test]
    fn raw_commands_are_the_ones_taking_names() {
        // Names contain spaces and quotes, so they must not be word-split.
        for cmd in [
            "hint",
            "hint_location",
            "getitem",
            "alias",
            "missing",
            "checked",
        ] {
            assert!(takes_raw_argument(cmd), "{cmd} should take raw text");
        }
        for cmd in ["help", "players", "status", "options", "license"] {
            assert!(!takes_raw_argument(cmd), "{cmd} should be word-split");
        }
    }

    #[test]
    fn printable_rejects_control_characters_and_newlines() {
        assert!(is_printable("hello world"));
        assert!(is_printable(""));
        assert!(is_printable("héllo ✓ 日本語"));
        assert!(!is_printable("two\nlines"));
        assert!(!is_printable("bell\x07"));
        assert!(!is_printable("escape\x1b[31m"));
        // A non-breaking space is whitespace but not a plain space.
        assert!(!is_printable("a\u{a0}b"));
    }
}
