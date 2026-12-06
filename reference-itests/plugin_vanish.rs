//! The `vanish` guest through a LIVE server: what a viewer receives when a player vanishes and
//! reappears. A vanilla client drops a player spawn whose profile it does not hold
//! (`ClientPacketListener.createEntityFromPacket`: "Server attempted to add player prior to sending
//! player info"), so the reappearance must send the PLAYER_INFO add before the entity is paired
//! again. The 2026-11-27 smoke test saw the reverse order: tab entry back, body invisible.

use std::path::{Path, PathBuf};

use beichen_player::entity::store::EntData;
use beichen_testkit::{FakeClient, TestServer, Wire};
use mc_data::math::BlockPos;
use mc_protocol::packets::play_clientbound_world as wp;

const STAFF: &str = "VanishStaff";
const VIEWER: &str = "VanishViewer";

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/profiles")
}

/// Keep an orb at `centre` through the next server tick.
fn pin_orb(srv: &mut TestServer, eid: i32, centre: mc_data::math::Vec3) {
    if let Some(live) = srv.server.entity_of_mut(eid) {
        live.pos = centre;
        live.vel = mc_data::math::Vec3::ZERO;
        live.no_gravity = true;
    }
}

/// Spawn an orb with pickup deferred until `viewer_eid` tracks it, so the
/// pickup packet's audience is observable instead of racing the tracker's
/// first pairing tick.
fn spawn_tracked_orb(
    srv: &mut TestServer,
    staff: &str,
    viewer_eid: i32,
    level: beichen_server::level::LevelId,
    centre: mc_data::math::Vec3,
) -> i32 {
    srv.player_mut(staff).xp_pickup_delay = 100;
    let orb = beichen_server::gameplay::entities::spawn_experience_orb_raw(
        &mut srv.server,
        level,
        centre,
        7,
    );
    for _ in 0..3 {
        pin_orb(srv, orb, centre);
        srv.tick_n(1);
    }
    assert!(
        srv.server
            .players.tracker
            .tracked
            .get(&orb)
            .is_some_and(|t| t.seen_by.contains(&viewer_eid)),
        "the viewer tracks the orb before its pickup"
    );
    srv.player_mut(staff).xp_pickup_delay = 0;
    orb
}

/// Whether the `vanish` guest was built. `xtask gate`'s `plugins` step builds it; a bare `cargo test`
/// does not, so the test skips there, and `BEICHEN_REQUIRE_PLUGIN_WASM=1` turns the skip into a failure.
fn vanish_wasm_built() -> bool {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = beichen_testkit::plugin_wasm_dir(&root);
    ["release", "debug"]
        .into_iter()
        .any(|p| target.join(p).join("vanish.wasm").is_file())
}

/// Journal index of the first frame of type `P` that `pick` accepts.
fn first<P: Wire>(c: &FakeClient, pick: impl Fn(&P) -> bool) -> Option<usize> {
    c.packets()
        .iter()
        .position(|(id, body)| *id == P::ID && P::decode(&mut &body[..]).is_ok_and(|p| pick(&p)))
}

/// The `BlockEvent` (action, count) pairs at `pos` in the client's journal — a chest lid's
/// `(1, count)` events.
fn lid_events(c: &FakeClient, pos: BlockPos) -> Vec<(u8, u8)> {
    c.all::<wp::BlockEvent>().into_iter().filter(|e| e.pos == pos).map(|e| (e.b0, e.b1)).collect()
}

/// Whether the client's journal holds a sound named `name`.
fn heard(c: &FakeClient, name: &str) -> bool {
    c.all::<wp::Sound>().iter().any(|s| s.sound == mc_protocol::item::SoundEvent::named(name))
}

/// The block states the client was told about at `pos`.
fn block_states(c: &FakeClient, pos: BlockPos) -> Vec<mc_data::block::BlockState> {
    c.all::<wp::BlockUpdate>().into_iter().filter(|u| u.pos == pos).map(|u| u.state).collect()
}

#[test]
fn a_reappearing_player_is_listed_before_its_entity_spawns() {
    if !vanish_wasm_built() {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the vanish guest is not built and BEICHEN_REQUIRE_PLUGIN_WASM is set: \
             (cd plugins && cargo build --release -p vanish)"
        );
        eprintln!("skipping: plugins/target/wasm32-wasip2/{{release,debug}}/vanish.wasm absent");
        return;
    }
    let mut srv = TestServer::with_profile_dir("test-vanish", fixtures_dir())
        .expect("boot the vanish fixture");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    let mut staff = FakeClient::connect(&mut srv, STAFF);
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    srv.tp(STAFF, 0.5, 201.0, 0.5);
    srv.tp(VIEWER, 2.5, 201.0, 0.5);
    staff.sync(&mut srv, 3);
    viewer.sync(&mut srv, 3);
    srv.cmd(&format!("op {STAFF}"));
    let eid = srv.eid(STAFF);
    let uuid = srv.player(STAFF).identity.uuid;

    viewer.clear_journal();
    staff.command(&mut srv, "vanish");
    viewer.sync(&mut srv, 3);
    assert!(
        first::<wp::RemoveEntities>(&viewer, |r| r.entity_ids.contains(&eid)).is_some(),
        "/vanish removes the staff member's entity from the viewer"
    );
    assert!(
        first::<wp::PlayerInfoRemove>(&viewer, |r| r.profile_ids.contains(&uuid)).is_some(),
        "/vanish removes the staff member's tab entry from the viewer"
    );

    viewer.clear_journal();
    staff.command(&mut srv, "vanish");
    viewer.sync(&mut srv, 3);
    let info = first::<wp::PlayerInfoUpdate>(&viewer, |p| {
        p.entries
            .iter()
            .any(|e| e.profile_id == uuid && e.profile.is_some())
    });
    let spawn = first::<wp::AddEntity>(&viewer, |a| a.id == eid);
    let (Some(info), Some(spawn)) = (info, spawn) else {
        panic!(
            "the second /vanish sends the tab entry and the entity back: info {info:?}, spawn {spawn:?}"
        );
    };
    assert!(
        info < spawn,
        "the PLAYER_INFO add (frame {info}) must precede the player spawn (frame {spawn})"
    );
}

/// Item pickup cancellation does not cancel XP orb pickup; preserve vanilla orb
/// attraction and absorption while keeping the pickup packet out of viewers
/// that cannot see the collector.
#[test]
fn vanished_xp_pickups_are_not_revealed_to_hidden_viewers() {
    if !vanish_wasm_built() {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the vanish guest is not built and BEICHEN_REQUIRE_PLUGIN_WASM is set: \
             (cd plugins && cargo build --release -p vanish)"
        );
        eprintln!("skipping: plugins/target/wasm32-wasip2/{{release,debug}}/vanish.wasm absent");
        return;
    }
    let mut srv = TestServer::with_profile_dir("test-vanish", fixtures_dir())
        .expect("boot the vanish fixture");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    let mut staff = FakeClient::connect(&mut srv, STAFF);
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    srv.tp(STAFF, 0.5, 201.0, 0.5);
    srv.tp(VIEWER, 2.5, 201.0, 0.5);
    staff.sync(&mut srv, 3);
    viewer.sync(&mut srv, 3);
    srv.cmd(&format!("op {STAFF}"));
    let staff_eid = srv.eid(STAFF);
    staff.command(&mut srv, "vanish");
    staff.sync(&mut srv, 3);
    viewer.sync(&mut srv, 3);
    assert!(
        srv.player(STAFF).hidden_by_default,
        "the guest hid the staff player"
    );

    let level = srv.server.player_level(staff_eid);
    let viewer_eid = srv.eid(VIEWER);
    let centre = mc_data::math::Vec3::new(0.5, 201.25, 0.5);
    let orb = spawn_tracked_orb(&mut srv, STAFF, viewer_eid, level, centre);
    let before_xp = srv.player(STAFF).xp_total;
    viewer.clear_journal();
    staff.clear_journal();
    for _ in 0..4 {
        pin_orb(&mut srv, orb, centre);
        viewer.sync(&mut srv, 1);
        staff.pump(&mut srv);
    }
    assert!(
        srv.player(STAFF).xp_total > before_xp,
        "vanilla XP pickup stays enabled while vanished"
    );
    assert!(
        srv.server.entity_of(orb).is_none(),
        "the collected orb is discarded"
    );
    assert!(
        first::<wp::RemoveEntities>(&viewer, |r| r.entity_ids.contains(&orb)).is_some(),
        "the viewer still sees the uncollectable orb leave the world"
    );
    assert!(
        first::<wp::TakeItemEntity>(&viewer, |p| p.player_id == staff_eid).is_none(),
        "no pickup packet reveals the hidden staff member"
    );
    assert!(
        first::<wp::TakeItemEntity>(&staff, |p| p.item_id == orb && p.player_id == staff_eid)
            .is_some(),
        "the collector tracks the orb and receives its own take packet (vanilla sendToTrackingPlayers)"
    );

    // Control: the same viewer receives the packet once it can see the collector.
    staff.command(&mut srv, "vanish");
    staff.sync(&mut srv, 3);
    viewer.sync(&mut srv, 3);
    let visible_orb = spawn_tracked_orb(&mut srv, STAFF, viewer_eid, level, centre);
    let visible_xp = srv.player(STAFF).xp_total;
    viewer.clear_journal();
    staff.clear_journal();
    for _ in 0..4 {
        pin_orb(&mut srv, visible_orb, centre);
        viewer.sync(&mut srv, 1);
        staff.pump(&mut srv);
    }
    assert!(
        srv.player(STAFF).xp_total > visible_xp,
        "the visible control player collects the orb"
    );
    assert!(
        first::<wp::TakeItemEntity>(&viewer, |p| p.item_id == visible_orb
            && p.player_id == staff_eid)
        .is_some(),
        "a visible pickup still reaches an orb tracker"
    );
    assert!(
        first::<wp::TakeItemEntity>(&staff, |p| p.item_id == visible_orb
            && p.player_id == staff_eid)
        .is_some(),
        "the visible collector receives its own take packet"
    );
}

/// Summon a player-owned arrow above the block top at (`x`, 201, `z`) and tick until it
/// sticks; the caller still owes the 7-tick shake (`AbstractArrow.inGroundTime >= 7`).
fn stuck_arrow(srv: &mut TestServer, owner_eid: i32, x: f64, z: f64) -> i32 {
    srv.cmd(&format!("summon arrow {x} 206 {z}"));
    srv.tick_n(2);
    let aeid = srv
        .server
        .overworld()
        .entities
        .iter()
        .filter(|e| !e.removed)
        .find_map(|e| match &e.data {
            EntData::Arrow { .. } => Some(e.eid),
            _ => None,
        })
        .expect("the summoned arrow is live");
    {
        let e = srv.server.entity_of_mut(aeid).expect("arrow");
        if let EntData::Arrow { pickup, owner, .. } = &mut e.data {
            // `/summon` spawns DISALLOWED (`AbstractArrow.Pickup` default);
            // ALLOWED mirrors `AbstractArrow.setOwner` after a shot.
            *pickup = 1;
            *owner = Some(owner_eid);
        }
        // Straight down onto the stone top at y=201, as `arrows.rs` does.
        e.vel = mc_data::math::Vec3::new(0.0, -3.0, 0.0);
    }
    srv.tick_n(8);
    let mut stuck = false;
    for _ in 0..100 {
        if srv.server.entity_of(aeid).is_some_and(|e| {
            matches!(
                &e.data,
                EntData::Arrow {
                    in_ground: true,
                    ..
                }
            )
        }) {
            stuck = true;
            break;
        }
        srv.tick_n(1);
    }
    assert!(
        stuck,
        "the arrow never stuck: {:?}",
        srv.server.entity_of(aeid).map(|e| (
            e.pos,
            e.vel,
            matches!(&e.data, EntData::Arrow { .. })
        ))
    );
    srv.tick_n(8);
    aeid
}

/// Summon an item of `item` at (`x`, 201, `z`) with its pickup deferred, so the
/// observer can pair with it before a collector takes it.
fn dropped_item(srv: &mut TestServer, x: f64, z: f64, item: &str) -> i32 {
    srv.cmd(&format!(
        r#"summon item {x} 201 {z} {{Item:{{id:"minecraft:stone",count:1}}}}"#
    ));
    let eid = srv
        .server
        .overworld()
        .entities
        .iter()
        .filter(|e| !e.removed)
        .find_map(|e| matches!(&e.data, EntData::Item { .. }).then_some(e.eid))
        .expect("the summoned item is live");
    let e = srv.server.entity_of_mut(eid).expect("item");
    if let EntData::Item {
        stack,
        pickup_delay,
        ..
    } = &mut e.data
    {
        stack.item = mc_data::item::Item::from_name(item).expect("known item");
        stack.count = 1;
        *pickup_delay = 100;
    }
    eid
}

/// Release a deferred item and wait for `collector_eid` to take it, draining
/// `viewer` afterwards (the tick loop itself pumps no client).
fn take_dropped_item(srv: &mut TestServer, item_eid: i32, viewer: &mut FakeClient) {
    if let EntData::Item { pickup_delay, .. } =
        &mut srv.server.entity_of_mut(item_eid).expect("item").data
    {
        *pickup_delay = 0;
    }
    srv.tick_until("the item is taken", 60, |s| {
        s.entity_of(item_eid).is_none_or(|e| e.removed)
    });
    viewer.sync(srv, 2);
}

/// Walk the collector onto the stuck arrow `aeid` and sync until the arrow is gone (taken), as
/// `arrows.rs` does: a pickup needs the player's box over the arrow's.
fn walk_onto_arrow(srv: &mut TestServer, collector: &mut FakeClient, aeid: i32) {
    for _ in 0..60 {
        let Some(at) = srv.server.entity_of(aeid).map(|e| e.pos) else {
            return;
        };
        srv.tp(STAFF, at.x, 201.0, at.z);
        collector.sync(srv, 4);
        if srv.server.entity_of(aeid).is_none_or(|e| e.removed) {
            return;
        }
    }
}

/// `AbstractArrow.tryPickup` takes through `player.take` → `LivingEntity.take`
/// (`LivingEntity`), which announces the pickup to the arrow's trackers
/// (`ChunkMap.TrackedEntity.sendToTrackingPlayers`). A viewer that hid the collector
/// through `Player#hideEntity` must not receive it: a vanilla client resolves an unknown
/// collector id to its own player (`ClientPacketListener.handleTakeItemEntity`) and plays
/// the pickup sound for a take it never performed.
#[test]
fn hidden_arrow_collector_is_not_revealed_to_arrow_trackers() {
    let mut srv = TestServer::with_profile("vanilla").expect("boot");
    srv.setup_platform();
    let mut collector = FakeClient::connect(&mut srv, STAFF);
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    // The collector stands aside while the arrow falls: an arrow that meets a player
    // is removed on the hit, not stuck. The viewer stands 4 blocks west, outside the
    // arrow's flight column and pickup box, inside the arrow's 4-chunk tracking range.
    srv.tp(STAFF, 2.5, 201.0, 2.5);
    srv.tp(VIEWER, -3.5, 201.0, 0.5);
    collector.sync(&mut srv, 8);
    viewer.sync(&mut srv, 8);
    let collector_eid = srv.eid(STAFF);
    let viewer_eid = srv.eid(VIEWER);

    let aeid = stuck_arrow(&mut srv, collector_eid, 0.5, 0.5);
    let seen: Vec<i32> = srv
        .server
        .players.tracker
        .tracked
        .get(&aeid)
        .map(|t| t.seen_by.iter().copied().collect())
        .unwrap_or_default();
    assert!(
        srv.server
            .players.tracker
            .tracked
            .get(&aeid)
            .is_some_and(|t| t.seen_by.contains(&viewer_eid) && t.seen_by.contains(&collector_eid)),
        "the viewer {viewer_eid} and the collector {collector_eid} track the stuck arrow {aeid}: seen_by {seen:?}, pos {:?}, players {:?}",
        srv.server.entity_of(aeid).map(|e| e.pos),
        srv.server
            .players.players
            .iter()
            .map(|(id, p)| (*id, p.pos))
            .collect::<Vec<_>>()
    );
    viewer.clear_journal();
    srv.player_mut(VIEWER).hidden_entities.insert(collector_eid);
    walk_onto_arrow(&mut srv, &mut collector, aeid);
    viewer.sync(&mut srv, 3);
    assert!(
        srv.server.entity_of(aeid).is_none_or(|e| e.removed),
        "the collector takes the arrow"
    );
    assert_eq!(
        srv.count_item(STAFF, "arrow"),
        1,
        "the taken arrow is in the collector's inventory"
    );
    assert!(
        first::<wp::RemoveEntities>(&viewer, |r| r.entity_ids.contains(&aeid)).is_some(),
        "the viewer still sees the uncollectable arrow leave the world"
    );
    assert!(
        first::<wp::TakeItemEntity>(&viewer, |p| p.item_id == aeid
            && p.player_id == collector_eid)
        .is_none(),
        "no arrow pickup packet reveals the hidden collector"
    );
    assert!(
        first::<wp::TakeItemEntity>(&collector, |p| p.item_id == aeid
            && p.player_id == collector_eid)
        .is_some(),
        "the collector tracks its arrow and receives the take packet"
    );

    // Control: the same viewer receives the packet once it can see the collector.
    srv.player_mut(VIEWER)
        .hidden_entities
        .remove(&collector_eid);
    srv.tp(STAFF, 2.5, 201.0, 2.5);
    let visible_arrow = stuck_arrow(&mut srv, collector_eid, 0.5, 0.5);
    viewer.clear_journal();
    walk_onto_arrow(&mut srv, &mut collector, visible_arrow);
    viewer.sync(&mut srv, 3);
    assert!(
        srv.server
            .entity_of(visible_arrow)
            .is_none_or(|e| e.removed),
        "the visible control collector takes the arrow"
    );
    assert!(
        first::<wp::TakeItemEntity>(&viewer, |p| p.item_id == visible_arrow
            && p.player_id == collector_eid)
        .is_some(),
        "a visible arrow pickup still reaches an arrow tracker"
    );
}

/// `InventoryCarrier.pickUpItem` (`InventoryCarrier`) takes through
/// `mob.take` → `LivingEntity.take` (`LivingEntity`), which announces the
/// pickup to the item's trackers (`ChunkMap.TrackedEntity.sendToTrackingPlayers`). A
/// viewer that hid the villager must not receive it, for the same
/// `ClientPacketListener.handleTakeItemEntity` self-resolution as the arrow case.
#[test]
fn hidden_villager_collector_is_not_revealed_to_item_trackers() {
    let mut srv = TestServer::with_profile("vanilla").expect("boot");
    srv.setup_platform();
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    srv.tp(VIEWER, 2.5, 201.0, 4.5);
    viewer.sync(&mut srv, 8);
    let viewer_eid = srv.eid(VIEWER);
    let out = srv.cmd(
        r#"summon minecraft:villager 2 201 0 {VillagerData:{type:"minecraft:plains",profession:"minecraft:farmer",level:1},Xp:1}"#,
    );
    assert!(out.contains("Summoned"), "villager summon failed: {out}");
    let villager_eid = srv
        .server
        .overworld()
        .entities
        .iter()
        .find(|e| e.kind.type_name() == "minecraft:villager")
        .map(|e| e.eid)
        .expect("the villager is live");
    srv.player_mut(VIEWER).hidden_entities.insert(villager_eid);

    let item = dropped_item(&mut srv, 2.0, 0.0, "minecraft:wheat_seeds");
    srv.tick_n(3);
    assert!(
        srv.server
            .players.tracker
            .tracked
            .get(&item)
            .is_some_and(|t| t.seen_by.contains(&viewer_eid)),
        "the viewer tracks the item before its pickup"
    );
    viewer.clear_journal();
    take_dropped_item(&mut srv, item, &mut viewer);
    assert!(
        first::<wp::RemoveEntities>(&viewer, |r| r.entity_ids.contains(&item)).is_some(),
        "the viewer still sees the uncollectable item leave the world"
    );
    assert!(
        first::<wp::TakeItemEntity>(&viewer, |p| p.item_id == item
            && p.player_id == villager_eid)
        .is_none(),
        "no villager pickup packet reveals the hidden collector"
    );

    // Control: the same viewer receives the packet once it can see the villager.
    srv.player_mut(VIEWER).hidden_entities.remove(&villager_eid);
    let visible_item = dropped_item(&mut srv, 2.0, 0.0, "minecraft:wheat_seeds");
    srv.tick_n(3);
    viewer.clear_journal();
    take_dropped_item(&mut srv, visible_item, &mut viewer);
    assert!(
        first::<wp::TakeItemEntity>(&viewer, |p| p.item_id == visible_item
            && p.player_id == villager_eid)
        .is_some(),
        "a visible villager pickup still reaches an item tracker"
    );
}

/// `ContainerOpen`'s narrowed audience (`ServerHooks::on_container_open`) must outlive the open:
/// `ContainerOpenersCounter.recheckOpeners` re-sends `openerCountChanged` every five ticks, and the
/// recount has to reuse the audience and `silent` flag the open recorded instead of broadcasting to
/// every player tracking the chunk. A vanished opener's open is silent and visible only to `sv.see`
/// holders (`plugins/vanish/src/lib.rs:314-321`), so a plain viewer must receive neither the
/// periodic lid count nor the recount-driven close when the opener turns spectator.
#[test]
fn a_vanished_openers_recount_keeps_the_narrowed_silent_audience() {
    if !vanish_wasm_built() {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the vanish guest is not built and BEICHEN_REQUIRE_PLUGIN_WASM is set: \
             (cd plugins && cargo build --release -p vanish)"
        );
        eprintln!("skipping: plugins/target/wasm32-wasip2/{{release,debug}}/vanish.wasm absent");
        return;
    }
    const POS: BlockPos = BlockPos::new(2, 201, 0);

    let mut srv = TestServer::with_profile_dir("test-vanish", fixtures_dir()).expect("boot the vanish fixture");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    let mut staff = FakeClient::connect(&mut srv, STAFF);
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    srv.tp(STAFF, 0.5, 201.0, 0.5);
    srv.tp(VIEWER, 5.5, 201.0, 0.5);
    srv.player_mut(STAFF).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.player_mut(VIEWER).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.cmd("gamerule spawn_mobs false");
    staff.sync(&mut srv, 6);
    viewer.sync(&mut srv, 2);
    srv.cmd("setblock 2 201 0 minecraft:chest");
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 2);
    srv.cmd(&format!("op {STAFF}"));
    staff.sync(&mut srv, 2);

    staff.command(&mut srv, "vanish");
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 2);
    staff.clear_journal();
    viewer.clear_journal();

    staff.place(&mut srv, POS, 1);
    // One tick dispatches the interaction; the first recount is five ticks away, so this window
    // sees the open's own packets only.
    staff.sync(&mut srv, 1);
    viewer.sync(&mut srv, 1);
    assert!(srv.player(STAFF).open_menu.is_some(), "the vanished player's chest menu opens");
    assert!(lid_events(&viewer, POS).is_empty(), "the open is narrowed to sv.see viewers, got {:?}", lid_events(&viewer, POS));
    assert!(!heard(&viewer, "minecraft:block.chest.open"), "the narrowed open plays no sound for a plain viewer");

    // Four five-tick recounts while the chest stays open: every one re-sends `openerCountChanged`.
    // The staff client is pumped through the window so its journal sees the counts it is owed.
    staff.clear_journal();
    viewer.clear_journal();
    staff.sync(&mut srv, 20);
    viewer.sync(&mut srv, 1);
    assert_eq!(
        srv.server.worlds.chest_open_counts.get(&(beichen_server::level::LevelId::OVERWORLD, POS)).copied().unwrap_or(0),
        1,
        "the vanished opener still owns the counter"
    );
    assert!(
        lid_events(&staff, POS).contains(&(1, 1)),
        "the recount reaches the narrowed audience (the sv.see opener), got {:?}",
        lid_events(&staff, POS)
    );
    assert!(
        lid_events(&viewer, POS).is_empty(),
        "the periodic recount leaks no lid count to a plain viewer, got {:?}",
        lid_events(&viewer, POS)
    );

    // The recount's own 1→0 edge (the opener turning spectator) must stay silent and narrowed.
    viewer.clear_journal();
    staff.clear_journal();
    srv.server.set_gamemode(srv.eid(STAFF), beichen_player::GAMEMODE_SPECTATOR);
    staff.sync(&mut srv, 10);
    viewer.sync(&mut srv, 1);
    assert!(
        lid_events(&staff, POS).contains(&(1, 0)),
        "the recount closes the lid for the narrowed audience, got {:?}",
        lid_events(&staff, POS)
    );
    assert!(
        lid_events(&viewer, POS).is_empty(),
        "the recount-driven close stays inside the narrowed audience, got {:?}",
        lid_events(&viewer, POS)
    );
    assert!(
        !heard(&viewer, "minecraft:block.chest.close"),
        "the silent open's recount-driven close plays no sound for a plain viewer"
    );
}

/// A NON-silent opener joining a container that was only silently open makes the lid visible: the
/// open sound and the barrel's `open` state reach the widened audience, and the widening sticks
/// until the counter returns to zero, so a silent opener's later close still reaches every client
/// (a narrowed close would leave their lid open). Vanilla posts `onOpen`/`onClose` at the 0↔1
/// edges only (`ContainerOpenersCounter`) and carries the count in the lid event
/// (`ChestBlockEntity.signalOpenCount`, `ChestBlockEntity`); the guest's silent open
/// skipped the visible half, so the host applies it when a viewer may see the lid.
#[test]
fn a_visible_opener_widens_a_silent_opens_lid_audience() {
    if !vanish_wasm_built() {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the vanish guest is not built and BEICHEN_REQUIRE_PLUGIN_WASM is set: \
             (cd plugins && cargo build --release -p vanish)"
        );
        eprintln!("skipping: plugins/target/wasm32-wasip2/{{release,debug}}/vanish.wasm absent");
        return;
    }
    const BARREL: BlockPos = BlockPos::new(2, 201, 0);
    const CHEST: BlockPos = BlockPos::new(1, 201, 2);
    fn count(srv: &TestServer, pos: BlockPos) -> i32 {
        srv.server
            .worlds.chest_open_counts
            .get(&(beichen_server::level::LevelId::OVERWORLD, pos))
            .copied()
            .unwrap_or(0)
    }
    fn open_state(srv: &TestServer, pos: BlockPos) -> Option<String> {
        srv.server
            .get_block(beichen_server::level::LevelId::OVERWORLD, pos)
            .property("open")
            .map(str::to_string)
    }

    let mut srv = TestServer::with_profile_dir("test-vanish", fixtures_dir()).expect("boot the vanish fixture");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    let mut staff = FakeClient::connect(&mut srv, STAFF);
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    srv.tp(STAFF, 0.5, 201.0, 0.5);
    srv.tp(VIEWER, 4.5, 201.0, 0.5);
    srv.player_mut(STAFF).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.player_mut(VIEWER).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.cmd("gamerule spawn_mobs false");
    staff.sync(&mut srv, 6);
    viewer.sync(&mut srv, 2);
    srv.cmd("setblock 2 201 0 minecraft:barrel");
    srv.cmd("setblock 1 201 2 minecraft:chest");
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 2);
    srv.cmd(&format!("op {STAFF}"));
    staff.sync(&mut srv, 2);
    staff.command(&mut srv, "vanish");
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 2);
    staff.clear_journal();
    viewer.clear_journal();

    // Barrel: the vanished opener's silent open leaves the lid shut for everyone.
    staff.place(&mut srv, BARREL, 1);
    staff.sync(&mut srv, 1);
    viewer.sync(&mut srv, 1);
    assert_eq!(count(&srv, BARREL), 1, "the vanished opener counts");
    assert_eq!(open_state(&srv, BARREL).as_deref(), Some("false"), "the silent open leaves the barrel shut");
    assert!(
        !block_states(&viewer, BARREL).iter().any(|s| s.property("open") == Some("true")),
        "no lid update leaks to a plain viewer"
    );
    assert!(!heard(&viewer, "minecraft:block.barrel.open"), "no open sound leaks to a plain viewer");

    // A plain survival player opens it: the lid becomes visible to the widened audience.
    viewer.place(&mut srv, BARREL, 1);
    viewer.sync(&mut srv, 1);
    staff.sync(&mut srv, 1);
    assert_eq!(count(&srv, BARREL), 2, "both openers count");
    assert_eq!(open_state(&srv, BARREL).as_deref(), Some("true"), "the visible opener's join opens the barrel lid");
    assert!(heard(&viewer, "minecraft:block.barrel.open"), "the widened join plays the barrel open sound");

    viewer.close_menu(&mut srv);
    viewer.sync(&mut srv, 2);
    assert_eq!(count(&srv, BARREL), 1, "the silent opener still holds the barrel");
    assert_eq!(open_state(&srv, BARREL).as_deref(), Some("true"), "the lid stays open for the silent opener");

    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 1);
    assert_eq!(count(&srv, BARREL), 0);
    assert_eq!(open_state(&srv, BARREL).as_deref(), Some("false"), "the silent opener's close shuts the barrel");
    assert!(
        heard(&viewer, "minecraft:block.barrel.close"),
        "the widened close plays the barrel close sound for the plain viewer"
    );

    // Chest: the same widening for the count-carrying lid event.
    staff.clear_journal();
    viewer.clear_journal();
    staff.place(&mut srv, CHEST, 1);
    staff.sync(&mut srv, 1);
    viewer.sync(&mut srv, 1);
    assert_eq!(count(&srv, CHEST), 1, "the vanished opener counts on the chest");
    assert!(
        lid_events(&viewer, CHEST).is_empty(),
        "the silent chest open sends no lid count to a plain viewer, got {:?}",
        lid_events(&viewer, CHEST)
    );

    viewer.place(&mut srv, CHEST, 1);
    viewer.sync(&mut srv, 1);
    staff.sync(&mut srv, 1);
    assert_eq!(count(&srv, CHEST), 2, "both chest openers count");
    assert!(heard(&viewer, "minecraft:block.chest.open"), "the widened join plays the chest open sound");
    assert!(
        lid_events(&viewer, CHEST).contains(&(1, 2)),
        "the plain viewer gets the joined lid count, got {:?}",
        lid_events(&viewer, CHEST)
    );

    viewer.close_menu(&mut srv);
    viewer.sync(&mut srv, 2);
    assert_eq!(count(&srv, CHEST), 1);
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 1);
    assert_eq!(count(&srv, CHEST), 0);
    assert!(
        lid_events(&viewer, CHEST).contains(&(1, 0)),
        "the silent opener's close reaches the plain viewer, so no lid stays open, got {:?}",
        lid_events(&viewer, CHEST)
    );
}

/// The lid-audience widening on a shulker box. Its count travels in the block event
/// (`ShulkerBoxBlockEntity.triggerEvent`, `ShulkerBoxBlockEntity`) and its open/close
/// edges are `startOpen`/`stopOpen` (`:167-199`). A silent first open must not strand a plain
/// viewer's lid: once a non-silent opener joins, that audience owns every later event, so the
/// vanished opener closing last still delivers count 0 and the close sound.
#[test]
fn a_vanished_shulker_opener_never_strands_a_visible_lid() {
    if !vanish_wasm_built() {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the vanish guest is not built and BEICHEN_REQUIRE_PLUGIN_WASM is set: \
             (cd plugins && cargo build --release -p vanish)"
        );
        eprintln!("skipping: plugins/target/wasm32-wasip2/{{release,debug}}/vanish.wasm absent");
        return;
    }
    const SHULKER: BlockPos = BlockPos::new(2, 201, 0);
    fn open_count(srv: &TestServer) -> i32 {
        srv.server
            .overworld()
            .world
            .shulker_box(SHULKER)
            .expect("shulker box block entity")
            .open_count
    }

    let mut srv = TestServer::with_profile_dir("test-vanish", fixtures_dir()).expect("boot the vanish fixture");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    let mut staff = FakeClient::connect(&mut srv, STAFF);
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    srv.tp(STAFF, 0.5, 201.0, 0.5);
    srv.tp(VIEWER, 5.5, 201.0, 0.5);
    srv.player_mut(STAFF).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.player_mut(VIEWER).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.cmd("gamerule spawn_mobs false");
    staff.sync(&mut srv, 6);
    viewer.sync(&mut srv, 2);
    srv.cmd("setblock 2 201 0 minecraft:shulker_box");
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 2);
    srv.cmd(&format!("op {STAFF}"));
    staff.sync(&mut srv, 2);
    staff.command(&mut srv, "vanish");
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 2);
    staff.clear_journal();
    viewer.clear_journal();

    // The vanished opener's silent open: the lid stays shut for everyone else.
    staff.place(&mut srv, SHULKER, 1);
    staff.sync(&mut srv, 1);
    viewer.sync(&mut srv, 1);
    assert_eq!(open_count(&srv), 1, "the vanished opener counts");
    assert!(
        lid_events(&viewer, SHULKER).is_empty(),
        "the silent open sends no lid count to a plain viewer, got {:?}",
        lid_events(&viewer, SHULKER)
    );
    assert!(!heard(&viewer, "minecraft:block.shulker_box.open"), "no open sound leaks to a plain viewer");

    // A plain survival player opens it: the widened audience gets the count and the open sound.
    viewer.place(&mut srv, SHULKER, 1);
    viewer.sync(&mut srv, 1);
    staff.sync(&mut srv, 1);
    assert_eq!(open_count(&srv), 2, "both openers count");
    assert_eq!(
        lid_events(&viewer, SHULKER),
        vec![(1, 1), (1, 2)],
        "the newly visible client gets a synthetic 0→1 opening edge before the real count 2"
    );
    assert!(
        heard(&viewer, "minecraft:block.shulker_box.open"),
        "the widened join plays the open sound the silent open suppressed"
    );

    // The visible opener leaves first: 2→1, no edge.
    viewer.clear_journal();
    viewer.close_menu(&mut srv);
    viewer.sync(&mut srv, 2);
    assert_eq!(open_count(&srv), 1, "the vanished opener still holds the box");
    assert!(
        !heard(&viewer, "minecraft:block.shulker_box.close"),
        "a 2→1 close plays no close sound"
    );

    // The vanished opener closes last: the widened audience must see count 0 and hear the close.
    viewer.clear_journal();
    staff.close_menu(&mut srv);
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 1);
    assert_eq!(open_count(&srv), 0);
    assert!(
        lid_events(&viewer, SHULKER).contains(&(1, 0)),
        "the silent opener's close reaches the plain viewer, got {:?}",
        lid_events(&viewer, SHULKER)
    );
    assert!(
        heard(&viewer, "minecraft:block.shulker_box.close"),
        "the widened close plays the close sound for the plain viewer"
    );
}

/// The silent-to-visible transition drives the barrel's level-wide `open` state and the sound, not
/// the audience delta. When every player already holds `sv.see` the silent open's audience already
/// contains the visible joiner, so the join adds nobody to the recorded audience; the barrel must
/// still open (`ContainerOpenersCounter.onOpen` → `BarrelBlockEntity.updateBlockState`,
/// `BarrelBlockEntity`), or it stays shut for the whole session.
#[test]
fn a_visible_joiner_adding_no_viewers_still_opens_the_barrel() {
    if !vanish_wasm_built() {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the vanish guest is not built and BEICHEN_REQUIRE_PLUGIN_WASM is set: \
             (cd plugins && cargo build --release -p vanish)"
        );
        eprintln!("skipping: plugins/target/wasm32-wasip2/{{release,debug}}/vanish.wasm absent");
        return;
    }
    const BARREL: BlockPos = BlockPos::new(2, 201, 0);
    let mut srv = TestServer::with_profile_dir("test-vanish", fixtures_dir()).expect("boot the vanish fixture");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    let mut staff = FakeClient::connect(&mut srv, STAFF);
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    srv.tp(STAFF, 0.5, 201.0, 0.5);
    srv.tp(VIEWER, 4.5, 201.0, 0.5);
    srv.player_mut(STAFF).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.player_mut(VIEWER).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.cmd("gamerule spawn_mobs false");
    staff.sync(&mut srv, 6);
    viewer.sync(&mut srv, 2);
    srv.cmd("setblock 2 201 0 minecraft:barrel");
    // Both players hold `sv.see`: the vanished opener's silent audience is every player.
    srv.cmd(&format!("op {STAFF}"));
    srv.cmd(&format!("op {VIEWER}"));
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 2);
    staff.command(&mut srv, "vanish");
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 2);

    let open_state = |srv: &TestServer| {
        srv.server
            .get_block(beichen_server::level::LevelId::OVERWORLD, BARREL)
            .property("open")
            .map(str::to_string)
    };
    staff.place(&mut srv, BARREL, 1);
    staff.sync(&mut srv, 1);
    viewer.sync(&mut srv, 1);
    assert_eq!(open_state(&srv).as_deref(), Some("false"), "the silent open leaves the barrel shut");

    viewer.clear_journal();
    viewer.place(&mut srv, BARREL, 1);
    viewer.sync(&mut srv, 1);
    staff.sync(&mut srv, 1);
    assert_eq!(
        open_state(&srv).as_deref(),
        Some("true"),
        "a visible opener joining a silent open opens the barrel even though the audience gained nobody"
    );
    assert!(heard(&viewer, "minecraft:block.barrel.open"), "the join plays the barrel open sound");
}

/// A shulker client opens its lid only on a `b1 == 1` block event
/// (`ShulkerBoxBlockEntity`). A player who joins the lid's audience through a plain
/// union after the first open (here: a client that connected after it) must get a `(1,1)` opening
/// edge before the count, not only `(1, 2)`.
#[test]
fn a_shulker_viewer_added_by_a_plain_union_gets_the_opening_edge() {
    if !vanish_wasm_built() {
        assert!(
            std::env::var("BEICHEN_REQUIRE_PLUGIN_WASM").is_err(),
            "the vanish guest is not built and BEICHEN_REQUIRE_PLUGIN_WASM is set: \
             (cd plugins && cargo build --release -p vanish)"
        );
        eprintln!("skipping: plugins/target/wasm32-wasip2/{{release,debug}}/vanish.wasm absent");
        return;
    }
    const SHULKER: BlockPos = BlockPos::new(2, 201, 0);
    const LATE: &str = "VanishLate";
    let mut srv = TestServer::with_profile_dir("test-vanish", fixtures_dir()).expect("boot the vanish fixture");
    beichen_server::plugins::install(&mut srv.server);
    srv.setup_platform();
    let mut staff = FakeClient::connect(&mut srv, STAFF);
    let mut viewer = FakeClient::connect(&mut srv, VIEWER);
    srv.tp(STAFF, 0.5, 201.0, 0.5);
    srv.tp(VIEWER, 5.5, 201.0, 0.5);
    srv.player_mut(STAFF).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.player_mut(VIEWER).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    srv.cmd("gamerule spawn_mobs false");
    staff.sync(&mut srv, 6);
    viewer.sync(&mut srv, 2);
    srv.cmd("setblock 2 201 0 minecraft:shulker_box");
    staff.sync(&mut srv, 2);
    viewer.sync(&mut srv, 2);

    // The first (visible) open records the audience of the two players present.
    viewer.place(&mut srv, SHULKER, 1);
    viewer.sync(&mut srv, 1);
    staff.sync(&mut srv, 1);
    assert_eq!(lid_events(&staff, SHULKER), vec![(1, 1)], "the first open's edge reaches the audience");

    let mut late = FakeClient::connect(&mut srv, LATE);
    srv.tp(LATE, 4.5, 201.0, 0.5);
    srv.player_mut(LATE).gamemode = beichen_player::GAMEMODE_SURVIVAL;
    late.sync(&mut srv, 6);
    late.clear_journal();
    staff.clear_journal();
    viewer.clear_journal();

    // A second viewer opens: the audience (every player now) unions in the late client.
    staff.place(&mut srv, SHULKER, 1);
    staff.sync(&mut srv, 1);
    late.sync(&mut srv, 1);
    viewer.sync(&mut srv, 1);
    assert_eq!(
        lid_events(&late, SHULKER),
        vec![(1, 1), (1, 2)],
        "the client added by a plain union gets an opening edge before the real count 2"
    );
    assert_eq!(
        lid_events(&viewer, SHULKER),
        vec![(1, 2)],
        "a client that already saw the opening edge gets the count only"
    );
}
