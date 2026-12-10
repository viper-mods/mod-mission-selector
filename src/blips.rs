//! Live map blip enumeration, mission/objective blip classification, and ground-safe teleport.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use viper::{BlipType, Error, Game, Result, Vec3};
use viper_rt::engine::{gameui, plausible, rd, terrain_height};
use viper_rt::hash::joaat;
use viper_rt::layout::game::{self as g, blip, pool};
use viper_rt::link::game_addr;

use crate::natives;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlipCategory {
    Mission,
    Waypoint,
    Other,
}

#[derive(Clone, Debug)]
pub struct ActiveBlip {
    pub id: u32,
    pub type_hash: u32,
    pub label: String,
    pub category: BlipCategory,
    pub position: Vec3,
    pub distance: f32,
    pub entity_attached: bool,
}

/// Known GTA VI / RAGE mission, objective, story, and encounter blip style names.
const MISSION_STYLES: &[(&str, &str)] = &[
    ("BLIP_STYLE_OBJECTIVE", "Objective"),
    ("BLIP_STYLE_MISSION", "Mission"),
    ("BLIP_STYLE_MISSION_MAIN", "Main Mission"),
    ("BLIP_STYLE_MISSION_STORY", "Story Mission"),
    ("BLIP_STYLE_MISSION_SIDE", "Side Mission"),
    ("BLIP_STYLE_MISSION_TRIGGER", "Mission Trigger"),
    ("BLIP_STYLE_MISSION_START", "Mission Start"),
    ("BLIP_STYLE_MISSION_GIVER", "Mission Giver"),
    ("BLIP_STYLE_MISSION_AREA", "Mission Area"),
    ("BLIP_STYLE_MISSION_OBJECTIVE", "Mission Objective"),
    ("BLIP_STYLE_STORY", "Story"),
    ("BLIP_STYLE_STORY_MISSION", "Story Mission"),
    ("BLIP_STYLE_MAIN_MISSION", "Main Mission"),
    ("BLIP_STYLE_SIDE_MISSION", "Side Mission"),
    ("BLIP_STYLE_STRANGER", "Stranger"),
    ("BLIP_STYLE_STRANGER_MISSION", "Stranger Mission"),
    ("BLIP_STYLE_RANDOM_EVENT", "Random Event"),
    ("BLIP_STYLE_AMBIENT_EVENT", "Ambient Event"),
    ("BLIP_STYLE_ENCOUNTER", "Encounter"),
    ("BLIP_STYLE_HEIST", "Heist"),
    ("BLIP_STYLE_ROBBERY", "Robbery"),
    ("BLIP_STYLE_BOUNTY", "Bounty"),
    ("BLIP_STYLE_TARGET", "Target"),
    ("BLIP_STYLE_KILL", "Kill Target"),
    ("BLIP_STYLE_DESTROY", "Destroy Target"),
    ("BLIP_STYLE_ESCORT", "Escort"),
    ("BLIP_STYLE_PROTECT", "Protect"),
    ("BLIP_STYLE_DEFEND", "Defend"),
    ("BLIP_STYLE_PICKUP", "Pickup"),
    ("BLIP_STYLE_DELIVERY", "Delivery"),
    ("BLIP_STYLE_DESTINATION", "Destination"),
    ("BLIP_STYLE_CHECKPOINT", "Checkpoint"),
    ("BLIP_STYLE_RACE", "Race"),
    ("BLIP_STYLE_ACTIVITY", "Activity"),
    ("BLIP_STYLE_WARNING_FLASH", "Flashing Objective"),
    ("BLIP_STYLE_RADIUS_FLASH", "Flashing Area"),
    ("BLIP_STYLE_ENEMY", "Enemy Objective"),
    ("BLIP_STYLE_DEBUG_YELLOW", "Yellow Marker"),
    // Protagonist / key character mission markers
    ("BLIP_STYLE_JASON", "Jason Mission"),
    ("BLIP_STYLE_LUCIA", "Lucia Mission"),
    ("BLIP_STYLE_BRIAN", "Brian Mission"),
    ("BLIP_STYLE_RAUL", "Raul Mission"),
    ("BLIP_STYLE_CAL", "Cal Mission"),
    ("BLIP_STYLE_BOOBIE", "Boobie Mission"),
    ("BLIP_STYLE_DREQUAN", "Dre'Quan Mission"),
];

const OTHER_STYLES: &[(&str, &str)] = &[
    ("BLIP_STYLE_WAYPOINT", "Waypoint"),
    ("BLIP_STYLE_LOCATION", "Location"),
    ("BLIP_STYLE_CAR", "Vehicle"),
    ("BLIP_STYLE_RADIUS", "Area"),
    ("BLIP_STYLE_RADIUS_OUTLINE", "Area Outline"),
    ("BLIP_STYLE_FRIENDLY", "Friendly"),
    ("BLIP_STYLE_NEUTRAL", "Neutral"),
    ("BLIP_STYLE_STORE", "Store"),
    ("BLIP_STYLE_SHOP", "Shop"),
    ("BLIP_STYLE_SAFEHOUSE", "Safehouse"),
    ("BLIP_STYLE_HOME", "Home"),
    ("BLIP_STYLE_GARAGE", "Garage"),
    ("BLIP_STYLE_BARBER", "Barber"),
    ("BLIP_STYLE_CLOTHES", "Clothing"),
    ("BLIP_STYLE_GUNSMITH", "Gun Store"),
    ("BLIP_STYLE_AMMUNATION", "Ammu-Nation"),
    ("BLIP_STYLE_DEBUG_RED", "Red Marker"),
    ("BLIP_STYLE_DEBUG_GREEN", "Green Marker"),
    ("BLIP_STYLE_DEBUG_BLUE", "Blue Marker"),
    ("BLIP_STYLE_DEBUG_PINK", "Pink Marker"),
];

fn classify(
    type_hash: u32,
    styles: &[u32],
    waypoint_hash: u32,
) -> (BlipCategory, String) {
    if type_hash == BlipType::WAYPOINT.0 || (waypoint_hash != 0 && type_hash == waypoint_hash) {
        return (BlipCategory::Waypoint, String::from("Map Waypoint"));
    }
    for &(style_name, display) in MISSION_STYLES {
        let h = joaat(style_name);
        if type_hash == h || styles.contains(&h) {
            return (BlipCategory::Mission, display.to_string());
        }
    }
    for &(style_name, display) in OTHER_STYLES {
        let h = joaat(style_name);
        if type_hash == h {
            return (BlipCategory::Other, display.to_string());
        }
    }
    (BlipCategory::Other, format!("Blip {type_hash:#010x}"))
}

/// Scans the live blip pool, verifying every slot via `Blip_FromId` and resolving world
/// coordinates via `HUD::GET_BLIP_COORDS` (with point-provider fallback).
/// Results are sorted nearest-first relative to the player.
pub fn scan_active_blips(g: &Game<'_>) -> Vec<ActiveBlip> {
    let mut out = Vec::new();
    let here = g.player().and_then(|p| p.position()).unwrap_or(Vec3::ZERO);
    let waypoint_hash = g.waypoint_blip_type().map(|t| t.0).unwrap_or(0);

    // SAFETY: `BLIP_POOL` is pinned by `viper_layout::game::BLIP_POOL_READ`. Every candidate slot
    // pointer is validated against `gameui::blip_from_id(id) == slot_ptr` before reading fields.
    unsafe {
        let pool_ptr = rd::<usize>(game_addr(g::BLIP_POOL));
        if !plausible(pool_ptr) {
            return out;
        }
        let storage = rd::<usize>(pool_ptr + pool::STORAGE);
        let stride = rd::<u32>(pool_ptr + pool::STRIDE) as usize;
        let cap = rd::<u32>(pool_ptr + pool::CAPACITY) as usize;
        if !plausible(storage) || !(336..=4096).contains(&stride) || !(1..=8192).contains(&cap) {
            return out;
        }

        for i in 0..cap {
            let ptr = storage + stride * i;
            let id = rd::<u32>(ptr + blip::ID);
            if id == 0 {
                continue;
            }
            // Verify this pool slot is genuinely live in BlipMgr.
            if gameui::blip_from_id(id) != ptr {
                continue;
            }
            if rd::<u8>(ptr + blip::REMOVING) != 0 {
                continue;
            }
            // Read blip coordinates directly from BlipMgr's point provider instead of calling
            // HUD::DOES_BLIP_EXIST / GET_BLIP_COORDS / IS_BLIP_ATTACHED_TO_ANY_ENTITY, which
            // dereference a script-thread lock and crash with 0xC0000005 when invoked from
            // VIper's cheat-input hook thread.
            let Some(fields) = gameui::blip_fields(id) else {
                continue;
            };
            let Some(p) = fields.point else {
                continue;
            };
            let position = Vec3::new(p[0], p[1], p[2]);
            if !position.is_finite() || (position.x == 0.0 && position.y == 0.0) {
                continue;
            }

            let type_hash = rd::<u32>(ptr + blip::TYPE);
            let styles = gameui::blip_styles(id);
            let (category, label) = classify(type_hash, &styles, waypoint_hash);
            let entity_attached = false;
            let distance = here.distance(position);

            out.push(ActiveBlip {
                id,
                type_hash,
                label,
                category,
                position,
                distance,
                entity_attached,
            });
        }
    }

    out.sort_by(|a, b| {
        a.distance
            .partial_cmp(&b.distance)
            .unwrap_or(core::cmp::Ordering::Equal)
    });
    out
}

/// Returns only blips classified as `BlipCategory::Mission` (sorted nearest-first).
pub fn active_mission_blips(g: &Game<'_>) -> Vec<ActiveBlip> {
    scan_active_blips(g)
        .into_iter()
        .filter(|b| b.category == BlipCategory::Mission)
        .collect()
}

/// Teleports the player (or their current vehicle) safely to `pos`, resolving ground Z when the
/// blip only provides 2D coordinates (`z ≈ 0`).
pub fn teleport_safely(g: &Game<'_>, pos: Vec3) -> Result<Vec3> {
    if !pos.is_finite() {
        return Err(Error::InvalidArgument("blip position is not finite"));
    }
    let me = g.player()?;
    let veh = me.vehicle()?;

    // If Z is effectively 0 (common for 2D map blips), resolve terrain height or use waypoint TP.
    let target = if pos.z.abs() < 0.05 {
        if let Some(h) = terrain_height(pos.x, pos.y) {
            Vec3::new(pos.x, pos.y, h + 1.5)
        } else if veh.is_none() {
            // Let VIper's built-in streaming-aware waypoint teleport land safely on ground.
            let _ = g.set_waypoint(pos);
            if me.teleport_to_waypoint().is_ok() {
                return Ok(pos);
            }
            Vec3::new(pos.x, pos.y, 60.0)
        } else {
            Vec3::new(pos.x, pos.y, 60.0)
        }
    } else {
        Vec3::new(pos.x, pos.y, pos.z + 1.0)
    };

    if let Some(v) = veh {
        v.set_position(target)?;
    } else {
        me.teleport(target)?;
    }
    Ok(target)
}

/// One-click teleport to the nearest active mission blip (skipping blips within 3 m unless it is
/// the only one). Falls back to the active map waypoint if no mission blip is currently active.
pub fn teleport_nearest_mission_blip(g: &Game<'_>) -> Result<String> {
    let missions = active_mission_blips(g);
    if let Some(chosen) = missions
        .iter()
        .find(|b| b.distance > 3.0)
        .or_else(|| missions.first())
    {
        let dest = teleport_safely(g, chosen.position)?;
        let msg = format!(
            "Teleported to {} ({:.0} m) @ {:.0}, {:.0}, {:.0}",
            chosen.label, chosen.distance, dest.x, dest.y, dest.z
        );
        let _ = g.notify(&msg);
        viper::log!("mission-selector: {msg}");
        return Ok(msg);
    }

    if let Some(wp) = natives::get_waypoint_coords(g) {
        let here = g.player().and_then(|p| p.position()).unwrap_or(Vec3::ZERO);
        let dist = here.distance(wp);
        let dest = teleport_safely(g, wp)?;
        let msg = format!(
            "No mission blip found; teleported to Waypoint ({dist:.0} m) @ {:.0}, {:.0}, {:.0}",
            dest.x, dest.y, dest.z
        );
        let _ = g.notify(&msg);
        viper::log!("mission-selector: {msg}");
        return Ok(msg);
    }

    let _ = g.notify("No active mission blip or waypoint found (open All Map Blips in F10)");
    Err(Error::NotFound)
}
