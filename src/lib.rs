//! `vanish` — Independent Rust/WASM visibility plugin for BeichenMC (`/vanish`, `/v`, `/sv`, `/supervanish`).
//!
//! A vanished player is hidden from every viewer without `sv.see` (the entity and the tab-list
//! entry, `player.hide-entity` + `player.hide-tab-entry`). Its container opens are silent: the
//! `container-open` audience narrows to `sv.see` viewers and `silent` keeps the lid shut and the
//! opener out of the sculk vibration source. It takes no damage, picks up no items or arrows and
//! loses no food (cancels of the matching events). Vanilla XP orb collection is preserved, while the
//! host hides `TakeItemEntity` from viewers that cannot see the collector. Pairings change on the
//! toggle and on join only: no per-tick guest work.
//!
//! Compatible permissions: `sv.see`, `sv.use`, `sv.others`, `sv.notoggle`.
//!
//! Permissions: `has-permission` answers an explicit permission verdict, else ops hold the node
//! (`default: op`). `sv.notoggle` is read the same way, but an operator target is not refused
//! without an explicit verdict the guest can see.
//!
//! Config: `plugins/vanish/config.yml` (the old `[vanish]` section of `server.toml`). The vanished
//! set: `plugins/vanish/vanished.txt`, one UUID per line (copy the old file from the server root).

mod bindings;

use std::collections::{BTreeSet, HashMap, HashSet};

use parking_lot::Mutex;
use serde::Deserialize;

use bindings::beichenmc::plugin::commands::{CommandSender, SenderKind};
use bindings::beichenmc::plugin::events::{self, ContainerOpenEvent, EntityRef, Event, EventKind};
use bindings::beichenmc::plugin::types::{ChatTarget, Priority};
use bindings::beichenmc::plugin::{log, player, scheduler, server, storage};
use bindings::Guest;
use beichen_plugin_fmt::legacy_to_json;

/// The config file in the plugin's data directory (`plugins/vanish/`).
const CONFIG_FILE: &str = "config.yml";
/// The persisted set in the plugin's data directory.
const SET_FILE: &str = "vanished.txt";

const NOT_ONLINE: &str = "That player is not online!";
const DENIED: &str = "Denied access! You are not allowed to do this.";
const NO_PLAYER: &str = "You must be a player to execute this command!";

/// Announcement texts and visibility gates (`plugins/vanish/config.yml`). Messages take
/// `&` colour codes and `%p%` for the player name; an empty message is never sent.
#[derive(Deserialize, Clone)]
#[serde(default)]
struct Config {
    /// `VanishMessage` — fake quit line for viewers when a player vanishes.
    fake_quit: String,
    /// `ReappearMessage` — fake join line when a player reappears.
    fake_join: String,
    /// `VanishMessageWithPermission` — admin line for `sv.see` viewers.
    admin_vanish: String,
    /// `ReappearMessageWithPermission` — admin line for `sv.see` viewers.
    admin_reappear: String,
    /// `OnVanish` — sent to the player who vanished.
    on_vanish: String,
    /// `OnReappear` — sent to the player who reappeared.
    on_reappear: String,
    /// `BroadcastFakeQuitOnVanish` / `BroadcastFakeJoinOnReappear` gate on every announcement of that edge.
    broadcast_fake_quit: bool,
    broadcast_fake_join: bool,
    /// `AnnounceVanishReappearToAdmins` — `sv.see` viewers get the admin line instead of the fake one.
    announce_to_admins: bool,
    /// `AnnounceRealJoinQuitToAdmins` — only `sv.see` viewers learn about a vanished login/logout.
    announce_real_join_quit_to_admins: bool,
    /// `HideOtherMessage` / `ShowOtherMessage` — feedback to the sender of `/vanish <player>` (`%p%` = the target).
    hide_other: String,
    show_other: String,
    /// Block accidental public chat while vanished (`MH-068`); default `true`.
    prevent_chat: bool,
    /// Message sent to a vanished player when `prevent_chat` blocks their chat message.
    chat_blocked_message: String,
    /// Real silent join/quit templates sent to `sv.see` admins (`%p%` = player name).
    admin_silent_join: String,
    admin_silent_quit: String,
    /// Feedback when `/vanish on` or `/vanish off` is a no-op for the sender.
    already_vanished: String,
    not_vanished: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fake_quit: "&e%p% left the game".into(),
            fake_join: "&e%p% joined the game".into(),
            admin_vanish: "&a[SV] %p% vanished.".into(),
            admin_reappear: "&a[SV] %p% reappeared.".into(),
            on_vanish: "&aYou are now invisible!".into(),
            on_reappear: "&aYou are no longer invisible!".into(),
            broadcast_fake_quit: true,
            broadcast_fake_join: true,
            announce_to_admins: true,
            announce_real_join_quit_to_admins: true,
            hide_other: "&aPlayer &e%p%&a is now invisible!".into(),
            show_other: "&aPlayer &e%p%&a is now visible!".into(),
            prevent_chat: true,
            chat_blocked_message: "&cYou cannot send public chat while vanished. Use /sc for staff chat.".into(),
            admin_silent_join: "&a[SV] %p% entró en silencio.".into(),
            admin_silent_quit: "&a[SV] %p% salió en silencio.".into(),
            already_vanished: "&eYou are already invisible!".into(),
            not_vanished: "&eYou are not invisible!".into(),
        }
    }
}

struct State {
    config: Config,
    /// Vanished players, by UUID (hyphenated, lowercase), online or not.
    vanished: BTreeSet<String>,
    /// Subset of `vanished` currently online (hyphenated, lowercase UUIDs).
    online_vanished: HashSet<String>,
    /// Cached food level per online vanished player (avoids `player::online_players()` on every
    /// `FoodLevelChange` event).
    vanished_food: HashMap<String, i32>,
    /// One-shot deferred `sv.see` visibility checks (`task_id -> joiner_uuid`) so first-time
    /// joins waiting on async permissions still reveal online vanished staff.
    pending_see_checks: HashMap<u32, String>,
}

const JOIN_PERM_RETRY_TICKS: u32 = 10;

/// Never held across a host call: a host call can re-enter the guest (a quit fires events), and this
/// mutex is not reentrant.
static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = STATE.lock();
    let state = guard.get_or_insert_with(|| State {
        config: Config::default(),
        vanished: BTreeSet::new(),
        online_vanished: HashSet::new(),
        vanished_food: HashMap::new(),
        pending_see_checks: HashMap::new(),
    });
    f(state)
}

fn normalize_uuid(uuid: &str) -> String {
    uuid.to_ascii_lowercase()
}

fn is_vanished_uuid(uuid: &str) -> bool {
    let key = normalize_uuid(uuid);
    with_state(|s| s.vanished.contains(&key))
}

fn seed_vanished_food(uuid: &str) {
    let key = normalize_uuid(uuid);
    if let Some(snap) = player::online_players()
        .into_iter()
        .find(|p| p.player.eq_ignore_ascii_case(&key))
    {
        with_state(|s| {
            s.vanished_food.insert(key, snap.food_level);
        });
    }
}

/// `sv.see`: may this viewer see vanished players.
fn can_see(viewer: &str) -> bool {
    player::has_permission(viewer, "sv.see")
}

/// Hide one online subject from one viewer (the entity and the tab-list entry), or undo it.
///
/// Showing restores the tab entry first. The host sends each change at once, and a vanilla client
/// drops a player spawn whose profile it does not hold (`ClientPacketListener.createEntityFromPacket`:
/// "Server attempted to add player prior to sending player info"), so entity-first would leave the
/// reappeared player invisible, with a tab entry, until the viewer re-tracks them. Paper's
/// `showPlayer` uses the same order: PLAYER_INFO add, then the tracker pairing.
fn set_hidden_from(viewer: &str, subject_eid: i32, hidden: bool) {
    if hidden {
        player::hide_entity(viewer, subject_eid);
        player::hide_tab_entry(viewer, subject_eid);
    } else {
        player::show_tab_entry(viewer, subject_eid);
        player::show_entity(viewer, subject_eid);
    }
}

/// `%p%` in a message template.
fn fill(template: &str, name: &str) -> String {
    template.replace("%p%", name)
}

/// Plain text of a `&`-coded message: the known colour and decoration codes drop out (command replies
/// and the console are plain lines).
fn plain(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' && chars.peek().is_some_and(|n| "0123456789abcdefklmnorABCDEFKLMNOR".contains(*n)) {
            chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

fn chat_target(sender: &CommandSender) -> ChatTarget {
    match sender.kind {
        SenderKind::Console => ChatTarget::Console,
        SenderKind::Player => ChatTarget::Player(sender.player.clone().unwrap_or_else(|| sender.name.clone())),
    }
}

/// Fake join/quit fan-out for one visibility edge: the subject
/// gets its own `OnVanish`/`OnReappear` line; every other player gets the fake line, or the admin line
/// when they hold `sv.see` and `announce_to_admins` is on. An empty template is never sent, and the
/// broadcast flag gates the whole announcement of that edge.
fn announce(subject_name: &str, vanished: bool) {
    let cfg = with_state(|s| s.config.clone());
    let (self_line, fake, admin, broadcast) = if vanished {
        (&cfg.on_vanish, &cfg.fake_quit, &cfg.admin_vanish, cfg.broadcast_fake_quit)
    } else {
        (&cfg.on_reappear, &cfg.fake_join, &cfg.admin_reappear, cfg.broadcast_fake_join)
    };
    if !self_line.is_empty() {
        server::send_chat(&ChatTarget::Player(subject_name.to_string()), &legacy_to_json(&fill(self_line, subject_name)));
    }
    if !broadcast {
        return;
    }
    let fake_text = (!fake.is_empty()).then(|| legacy_to_json(&fill(fake, subject_name)));
    let admin_text = (!admin.is_empty()).then(|| legacy_to_json(&fill(admin, subject_name)));
    for other in server::online_players() {
        if other.name == subject_name {
            continue;
        }
        let line = if cfg.announce_to_admins && can_see(&other.name) { &admin_text } else { &fake_text };
        if let Some(text) = line {
            server::send_chat(&ChatTarget::Player(other.name.clone()), text);
        }
    }
}

/// Write the set through the plugin's data file (one UUID per line).
fn persist() {
    let body: String = with_state(|s| s.vanished.iter().map(|u| format!("{u}\n")).collect());
    if let Err(e) = storage::write_file(SET_FILE, body.as_bytes()) {
        log::log(log::Level::Warn, &format!("vanish: {SET_FILE} write failed: {e}"));
    }
}

/// Parse a persisted UUID set: one hyphenated 36-char hex UUID per line; blank or malformed lines
/// are skipped.
fn parse_vanished_set(raw: &str) -> BTreeSet<String> {
    raw.lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| l.len() == 36 && l.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .collect()
}

/// Load the persisted set: one UUID per line; blank or malformed lines are skipped.
fn load_set() -> BTreeSet<String> {
    let Some(bytes) = storage::read_file(SET_FILE) else { return BTreeSet::new() };
    parse_vanished_set(&String::from_utf8_lossy(&bytes))
}

fn load_config() -> Config {
    match storage::read_config(CONFIG_FILE) {
        Some(text) => serde_yaml::from_str::<Config>(&text).unwrap_or_else(|e| {
            log::log(log::Level::Warn, &format!("vanish: {CONFIG_FILE} unreadable ({e}), using the defaults"));
            Config::default()
        }),
        None => Config::default(),
    }
}

/// Performance gate:
/// - Keep `PlayerJoin` listening whenever `vanished` is non-empty so vanished staff re-hide on join.
/// - Mute `PlayerQuit` and all 6 hot gameplay events (`EntityDamage`, `PickupItem`,
///   `PlayerPickupArrow`, `FoodLevelChange`, `ContainerOpen`, `AsyncChat`) whenever 0 vanished
///   players are currently online (`online_vanished.is_empty()`).
/// - Also mute `AsyncChat` when `prevent_chat` is disabled in config.
fn sync_vanish_listeners(any_vanished: bool, any_online_vanished: bool, prevent_chat: bool) {
    events::set_listening(EventKind::PlayerJoin, any_vanished);
    events::set_listening(EventKind::PlayerQuit, any_online_vanished);
    events::set_listening(EventKind::EntityDamage, any_online_vanished);
    events::set_listening(EventKind::PickupItem, any_online_vanished);
    events::set_listening(EventKind::PlayerPickupArrow, any_online_vanished);
    events::set_listening(EventKind::FoodLevelChange, any_online_vanished);
    events::set_listening(EventKind::ContainerOpen, any_online_vanished);
    events::set_listening(EventKind::AsyncChat, any_online_vanished && prevent_chat);
}

/// `/vanish` toggle for one online subject: the set, the persisted file, the pairings of every viewer
/// without `sv.see`, then the announcements.
fn set_vanished(subject_uuid: &str, subject_name: &str, subject_eid: i32, vanished: bool) {
    let key = normalize_uuid(subject_uuid);
    let (any_vanished, any_online_vanished, prevent_chat) = with_state(|s| {
        if vanished {
            s.vanished.insert(key.clone());
            s.online_vanished.insert(key.clone());
        } else {
            s.vanished.remove(&key);
            s.online_vanished.remove(&key);
            s.vanished_food.remove(&key);
        }
        (!s.vanished.is_empty(), !s.online_vanished.is_empty(), s.config.prevent_chat)
    });
    if vanished {
        seed_vanished_food(&key);
    }
    sync_vanish_listeners(any_vanished, any_online_vanished, prevent_chat);
    persist();
    player::set_hidden_by_default(subject_uuid, vanished);
    for viewer in server::online_players() {
        if !viewer.uuid.eq_ignore_ascii_case(&key) && !can_see(&viewer.name) {
            set_hidden_from(&viewer.name, subject_eid, vanished);
        }
    }
    announce(subject_name, vanished);
    log::log(log::Level::Info, &format!("{subject_name} {}", if vanished { "vanished" } else { "reappeared" }));
}

/// `PlayerJoin`. The host already kept every flagged player out of a newcomer's replay and tracking
/// (`player.set-hidden-by-default`), so a newcomer with `sv.see` gets the vanished players back, and every
/// `sv.see` viewer gets a vanished newcomer back.
fn on_join(uuid: &str) {
    let key = normalize_uuid(uuid);
    let (joiner_vanished, any_online_vanished, any_vanished, prevent_chat) = with_state(|s| {
        let jv = s.vanished.contains(&key);
        if jv {
            s.online_vanished.insert(key.clone());
        }
        (jv, !s.online_vanished.is_empty(), !s.vanished.is_empty(), s.config.prevent_chat)
    });
    if !joiner_vanished && !any_online_vanished {
        return;
    }
    if joiner_vanished {
        sync_vanish_listeners(any_vanished, any_online_vanished, prevent_chat);
        seed_vanished_food(&key);
    }
    let Some(joiner) = server::get_player_info(uuid) else { return };
    let online = server::online_players();
    if can_see(uuid) {
        for w in online.iter().filter(|w| !w.uuid.eq_ignore_ascii_case(&joiner.uuid) && is_vanished_uuid(&w.uuid)) {
            set_hidden_from(uuid, w.eid, false);
        }
    } else if any_online_vanished {
        let task_id = scheduler::run_task_later(JOIN_PERM_RETRY_TICKS);
        with_state(|s| {
            s.pending_see_checks.insert(task_id, uuid.to_string());
        });
    }
    if joiner_vanished {
        let line = real_session_line(&joiner.name, true);
        for v in online.into_iter().filter(|v| !v.uuid.eq_ignore_ascii_case(&joiner.uuid) && can_see(&v.name)) {
            set_hidden_from(&v.name, joiner.eid, false);
            if let Some(text) = &line {
                server::send_chat(&ChatTarget::Player(v.name), text);
            }
        }
    }
}

/// Real silent join/quit announcements for `sv.see` admins: these are real
/// session events, separate from the fake lines sent by a visibility toggle.
fn real_session_line(name: &str, joined: bool) -> Option<String> {
    with_state(|s| {
        if !s.config.announce_real_join_quit_to_admins {
            return None;
        }
        let template = if joined {
            &s.config.admin_silent_join
        } else {
            &s.config.admin_silent_quit
        };
        if template.is_empty() {
            return None;
        }
        Some(legacy_to_json(&fill(template, name)))
    })
}

fn on_quit(uuid: &str) {
    let key = normalize_uuid(uuid);
    let (was_online_vanished, any_vanished, any_online_vanished, prevent_chat) = with_state(|s| {
        let removed = s.online_vanished.remove(&key);
        s.vanished_food.remove(&key);
        (
            removed || s.vanished.contains(&key),
            !s.vanished.is_empty(),
            !s.online_vanished.is_empty(),
            s.config.prevent_chat,
        )
    });
    if !was_online_vanished {
        return;
    }
    sync_vanish_listeners(any_vanished, any_online_vanished, prevent_chat);
    let Some(leaver) = server::get_player_info(uuid) else { return };
    let Some(line) = real_session_line(&leaver.name, false) else { return };
    for v in server::online_players()
        .into_iter()
        .filter(|v| !v.uuid.eq_ignore_ascii_case(&leaver.uuid) && can_see(&v.name))
    {
        server::send_chat(&ChatTarget::Player(v.name), &line);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CommandAction<'a> {
    ToggleSelf,
    ToggleOther(&'a str),
    SetSelf(bool),
    SetOther(&'a str, bool),
    List,
    Reload,
}

fn parse_command<'a>(args: &'a [String]) -> CommandAction<'a> {
    match args.first().map(String::as_str) {
        None => CommandAction::ToggleSelf,
        Some(arg) if arg.eq_ignore_ascii_case("list") => CommandAction::List,
        Some(arg) if arg.eq_ignore_ascii_case("reload") => CommandAction::Reload,
        Some(arg) if arg.eq_ignore_ascii_case("on") => match args.get(1).map(String::as_str) {
            Some(target) => CommandAction::SetOther(target, true),
            None => CommandAction::SetSelf(true),
        },
        Some(arg) if arg.eq_ignore_ascii_case("off") => match args.get(1).map(String::as_str) {
            Some(target) => CommandAction::SetOther(target, false),
            None => CommandAction::SetSelf(false),
        },
        Some(target) => CommandAction::ToggleOther(target),
    }
}

/// `/vanish`, `/v`, `/sv`, `/supervanish`:
/// - `/vanish [on|off]` toggles or sets the sender (`sv.use`)
/// - `/vanish [on|off] <player>` toggles or sets a named player (`sv.others`; target's `sv.notoggle` refuses)
/// - `/vanish list` lists online vanished players (`sv.list` or `sv.see`)
/// - `/vanish reload` reloads `plugins/vanish/config.yml` (`sv.reload`)
fn vanish_command(sender: &CommandSender, args: &[String]) {
    let actor = match sender.kind {
        SenderKind::Player => Some(sender.player.clone().unwrap_or_else(|| sender.name.clone())),
        SenderKind::Console => None,
    };
    let reply = |text: &str| server::send_chat(&chat_target(sender), &plain(text));
    let action = parse_command(args);

    match action {
        CommandAction::List => {
            if let Some(actor_id) = actor.as_deref()
                && !player::has_permission(actor_id, "sv.list")
                && !can_see(actor_id)
            {
                return reply(DENIED);
            }
            let mut names: Vec<String> = server::online_players()
                .into_iter()
                .filter(|p| is_vanished_uuid(&p.uuid))
                .map(|p| p.name)
                .collect();
            names.sort_unstable_by_key(|n| n.to_ascii_lowercase());
            if names.is_empty() {
                reply("No players are currently vanished.");
            } else {
                reply(&format!("Vanished players ({}): {}", names.len(), names.join(", ")));
            }
            return;
        }
        CommandAction::Reload => {
            if let Some(actor_id) = actor.as_deref()
                && !player::has_permission(actor_id, "sv.reload")
            {
                return reply(DENIED);
            }
            let cfg = load_config();
            let (any_vanished, any_online_vanished, prevent_chat) = with_state(|s| {
                s.config = cfg;
                (!s.vanished.is_empty(), !s.online_vanished.is_empty(), s.config.prevent_chat)
            });
            sync_vanish_listeners(any_vanished, any_online_vanished, prevent_chat);
            reply("Vanish configuration reloaded.");
            return;
        }
        _ => {}
    }

    let (target_arg, desired_state): (Option<&str>, Option<bool>) = match action {
        CommandAction::ToggleSelf => (None, None),
        CommandAction::ToggleOther(t) => (Some(t), None),
        CommandAction::SetSelf(want) => (None, Some(want)),
        CommandAction::SetOther(t, want) => (Some(t), Some(want)),
        CommandAction::List | CommandAction::Reload => unreachable!(),
    };

    // `MH-022`: check permission BEFORE looking up any target player so an unprivileged
    // player cannot probe whether a named (or vanished) player is online.
    let actor_is_self_arg = target_arg
        .is_some_and(|n| sender.kind == SenderKind::Player && n.eq_ignore_ascii_case(&sender.name));
    if let Some(actor_id) = actor.as_deref() {
        let needed = if target_arg.is_none() || actor_is_self_arg {
            "sv.use"
        } else {
            "sv.others"
        };
        if !player::has_permission(actor_id, needed) {
            return reply(DENIED);
        }
    }

    let subject = match target_arg {
        None => match actor.as_deref().and_then(server::get_player_info) {
            Some(me) => me,
            None => return reply(NO_PLAYER),
        },
        Some(n) => match server::online_players().into_iter().find(|p| p.name.eq_ignore_ascii_case(n)) {
            Some(p) => p,
            None => return reply(NOT_ONLINE),
        },
    };
    let self_target = actor
        .as_deref()
        .is_some_and(|a| a.eq_ignore_ascii_case(&subject.name) || a.eq_ignore_ascii_case(&subject.uuid));
    if actor.is_some() && !self_target && !subject.op && player::has_permission(&subject.name, "sv.notoggle") {
        return reply(&format!("You're not allowed to change {}'s visibility!", subject.name));
    }
    let was_vanished = is_vanished_uuid(&subject.uuid);
    let next_vanished = desired_state.unwrap_or(!was_vanished);
    if next_vanished == was_vanished {
        if self_target {
            let msg = with_state(|s| {
                if was_vanished {
                    s.config.already_vanished.clone()
                } else {
                    s.config.not_vanished.clone()
                }
            });
            if !msg.is_empty() {
                reply(&fill(&msg, &subject.name));
            }
        } else {
            let state_word = if was_vanished { "already invisible" } else { "already visible" };
            reply(&format!("Player {} is {}!", subject.name, state_word));
        }
        return;
    }
    set_vanished(&subject.uuid, &subject.name, subject.eid, next_vanished);
    if !self_target {
        let template = with_state(|s| if was_vanished { s.config.show_other.clone() } else { s.config.hide_other.clone() });
        reply(&fill(&template, &subject.name));
    }
}

/// Pure tab-completion candidate builder. Never includes vanished players unless `can_see_vanished`.
fn build_tab_completions(
    args: &[String],
    can_use: bool,
    can_others: bool,
    can_list: bool,
    can_reload: bool,
    can_see_vanished: bool,
    online: &[(String, bool)], // (player_name, is_vanished)
) -> Vec<String> {
    let mut out = Vec::new();
    match args.len() {
        0 | 1 => {
            let typed = args.first().map(|s| s.to_ascii_lowercase()).unwrap_or_default();
            if can_use || can_others {
                for sub in ["on", "off"] {
                    if sub.starts_with(&typed) {
                        out.push(sub.to_string());
                    }
                }
            }
            if can_list && "list".starts_with(&typed) {
                out.push("list".to_string());
            }
            if can_reload && "reload".starts_with(&typed) {
                out.push("reload".to_string());
            }
            if can_others {
                for (name, vanished) in online {
                    if (!*vanished || can_see_vanished) && name.to_ascii_lowercase().starts_with(&typed) {
                        out.push(name.clone());
                    }
                }
            }
        }
        2 => {
            if can_others
                && (args[0].eq_ignore_ascii_case("on") || args[0].eq_ignore_ascii_case("off"))
            {
                let typed = args[1].to_ascii_lowercase();
                for (name, vanished) in online {
                    if (!*vanished || can_see_vanished) && name.to_ascii_lowercase().starts_with(&typed) {
                        out.push(name.clone());
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// `ContainerOpen`: a vanished opener's open is silent, and only `sv.see` viewers get its audience.
fn narrow_container_open(e: &mut ContainerOpenEvent) {
    if !is_vanished_uuid(&e.opener) {
        return;
    }
    e.viewers.retain(|v| can_see(v));
    e.silent = true;
}

/// Pure food-drop check against a cached food-level map.
fn check_food_drop(cache: &mut HashMap<String, i32>, player_key: &str, proposed: i32) -> bool {
    let clamped = proposed.clamp(0, 20);
    let current = cache.get(player_key).copied().unwrap_or(20);
    if clamped < current {
        true
    } else {
        cache.insert(player_key.to_string(), clamped);
        false
    }
}

/// Food: a vanished player's food never drops (eating still raises the level).
/// `true` when `proposed` is a drop from the cached food level (zero WIT calls).
fn is_food_drop(player_id: &str, proposed: i32) -> bool {
    let key = normalize_uuid(player_id);
    with_state(|s| check_food_drop(&mut s.vanished_food, &key, proposed))
}

struct Vanish;

impl Guest for Vanish {
    fn on_enable() {
        events::register(EventKind::PlayerJoin, Priority::Normal, false);
        events::register(EventKind::PlayerQuit, Priority::Normal, false);
        events::register(EventKind::EntityDamage, Priority::Normal, false);
        events::register(EventKind::PickupItem, Priority::Normal, false);
        events::register(EventKind::PlayerPickupArrow, Priority::Normal, false);
        events::register(EventKind::FoodLevelChange, Priority::Normal, false);
        events::register(EventKind::ContainerOpen, Priority::Normal, false);
        // `MH-068`: prevent vanished staff from leaking their name in public, team, or spectator
        // chat — runs at `Low` so it cancels before `Normal` game-mode chat listeners.
        events::register(EventKind::AsyncChat, Priority::Low, false);
        let config = load_config();
        let prevent_chat = config.prevent_chat;
        let set = load_set();
        let any_vanished = !set.is_empty();
        for uuid in &set {
            player::set_hidden_by_default(uuid, true);
        }
        let mut online_vanished = HashSet::new();
        let mut vanished_food = HashMap::new();
        if any_vanished {
            for snap in player::online_players() {
                let key = normalize_uuid(&snap.player);
                if set.contains(&key) {
                    vanished_food.insert(key.clone(), snap.food_level);
                    online_vanished.insert(key);
                }
            }
        }
        let any_online_vanished = !online_vanished.is_empty();
        *STATE.lock() = Some(State {
            config,
            vanished: set,
            online_vanished,
            vanished_food,
            pending_see_checks: HashMap::new(),
        });
        sync_vanish_listeners(any_vanished, any_online_vanished, prevent_chat);
    }

    fn on_event(_handler: u32, event: Event) -> Event {
        match event {
            Event::PlayerJoin(e) => {
                on_join(&e.player);
                Event::PlayerJoin(e)
            }
            Event::PlayerQuit(e) => {
                on_quit(&e.player);
                Event::PlayerQuit(e)
            }
            Event::EntityDamage(mut e) => {
                if let EntityRef::Player(pid) = &e.victim {
                    // `/kill` is not an EntityDamageEvent in Bukkit, so `generic_kill` still lands.
                    if e.cause != "minecraft:generic_kill" && is_vanished_uuid(pid) {
                        e.cancelled = true;
                    }
                }
                Event::EntityDamage(e)
            }
            Event::PickupItem(mut e) => {
                if is_vanished_uuid(&e.player) {
                    e.cancelled = true;
                }
                Event::PickupItem(e)
            }
            Event::PlayerPickupArrow(mut e) => {
                if is_vanished_uuid(&e.player) {
                    e.cancelled = true;
                }
                Event::PlayerPickupArrow(e)
            }
            Event::FoodLevelChange(mut e) => {
                if is_vanished_uuid(&e.player) && is_food_drop(&e.player, e.level) {
                    e.cancelled = true;
                }
                Event::FoodLevelChange(e)
            }
            Event::ContainerOpen(mut e) => {
                narrow_container_open(&mut e);
                Event::ContainerOpen(e)
            }
            Event::AsyncChat(mut e) => {
                // `MH-068`: keep vanished staff private by blocking accidental public chat.
                if is_vanished_uuid(&e.player) {
                    let msg = with_state(|s| {
                        s.config.prevent_chat.then(|| s.config.chat_blocked_message.clone())
                    });
                    if let Some(msg) = msg {
                        e.cancelled = true;
                        if !msg.is_empty() {
                            server::send_chat(
                                &ChatTarget::Player(e.player.clone()),
                                &legacy_to_json(&msg),
                            );
                        }
                    }
                }
                Event::AsyncChat(e)
            }
            other => other,
        }
    }

    fn on_command(sender: CommandSender, name: String, args: Vec<String>) -> bool {
        if !matches!(name.as_str(), "vanish" | "v" | "sv" | "supervanish") {
            return false;
        }
        vanish_command(&sender, &args);
        true
    }

    fn on_task(task: u32) {
        let Some(uuid) = with_state(|s| s.pending_see_checks.remove(&task)) else {
            return;
        };
        if server::get_player_info(&uuid).is_none() || !can_see(&uuid) {
            return;
        }
        let online = server::online_players();
        for w in online.iter().filter(|w| w.uuid != uuid && is_vanished_uuid(&w.uuid)) {
            set_hidden_from(&uuid, w.eid, false);
        }
    }

    fn on_disable() {
        let tasks = with_state(|s| {
            s.pending_see_checks.drain().map(|(id, _)| id).collect::<Vec<_>>()
        });
        for id in tasks {
            scheduler::cancel_task(id);
        }
    }

    fn on_tab_complete(sender: CommandSender, label: String, args: Vec<String>) -> Vec<String> {
        if !matches!(label.to_ascii_lowercase().as_str(), "vanish" | "v" | "sv" | "supervanish") {
            return Vec::new();
        }
        let (can_use, can_others, can_list, can_reload, can_see_vanished) = match sender.kind {
            SenderKind::Console => (true, true, true, true, true),
            SenderKind::Player => {
                let id = sender.player.as_deref().unwrap_or(&sender.name);
                let see = can_see(id);
                (
                    player::has_permission(id, "sv.use"),
                    player::has_permission(id, "sv.others"),
                    see || player::has_permission(id, "sv.list"),
                    player::has_permission(id, "sv.reload"),
                    see,
                )
            }
        };
        let online: Vec<(String, bool)> = if can_others {
            server::online_players()
                .into_iter()
                .map(|p| {
                    let vanished = is_vanished_uuid(&p.uuid);
                    (p.name, vanished)
                })
                .collect()
        } else {
            Vec::new()
        };
        build_tab_completions(&args, can_use, can_others, can_list, can_reload, can_see_vanished, &online)
    }
}

bindings::export!(Vanish with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_partial_yaml() {
        let def = Config::default();
        assert!(def.prevent_chat);
        assert!(def.broadcast_fake_quit);
        assert!(def.broadcast_fake_join);
        assert!(def.announce_to_admins);
        assert!(def.announce_real_join_quit_to_admins);

        let partial: Config = serde_yaml::from_str("prevent_chat: false\nfake_quit: '&7%p% left'\n").unwrap();
        assert!(!partial.prevent_chat);
        assert_eq!(partial.fake_quit, "&7%p% left");
        assert_eq!(partial.fake_join, def.fake_join);
    }

    #[test]
    fn parse_vanished_set_filters_malformed_and_normalizes_case() {
        let raw = "\
550E8400-E29B-41D4-A716-446655440000
not-a-uuid

  123e4567-e89b-12d3-a456-426614174000  
zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz
";
        let set = parse_vanished_set(raw);
        assert_eq!(set.len(), 2);
        assert!(set.contains("550e8400-e29b-41d4-a716-446655440000"));
        assert!(set.contains("123e4567-e89b-12d3-a456-426614174000"));
    }

    #[test]
    fn plain_strips_legacy_codes_only() {
        assert_eq!(plain("&aPlayer &eSteve&a is now invisible!"), "Player Steve is now invisible!");
        assert_eq!(plain("A & B &z &LBold"), "A & B &z Bold");
    }

    #[test]
    fn fill_substitutes_player_name() {
        assert_eq!(fill("&e%p% left (%p%)", "Alex"), "&eAlex left (Alex)");
    }

    #[test]
    fn parse_command_variants() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_command(&s(&[])), CommandAction::ToggleSelf);
        assert_eq!(parse_command(&s(&["Steve"])), CommandAction::ToggleOther("Steve"));
        assert_eq!(parse_command(&s(&["on"])), CommandAction::SetSelf(true));
        assert_eq!(parse_command(&s(&["OFF"])), CommandAction::SetSelf(false));
        assert_eq!(parse_command(&s(&["on", "Alex"])), CommandAction::SetOther("Alex", true));
        assert_eq!(parse_command(&s(&["off", "Alex"])), CommandAction::SetOther("Alex", false));
        assert_eq!(parse_command(&s(&["List"])), CommandAction::List);
        assert_eq!(parse_command(&s(&["RELOAD"])), CommandAction::Reload);
    }

    #[test]
    fn food_drop_cancels_drops_and_allows_eating() {
        let mut cache = HashMap::new();
        cache.insert("u1".into(), 14);
        assert!(check_food_drop(&mut cache, "u1", 13));
        assert_eq!(cache["u1"], 14);
        assert!(!check_food_drop(&mut cache, "u1", 18));
        assert_eq!(cache["u1"], 18);
        assert!(check_food_drop(&mut cache, "u1", 17));
        assert!(!check_food_drop(&mut cache, "u1", 25)); // clamped to 20
        assert_eq!(cache["u1"], 20);
    }

    #[test]
    fn tab_complete_never_leaks_vanished_players_without_sv_see() {
        let online = vec![
            ("Alice".to_string(), false),
            ("HiddenStaff".to_string(), true),
        ];
        // Has sv.others but NOT sv.see -> HiddenStaff must NOT appear
        let res = build_tab_completions(&["".into()], true, true, false, false, false, &online);
        assert!(res.contains(&"on".to_string()));
        assert!(res.contains(&"off".to_string()));
        assert!(res.contains(&"Alice".to_string()));
        assert!(!res.contains(&"HiddenStaff".to_string()));
        assert!(!res.contains(&"list".to_string()));
        assert!(!res.contains(&"reload".to_string()));

        // Has sv.others AND sv.see -> HiddenStaff appears
        let res_see = build_tab_completions(&["h".into()], true, true, true, true, true, &online);
        assert_eq!(res_see, vec!["HiddenStaff".to_string()]);

        // Second argument after `on` also respects sv.see
        let res2 = build_tab_completions(&["on".into(), "".into()], true, true, false, false, false, &online);
        assert_eq!(res2, vec!["Alice".to_string()]);
    }
}
