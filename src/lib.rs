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
use bindings::beichenmc::plugin::{log, player, server, storage};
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
}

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
    });
    f(state)
}

fn is_vanished_uuid(uuid: &str) -> bool {
    with_state(|s| s.vanished.contains(uuid))
}

fn seed_vanished_food(uuid: &str) {
    if let Some(snap) = player::online_players().into_iter().find(|p| p.player == uuid) {
        with_state(|s| {
            s.vanished_food.insert(uuid.to_string(), snap.food_level);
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

/// Load the persisted set: one UUID per line; blank or malformed lines are skipped.
fn load_set() -> BTreeSet<String> {
    let Some(bytes) = storage::read_file(SET_FILE) else { return BTreeSet::new() };
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| l.len() == 36 && l.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .collect()
}

/// Performance gate:
/// - Keep `PlayerJoin` listening whenever `vanished` is non-empty so vanished staff re-hide on join.
/// - Mute `PlayerQuit` and all 6 hot gameplay events (`EntityDamage`, `PickupItem`,
///   `PlayerPickupArrow`, `FoodLevelChange`, `ContainerOpen`, `AsyncChat`) whenever 0 vanished
///   players are currently online (`online_vanished.is_empty()`).
fn sync_vanish_listeners(any_vanished: bool, any_online_vanished: bool) {
    events::set_listening(EventKind::PlayerJoin, any_vanished);
    events::set_listening(EventKind::PlayerQuit, any_online_vanished);
    events::set_listening(EventKind::EntityDamage, any_online_vanished);
    events::set_listening(EventKind::PickupItem, any_online_vanished);
    events::set_listening(EventKind::PlayerPickupArrow, any_online_vanished);
    events::set_listening(EventKind::FoodLevelChange, any_online_vanished);
    events::set_listening(EventKind::ContainerOpen, any_online_vanished);
    events::set_listening(EventKind::AsyncChat, any_online_vanished);
}

/// `/vanish` toggle for one online subject: the set, the persisted file, the pairings of every viewer
/// without `sv.see`, then the announcements.
fn set_vanished(subject_uuid: &str, subject_name: &str, subject_eid: i32, vanished: bool) {
    let (any_vanished, any_online_vanished) = with_state(|s| {
        if vanished {
            s.vanished.insert(subject_uuid.to_string());
            s.online_vanished.insert(subject_uuid.to_string());
        } else {
            s.vanished.remove(subject_uuid);
            s.online_vanished.remove(subject_uuid);
            s.vanished_food.remove(subject_uuid);
        }
        (!s.vanished.is_empty(), !s.online_vanished.is_empty())
    });
    if vanished {
        seed_vanished_food(subject_uuid);
    }
    sync_vanish_listeners(any_vanished, any_online_vanished);
    persist();
    player::set_hidden_by_default(subject_uuid, vanished);
    for viewer in server::online_players() {
        if viewer.uuid != subject_uuid && !can_see(&viewer.name) {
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
    let (joiner_vanished, any_online_vanished, any_vanished) = with_state(|s| {
        let jv = s.vanished.contains(uuid);
        if jv {
            s.online_vanished.insert(uuid.to_string());
        }
        (jv, !s.online_vanished.is_empty(), !s.vanished.is_empty())
    });
    if !joiner_vanished && !any_online_vanished {
        return;
    }
    if joiner_vanished {
        sync_vanish_listeners(any_vanished, any_online_vanished);
        seed_vanished_food(uuid);
    }
    let Some(joiner) = server::get_player_info(uuid) else { return };
    let online = server::online_players();
    if can_see(uuid) {
        for w in online.iter().filter(|w| w.uuid != joiner.uuid && is_vanished_uuid(&w.uuid)) {
            set_hidden_from(uuid, w.eid, false);
        }
    }
    if joiner_vanished {
        let line = real_session_line(&joiner.name, true);
        for v in online.into_iter().filter(|v| v.uuid != joiner.uuid && can_see(&v.name)) {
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
    with_state(|s| s.config.announce_real_join_quit_to_admins).then(|| {
        let template = if joined { "&a[SV] %p% entró en silencio." } else { "&a[SV] %p% salió en silencio." };
        legacy_to_json(&fill(template, name))
    })
}

fn on_quit(uuid: &str) {
    let (was_online_vanished, any_vanished, any_online_vanished) = with_state(|s| {
        let removed = s.online_vanished.remove(uuid);
        s.vanished_food.remove(uuid);
        (removed || s.vanished.contains(uuid), !s.vanished.is_empty(), !s.online_vanished.is_empty())
    });
    if !was_online_vanished {
        return;
    }
    sync_vanish_listeners(any_vanished, any_online_vanished);
    let Some(leaver) = server::get_player_info(uuid) else { return };
    let Some(line) = real_session_line(&leaver.name, false) else { return };
    for v in server::online_players().into_iter().filter(|v| v.uuid != leaver.uuid && can_see(&v.name)) {
        server::send_chat(&ChatTarget::Player(v.name), &line);
    }
}

/// `/vanish`, `/v`, `/sv`, `/supervanish`: `/vanish` toggles the sender (`sv.use`); `/vanish <player>`
/// toggles a named player (`sv.others`; the target's `sv.notoggle` refuses).
fn vanish_command(sender: &CommandSender, args: &[String]) {
    let actor = match sender.kind {
        SenderKind::Player => Some(sender.player.clone().unwrap_or_else(|| sender.name.clone())),
        SenderKind::Console => None,
    };
    let reply = |text: &str| server::send_chat(&chat_target(sender), &plain(text));

    // `MH-022`: check permission BEFORE looking up any target player so an unprivileged
    // player cannot probe whether a named (or vanished) player is online.
    let target_arg = args.first();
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
    let self_target = actor.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(&subject.name) || a == subject.uuid);
    if actor.is_some() && !self_target && !subject.op && player::has_permission(&subject.name, "sv.notoggle") {
        return reply(&format!("You're not allowed to change {}'s visibility!", subject.name));
    }
    let was_vanished = is_vanished_uuid(&subject.uuid);
    set_vanished(&subject.uuid, &subject.name, subject.eid, !was_vanished);
    if !self_target {
        let template = with_state(|s| if was_vanished { s.config.show_other.clone() } else { s.config.hide_other.clone() });
        reply(&fill(&template, &subject.name));
    }
}

/// `ContainerOpen`: a vanished opener's open is silent, and only `sv.see` viewers get its audience.
fn narrow_container_open(e: &mut ContainerOpenEvent) {
    if !is_vanished_uuid(&e.opener) {
        return;
    }
    e.viewers.retain(|v| can_see(v));
    e.silent = true;
}

/// Food: a vanished player's food never drops (eating still raises the level).
/// `true` when `proposed` is a drop from the cached food level (zero WIT calls).
fn is_food_drop(player_id: &str, proposed: i32) -> bool {
    let clamped = proposed.clamp(0, 20);
    with_state(|s| {
        let current = s.vanished_food.get(player_id).copied().unwrap_or(20);
        if clamped < current {
            true
        } else {
            s.vanished_food.insert(player_id.to_string(), clamped);
            false
        }
    })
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
        let config = match storage::read_config(CONFIG_FILE) {
            Some(text) => serde_yaml::from_str::<Config>(&text).unwrap_or_else(|e| {
                log::log(log::Level::Warn, &format!("vanish: {CONFIG_FILE} unreadable ({e}), using the defaults"));
                Config::default()
            }),
            None => Config::default(),
        };
        let set = load_set();
        let any_vanished = !set.is_empty();
        for uuid in &set {
            player::set_hidden_by_default(uuid, true);
        }
        let mut online_vanished = HashSet::new();
        let mut vanished_food = HashMap::new();
        if any_vanished {
            for snap in player::online_players() {
                if set.contains(&snap.player) {
                    vanished_food.insert(snap.player.clone(), snap.food_level);
                    online_vanished.insert(snap.player);
                }
            }
        }
        let any_online_vanished = !online_vanished.is_empty();
        *STATE.lock() = Some(State {
            config,
            vanished: set,
            online_vanished,
            vanished_food,
        });
        sync_vanish_listeners(any_vanished, any_online_vanished);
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
                    e.cancelled = true;
                    server::send_chat(
                        &ChatTarget::Player(e.player.clone()),
                        &legacy_to_json("&cYou cannot send public chat while vanished. Use /sc for staff chat."),
                    );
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

    fn on_task(_task: u32) {}

    fn on_disable() {}

    fn on_tab_complete(_sender: CommandSender, _label: String, _args: Vec<String>) -> Vec<String> {
        Vec::new()
    }
}

bindings::export!(Vanish with_types_in bindings);
