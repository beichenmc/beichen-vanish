//! `vanish` — Independent Rust/WASM visibility plugin for BeichenMC (`/vanish`, `/v`, `/sv`, `/supervanish`, `/vanish-list`, `/vanish-show`).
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
//! (`default: op`); an explicit deny (`explicit-permission == false`) always wins over grants
//! and OP. `sv.notoggle` defaults to `false` in the manifest, so only an explicit grant
//! protects a target — including an operator target. `/vanish show` / `/vanish-show` toggles
//! whether the sender (with `sv.see`) currently sees vanished players, session-scoped.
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

const PREFIX: &str = "&a[Vanish] ";
const NOT_ONLINE: &str = "&cThat player is not online!";
const DENIED: &str = "&cDenied access! You are not allowed to do this.";
const NO_PLAYER: &str = "&cYou must be a player to execute this command!";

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
            admin_vanish: "&a[Vanish] %p% vanished.".into(),
            admin_reappear: "&a[Vanish] %p% reappeared.".into(),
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
            admin_silent_join: "&a[Vanish] %p% joined silently.".into(),
            admin_silent_quit: "&a[Vanish] %p% left silently.".into(),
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
    /// Per-viewer `/vanish-show` overrides by lowercase UUID. Only `false`
    /// is stored (a viewer with `sv.see` hiding vanished players from
    /// themselves); removing the entry restores permission-based sight.
    /// Session-scoped: dropped on quit.
    see_override: HashMap<String, bool>,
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
        see_override: HashMap::new(),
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

/// Permission verdict with explicit-deny precedence: an explicit `false`
/// from the permission backend wins over grants, defaults and OP.
fn perm_granted(viewer: &str, node: &str) -> bool {
    granted(player::explicit_permission(viewer, node), player::has_permission(viewer, node))
}

/// Pure explicit-deny precedence over a tri-state verdict + boolean answer.
fn granted(explicit: Option<bool>, has: bool) -> bool {
    explicit != Some(false) && has
}

/// Pure effective sight: a stored `false` override hides vanished players
/// from the viewer; sight otherwise follows the (explicit-deny aware)
/// `sv.see` verdict, so revoking the permission mid-session takes effect.
fn effective_see(perm: bool, override_: Option<bool>) -> bool {
    perm && override_ != Some(false)
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// Look up a viewer's `/vanish-show` override without triggering host calls when
/// the map is empty or when `viewer` is already a UUID (hit or miss). Only a
/// player-name lookup against a non-empty override map calls `resolve_name_to_uuid`.
fn lookup_see_override(
    overrides: &HashMap<String, bool>,
    viewer: &str,
    resolve_name_to_uuid: impl FnOnce(&str) -> Option<String>,
) -> Option<bool> {
    if overrides.is_empty() {
        return None;
    }
    let key = normalize_uuid(viewer);
    if let Some(&v) = overrides.get(&key) {
        return Some(v);
    }
    if is_uuid(&key) {
        return None;
    }
    let uuid = resolve_name_to_uuid(viewer)?;
    overrides.get(&normalize_uuid(&uuid)).copied()
}

fn see_override_for(viewer: &str) -> Option<bool> {
    let (ans, needed_lookup) = with_state(|s| {
        let mut needed_lookup = false;
        let ans = lookup_see_override(&s.see_override, viewer, |_| {
            needed_lookup = true;
            None
        });
        (ans, needed_lookup)
    });
    if !needed_lookup {
        return ans;
    }
    let uuid = server::get_player_info(viewer).map(|p| normalize_uuid(&p.uuid))?;
    with_state(|s| s.see_override.get(&uuid).copied())
}

/// `sv.see`: may this viewer see vanished players (honoring `/vanish-show`).
fn can_see(viewer: &str) -> bool {
    effective_see(perm_granted(viewer, "sv.see"), see_override_for(viewer))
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

/// Format a hardcoded vanish command reply with the clean-room `&a[Vanish] ` prefix.
fn prefixed_legacy_json(src: &str) -> String {
    if src.starts_with(PREFIX) {
        legacy_to_json(src)
    } else {
        legacy_to_json(&format!("{PREFIX}{src}"))
    }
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
        let line = if cfg.announce_to_admins && can_see(&other.uuid) { &admin_text } else { &fake_text };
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

#[derive(Debug, PartialEq, Eq)]
struct ListenerMask {
    join: bool,
    quit: bool,
    gameplay: bool,
    chat: bool,
}

/// Pure listener-activation policy:
/// - `PlayerJoin` stays enabled whenever `vanished` is non-empty so vanished staff re-hide on join.
/// - `PlayerQuit` stays enabled whenever any vanished player is online OR any viewer holds a
///   session-scoped `/vanish-show` override (`!see_override.is_empty()`), so overrides always
///   clear on disconnect even when 0 vanished players are online.
/// - The 5 gameplay events stay muted while 0 vanished players are online.
/// - `AsyncChat` stays enabled only while at least one vanished player is online and `prevent_chat`
///   is enabled.
fn compute_listeners(
    any_vanished: bool,
    any_online_vanished: bool,
    any_see_override: bool,
    prevent_chat: bool,
) -> ListenerMask {
    ListenerMask {
        join: any_vanished,
        quit: any_online_vanished || any_see_override,
        gameplay: any_online_vanished,
        chat: any_online_vanished && prevent_chat,
    }
}

fn sync_vanish_listeners(
    any_vanished: bool,
    any_online_vanished: bool,
    any_see_override: bool,
    prevent_chat: bool,
) {
    let mask = compute_listeners(any_vanished, any_online_vanished, any_see_override, prevent_chat);
    events::set_listening(EventKind::PlayerJoin, mask.join);
    events::set_listening(EventKind::PlayerQuit, mask.quit);
    events::set_listening(EventKind::EntityDamage, mask.gameplay);
    events::set_listening(EventKind::PickupItem, mask.gameplay);
    events::set_listening(EventKind::PlayerPickupArrow, mask.gameplay);
    events::set_listening(EventKind::FoodLevelChange, mask.gameplay);
    events::set_listening(EventKind::ContainerOpen, mask.gameplay);
    events::set_listening(EventKind::AsyncChat, mask.chat);
}

/// `/vanish` toggle for one online subject: the set, the persisted file, the pairings of every viewer
/// without `sv.see`, then the announcements.
fn set_vanished(subject_uuid: &str, subject_name: &str, subject_eid: i32, vanished: bool) {
    let key = normalize_uuid(subject_uuid);
    let (any_vanished, any_online_vanished, any_see_override, prevent_chat) = with_state(|s| {
        if vanished {
            s.vanished.insert(key.clone());
            s.online_vanished.insert(key.clone());
        } else {
            s.vanished.remove(&key);
            s.online_vanished.remove(&key);
            s.vanished_food.remove(&key);
        }
        (
            !s.vanished.is_empty(),
            !s.online_vanished.is_empty(),
            !s.see_override.is_empty(),
            s.config.prevent_chat,
        )
    });
    if vanished {
        seed_vanished_food(&key);
    }
    sync_vanish_listeners(any_vanished, any_online_vanished, any_see_override, prevent_chat);
    persist();
    player::set_hidden_by_default(subject_uuid, vanished);
    for viewer in server::online_players() {
        if !viewer.uuid.eq_ignore_ascii_case(&key) && !can_see(&viewer.uuid) {
            set_hidden_from(&viewer.uuid, subject_eid, vanished);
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
    let (joiner_vanished, any_online_vanished, any_vanished, any_see_override, prevent_chat) = with_state(|s| {
        let jv = s.vanished.contains(&key);
        if jv {
            s.online_vanished.insert(key.clone());
        }
        (
            jv,
            !s.online_vanished.is_empty(),
            !s.vanished.is_empty(),
            !s.see_override.is_empty(),
            s.config.prevent_chat,
        )
    });
    if !joiner_vanished && !any_online_vanished {
        return;
    }
    if joiner_vanished {
        sync_vanish_listeners(any_vanished, any_online_vanished, any_see_override, prevent_chat);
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
        for v in online.into_iter().filter(|v| !v.uuid.eq_ignore_ascii_case(&joiner.uuid) && can_see(&v.uuid)) {
            set_hidden_from(&v.uuid, joiner.eid, false);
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
    let (was_online_vanished, removed_override, any_vanished, any_online_vanished, any_see_override, prevent_chat) =
        with_state(|s| {
            let removed_override = s.see_override.remove(&key).is_some();
            let removed = s.online_vanished.remove(&key);
            s.vanished_food.remove(&key);
            (
                removed || s.vanished.contains(&key),
                removed_override,
                !s.vanished.is_empty(),
                !s.online_vanished.is_empty(),
                !s.see_override.is_empty(),
                s.config.prevent_chat,
            )
        });
    if was_online_vanished || removed_override {
        sync_vanish_listeners(any_vanished, any_online_vanished, any_see_override, prevent_chat);
    }
    if !was_online_vanished {
        return;
    }
    let Some(leaver) = server::get_player_info(uuid) else { return };
    let Some(line) = real_session_line(&leaver.name, false) else { return };
    for v in server::online_players()
        .into_iter()
        .filter(|v| !v.uuid.eq_ignore_ascii_case(&leaver.uuid) && can_see(&v.uuid))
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
    /// `/vanish show [on|off]` / `/vanish-show [on|off]`: toggle whether the
    /// sender sees vanished players (`None` in the bool = toggle).
    See(Option<bool>),
}

fn parse_command<'a>(args: &'a [String]) -> CommandAction<'a> {
    match args.first().map(String::as_str) {
        None => CommandAction::ToggleSelf,
        Some(arg) if arg.eq_ignore_ascii_case("list") => CommandAction::List,
        Some(arg) if arg.eq_ignore_ascii_case("reload") => CommandAction::Reload,
        Some(arg) if arg.eq_ignore_ascii_case("show") => {
            match args.get(1).map(String::as_str) {
                Some(v) if v.eq_ignore_ascii_case("on") => CommandAction::See(Some(true)),
                Some(v) if v.eq_ignore_ascii_case("off") => CommandAction::See(Some(false)),
                _ => CommandAction::See(None),
            }
        }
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

/// `/vanish list` and the standalone `/vanish-list` root (`sv.list` or `sv.see`).
fn list_command(sender: &CommandSender) {
    let reply = |text: &str| server::send_chat(&chat_target(sender), &prefixed_legacy_json(text));
    let actor = match sender.kind {
        SenderKind::Player => Some(sender.player.clone().unwrap_or_else(|| sender.name.clone())),
        SenderKind::Console => None,
    };
    if let Some(actor_id) = actor.as_deref()
        && !perm_granted(actor_id, "sv.list")
        && !perm_granted(actor_id, "sv.see")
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
        reply("&eNo players are currently vanished.");
    } else {
        reply(&format!("&aVanished players (&e{}&a): &f{}", names.len(), names.join("&a, &f")));
    }
}

/// `/vanish show [on|off]` and the standalone `/vanish-show [on|off]` roots:
/// toggle whether the sender sees vanished players (`sv.see` required; the
/// override is session-scoped and never grants sight the permission denies).
fn see_command(sender: &CommandSender, want: Option<bool>) {
    let reply = |text: &str| server::send_chat(&chat_target(sender), &prefixed_legacy_json(text));
    let actor_id = match sender.kind {
        SenderKind::Player => sender.player.clone().unwrap_or_else(|| sender.name.clone()),
        SenderKind::Console => return reply(NO_PLAYER),
    };
    if !perm_granted(&actor_id, "sv.see") {
        return reply(DENIED);
    }
    let Some(info) = server::get_player_info(&actor_id) else {
        return reply(NO_PLAYER);
    };
    let key = normalize_uuid(&info.uuid);
    let current_override = with_state(|s| s.see_override.get(&key).copied());
    let next = want.unwrap_or(!effective_see(true, current_override));
    let (any_vanished, any_online_vanished, any_see_override, prevent_chat) = with_state(|s| {
        if next {
            s.see_override.remove(&key);
        } else {
            s.see_override.insert(key.clone(), false);
        }
        (
            !s.vanished.is_empty(),
            !s.online_vanished.is_empty(),
            !s.see_override.is_empty(),
            s.config.prevent_chat,
        )
    });
    sync_vanish_listeners(any_vanished, any_online_vanished, any_see_override, prevent_chat);
    for w in server::online_players()
        .into_iter()
        .filter(|w| !w.uuid.eq_ignore_ascii_case(&info.uuid) && is_vanished_uuid(&w.uuid))
    {
        set_hidden_from(&info.uuid, w.eid, !next);
    }
    reply(if next {
        "&aYou will now see vanished players."
    } else {
        "&eYou will no longer see vanished players."
    });
}

/// `/vanish`, `/v`, `/sv`, `/supervanish`:
/// - `/vanish [on|off]` toggles or sets the sender (`sv.use`)
/// - `/vanish [on|off] <player>` toggles or sets a named player (`sv.others`; target's `sv.notoggle` refuses)
/// - `/vanish list` lists online vanished players (`sv.list` or `sv.see`)
/// - `/vanish show [on|off]` toggles whether the sender sees vanished players (`sv.see`)
/// - `/vanish reload` reloads `plugins/vanish/config.yml` (`sv.reload`)
fn vanish_command(sender: &CommandSender, args: &[String]) {
    let actor = match sender.kind {
        SenderKind::Player => Some(sender.player.clone().unwrap_or_else(|| sender.name.clone())),
        SenderKind::Console => None,
    };
    let reply = |text: &str| server::send_chat(&chat_target(sender), &prefixed_legacy_json(text));
    let reply_cfg = |text: &str| server::send_chat(&chat_target(sender), &legacy_to_json(text));
    let action = parse_command(args);

    match action {
        CommandAction::List => {
            list_command(sender);
            return;
        }
        CommandAction::See(want) => {
            see_command(sender, want);
            return;
        }
        CommandAction::Reload => {
            if let Some(actor_id) = actor.as_deref() && !perm_granted(actor_id, "sv.reload") {
                return reply(DENIED);
            }
            let cfg = load_config();
            let (any_vanished, any_online_vanished, any_see_override, prevent_chat) = with_state(|s| {
                s.config = cfg;
                (
                    !s.vanished.is_empty(),
                    !s.online_vanished.is_empty(),
                    !s.see_override.is_empty(),
                    s.config.prevent_chat,
                )
            });
            sync_vanish_listeners(any_vanished, any_online_vanished, any_see_override, prevent_chat);
            reply("&aVanish configuration reloaded.");
            return;
        }
        _ => {}
    }

    let (target_arg, desired_state): (Option<&str>, Option<bool>) = match action {
        CommandAction::ToggleSelf => (None, None),
        CommandAction::ToggleOther(t) => (Some(t), None),
        CommandAction::SetSelf(want) => (None, Some(want)),
        CommandAction::SetOther(t, want) => (Some(t), Some(want)),
        CommandAction::List | CommandAction::Reload | CommandAction::See(_) => unreachable!(),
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
        if !perm_granted(actor_id, needed) {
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
    let was_vanished = is_vanished_uuid(&subject.uuid);
    let sender_has_see = actor.is_none()
        || self_target
        || !was_vanished
        || actor.as_deref().is_some_and(|a| perm_granted(a, "sv.see"));
    if hides_vanished_target(actor.is_none(), self_target, was_vanished, sender_has_see) {
        return reply(NOT_ONLINE);
    }
    // An explicit `sv.notoggle` grant protects the target even when the
    // target is an operator; OP alone grants no such protection (the node
    // defaults to `false` in the manifest).
    if actor.is_some() && !self_target && perm_granted(&subject.uuid, "sv.notoggle") {
        return reply(&format!("&cYou're not allowed to change &e{}&c's visibility!", subject.name));
    }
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
                reply_cfg(&fill(&msg, &subject.name));
            }
        } else {
            let state_word = if was_vanished { "already invisible" } else { "already visible" };
            reply(&format!("&ePlayer &f{} &eis {}!", subject.name, state_word));
        }
        return;
    }
    set_vanished(&subject.uuid, &subject.name, subject.eid, next_vanished);
    if !self_target {
        let template = with_state(|s| if was_vanished { s.config.show_other.clone() } else { s.config.hide_other.clone() });
        reply_cfg(&fill(&template, &subject.name));
    }
}

/// Whether `/vanish <target>` must treat a vanished non-self target as offline
/// so a sender with `sv.others` alone (without `sv.see`) cannot probe or act on
/// a vanished player's online presence.
fn hides_vanished_target(is_console: bool, self_target: bool, target_vanished: bool, sender_has_see: bool) -> bool {
    !is_console && !self_target && target_vanished && !sender_has_see
}

/// Pure tab-completion candidate builder. Never includes vanished players unless `can_see_vanished`.
fn build_tab_completions(
    args: &[String],
    can_use: bool,
    can_others: bool,
    can_list: bool,
    can_reload: bool,
    can_see_vanished: bool,
    can_show: bool,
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
            if can_show && "show".starts_with(&typed) {
                out.push("show".to_string());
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
            if can_show && args[0].eq_ignore_ascii_case("show") {
                let typed = args[1].to_ascii_lowercase();
                for sub in ["on", "off"] {
                    if sub.starts_with(&typed) {
                        out.push(sub.to_string());
                    }
                }
            } else if can_others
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
            see_override: HashMap::new(),
        });
        sync_vanish_listeners(any_vanished, any_online_vanished, false, prevent_chat);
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
        match name.to_ascii_lowercase().as_str() {
            "vanish" | "v" | "sv" | "supervanish" => {
                vanish_command(&sender, &args);
                true
            }
            "vanish-list" => {
                list_command(&sender);
                true
            }
            "vanish-show" => {
                let want = match args.first().map(String::as_str) {
                    Some(v) if v.eq_ignore_ascii_case("on") => Some(true),
                    Some(v) if v.eq_ignore_ascii_case("off") => Some(false),
                    _ => None,
                };
                see_command(&sender, want);
                true
            }
            _ => false,
        }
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
        let label_lc = label.to_ascii_lowercase();
        if label_lc == "vanish-list" {
            return Vec::new();
        }
        if label_lc == "vanish-show" {
            let allowed = match sender.kind {
                SenderKind::Console => true,
                SenderKind::Player => {
                    let id = sender.player.as_deref().unwrap_or(&sender.name);
                    perm_granted(id, "sv.see")
                }
            };
            if !allowed || args.len() > 1 {
                return Vec::new();
            }
            let typed = args.first().map(|s| s.to_ascii_lowercase()).unwrap_or_default();
            return ["on", "off"]
                .into_iter()
                .filter(|sub| sub.starts_with(&typed))
                .map(String::from)
                .collect();
        }
        if !matches!(label_lc.as_str(), "vanish" | "v" | "sv" | "supervanish") {
            return Vec::new();
        }
        let (can_use, can_others, can_list, can_reload, can_see_vanished, can_show) = match sender.kind {
            SenderKind::Console => (true, true, true, true, true, true),
            SenderKind::Player => {
                let id = sender.player.as_deref().unwrap_or(&sender.name);
                let has_see = perm_granted(id, "sv.see");
                let can_see_vanished = effective_see(has_see, see_override_for(id));
                (
                    perm_granted(id, "sv.use"),
                    perm_granted(id, "sv.others"),
                    has_see || perm_granted(id, "sv.list"),
                    perm_granted(id, "sv.reload"),
                    can_see_vanished,
                    has_see,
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
        build_tab_completions(
            &args,
            can_use,
            can_others,
            can_list,
            can_reload,
            can_see_vanished,
            can_show,
            &online,
        )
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
    fn prefixed_legacy_json_preserves_colors_and_avoids_double_prefix() {
        let json = prefixed_legacy_json("&cThat player is not online!");
        assert!(json.contains("[Vanish] "), "expected [Vanish] prefix in {json}");
        assert!(json.contains("\"green\""), "expected green prefix in {json}");
        assert!(json.contains("\"red\""), "expected red error in {json}");
        let already = prefixed_legacy_json("&a[Vanish] &eSteve");
        assert_eq!(already.matches("[Vanish]").count(), 1, "must not double-prefix {already}");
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
        assert_eq!(parse_command(&s(&["show"])), CommandAction::See(None));
        assert_eq!(parse_command(&s(&["SHOW", "on"])), CommandAction::See(Some(true)));
        assert_eq!(parse_command(&s(&["show", "off"])), CommandAction::See(Some(false)));
    }

    #[test]
    fn explicit_deny_and_sight_override_semantics() {
        // Explicit deny wins over any boolean grant answer (incl. OP defaults).
        assert!(!granted(Some(false), true));
        assert!(!granted(Some(false), false));
        assert!(granted(Some(true), true));
        assert!(granted(None, true));
        assert!(!granted(None, false));
        // Sight follows permission; a stored false override hides even with
        // permission, and revoking permission hides regardless of override.
        assert!(effective_see(true, None));
        assert!(!effective_see(true, Some(false)));
        assert!(effective_see(true, Some(true)));
        assert!(!effective_see(false, None));
        assert!(!effective_see(false, Some(true)));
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
        // Has sv.others but NOT sv.see -> HiddenStaff must NOT appear, and
        // `show` is not offered without sight rights.
        let res = build_tab_completions(&["".into()], true, true, false, false, false, false, &online);
        assert!(res.contains(&"on".to_string()));
        assert!(res.contains(&"off".to_string()));
        assert!(res.contains(&"Alice".to_string()));
        assert!(!res.contains(&"HiddenStaff".to_string()));
        assert!(!res.contains(&"list".to_string()));
        assert!(!res.contains(&"reload".to_string()));
        assert!(!res.contains(&"show".to_string()));

        // Has sv.others AND sv.see -> HiddenStaff appears, `show` offered.
        let res_see = build_tab_completions(&["h".into()], true, true, true, true, true, true, &online);
        assert_eq!(res_see, vec!["HiddenStaff".to_string()]);
        let res_show = build_tab_completions(&["s".into()], true, true, true, true, true, true, &online);
        assert!(res_show.contains(&"show".to_string()));
        let res_show_arg =
            build_tab_completions(&["show".into(), "".into()], true, true, false, false, false, true, &online);
        assert_eq!(res_show_arg, vec!["on".to_string(), "off".to_string()]);

        // Second argument after `on` also respects sv.see
        let res2 = build_tab_completions(&["on".into(), "".into()], true, true, false, false, false, false, &online);
        assert_eq!(res2, vec!["Alice".to_string()]);
    }

    #[test]
    fn see_override_lookup_never_scans_roster_for_empty_map_or_uuid_keys() {
        let empty: HashMap<String, bool> = HashMap::new();
        // Empty override map: even a player name returns None in O(1) without calling resolver.
        assert_eq!(
            lookup_see_override(&empty, "Steve", |_| panic!("must not resolve when map is empty")),
            None
        );

        let uuid_a = "550e8400-e29b-41d4-a716-446655440000";
        let uuid_b = "123e4567-e89b-12d3-a456-426614174000";
        let mut map = HashMap::new();
        map.insert(uuid_a.to_string(), false);

        // UUID hit (case-insensitive) -> returns Some(false) without calling resolver.
        assert_eq!(
            lookup_see_override(&map, "550E8400-E29B-41D4-A716-446655440000", |_| {
                panic!("must not resolve on UUID hit")
            }),
            Some(false)
        );
        // UUID miss -> returns None without calling resolver (prevents O(players^2) scans).
        assert_eq!(
            lookup_see_override(&map, uuid_b, |_| panic!("must not resolve on UUID miss")),
            None
        );
        // Non-UUID name against non-empty map -> resolves via single callback.
        let mut called = 0;
        assert_eq!(
            lookup_see_override(&map, "Alice", |name| {
                called += 1;
                (name == "Alice").then(|| uuid_a.to_string())
            }),
            Some(false)
        );
        assert_eq!(called, 1);
    }

    #[test]
    fn player_quit_listener_stays_active_for_see_override_with_zero_vanished_players() {
        // 0 vanished players online, 0 overrides -> quit listener muted.
        let idle = compute_listeners(false, false, false, true);
        assert!(!idle.quit);
        assert!(!idle.gameplay);
        assert!(!idle.chat);

        // 0 vanished players online, 1 viewer with `/vanish-show off` -> PlayerQuit MUST stay enabled
        // while gameplay/chat events stay muted, so the session override is cleared on quit.
        let mut overrides: HashMap<String, bool> = HashMap::new();
        let staff = "550e8400-e29b-41d4-a716-446655440000";
        overrides.insert(staff.to_string(), false);
        let active = compute_listeners(false, false, !overrides.is_empty(), true);
        assert!(active.quit, "PlayerQuit must remain active while see_override is non-empty");
        assert!(!active.gameplay);
        assert!(!active.chat);

        // On quit, override is removed and PlayerQuit can be muted again.
        assert!(overrides.remove(staff).is_some());
        let after_quit = compute_listeners(false, false, !overrides.is_empty(), true);
        assert!(!after_quit.quit);
    }

    #[test]
    fn vanish_other_hides_vanished_target_when_sender_lacks_sv_see() {
        // Player with sv.others but WITHOUT sv.see targeting a vanished player -> hidden as offline!
        assert!(hides_vanished_target(false, false, true, false));
        // With sv.see -> visible, allowed to toggle.
        assert!(!hides_vanished_target(false, false, true, true));
        // Non-vanished target -> visible even without sv.see.
        assert!(!hides_vanished_target(false, false, false, false));
        // Self-target -> never hidden from self.
        assert!(!hides_vanished_target(false, true, true, false));
        // Console -> never hidden.
        assert!(!hides_vanished_target(true, false, true, false));
    }

    #[test]
    fn default_admin_templates_are_english_and_clean_room() {
        let def = Config::default();
        for tmpl in [&def.admin_vanish, &def.admin_reappear, &def.admin_silent_join, &def.admin_silent_quit] {
            assert!(tmpl.starts_with("&a[Vanish] "), "unexpected prefix in {tmpl:?}");
            assert!(!tmpl.contains("[SV]"), "legacy branding leaked in {tmpl:?}");
        }
    }
}
