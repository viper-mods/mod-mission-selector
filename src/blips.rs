//! Live map blip enumeration, mission/objective blip classification, and ground-safe teleport.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use viper::{BlipType, Error, Game, Result, Vec3};
use viper_rt::engine::{gameui, plausible, rd, terrain_height};
use viper_rt::hash::joaat;
use viper_rt::layout::game::{self as g, blip, pool};
use viper_rt::link::game_addr;
use viper_rt::sys::{self, Region};

use crate::natives;

const USER_SPACE_MIN: usize = 0x1_0000;
const USER_SPACE_MAX: usize = 0x0000_7FFF_FFFF_0000;
const MIN_BLIP_STRIDE: usize = 336;
const MAX_BLIP_STRIDE: usize = 4096;
const MAX_BLIP_CAP: usize = 8192;
const POOL_HEADER_SIZE: usize = pool::CAPACITY + core::mem::size_of::<u32>();

// Compile-time guarantees that every pool header field and blip field read during
// scanning fits strictly inside the verified span sizes.
const _: () = {
    assert!(pool::STORAGE + core::mem::size_of::<usize>() <= POOL_HEADER_SIZE);
    assert!(pool::STRIDE + core::mem::size_of::<u32>() <= POOL_HEADER_SIZE);
    assert!(pool::CAPACITY + core::mem::size_of::<u32>() <= POOL_HEADER_SIZE);
    assert!(blip::TYPE + core::mem::size_of::<u32>() <= MIN_BLIP_STRIDE);
    assert!(blip::ID + core::mem::size_of::<u32>() <= MIN_BLIP_STRIDE);
    assert!(blip::REMOVING + core::mem::size_of::<u8>() <= MIN_BLIP_STRIDE);
};

#[inline]
fn in_user_space(addr: usize) -> bool {
    (USER_SPACE_MIN..USER_SPACE_MAX).contains(&addr)
}

/// Returns `true` iff every byte in `[addr, addr + len)` lies in user-space,
/// committed (`MEM_COMMIT`), readable memory without `PAGE_GUARD` or `PAGE_NOACCESS`.
fn is_span_readable(
    addr: usize,
    len: usize,
    query_fn: &impl Fn(usize) -> Option<Region>,
) -> bool {
    if len == 0 || !in_user_space(addr) {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    if !in_user_space(end - 1) {
        return false;
    }
    let mut cur = addr;
    while cur < end {
        let Some(r) = query_fn(cur) else {
            return false;
        };
        if !r.readable() {
            return false;
        }
        let Some(r_end) = r.base.checked_add(r.size) else {
            return false;
        };
        if cur < r.base || r_end <= cur {
            return false;
        }
        cur = r_end;
    }
    true
}

/// Walks every pool slot `i` in `0..cap` at `storage + i * stride` whose entire
/// `[ptr, ptr + slot_len)` byte span is backed by committed, readable memory.
///
/// The blip pool reserves virtual address space for its full capacity upfront and
/// commits 64 KiB pages on demand, so scanning past the last committed chunk (e.g.
/// `storage + 0xfff0 + 0x140` crossing a 64 KiB boundary into `MEM_RESERVE`) faults
/// with `0xC0000005` unless every slot's full `[ptr, ptr + slot_len)` span is checked.
///
/// Caches the active readable region to avoid per-slot `VirtualQueryEx` calls and
/// skips directly over uncommitted / unreadable regions in O(1).
fn for_each_readable_slot(
    storage: usize,
    stride: usize,
    cap: usize,
    slot_len: usize,
    query_fn: impl Fn(usize) -> Option<Region>,
    mut visit: impl FnMut(usize, usize),
) {
    if !plausible(storage) || stride == 0 || slot_len == 0 || slot_len > stride || cap == 0 {
        return;
    }
    let Some(total_bytes) = stride.checked_mul(cap) else {
        return;
    };
    let Some(pool_end) = storage.checked_add(total_bytes) else {
        return;
    };
    if !in_user_space(pool_end - 1) {
        return;
    }

    let mut cached_base: usize = 0;
    let mut cached_end: usize = 0;
    let mut i: usize = 0;

    while i < cap {
        let ptr = storage + i * stride;
        let slot_end = ptr + slot_len;

        // Fast path: entire slot lies inside the last verified readable region.
        if ptr >= cached_base && slot_end <= cached_end {
            visit(i, ptr);
            i += 1;
            continue;
        }

        // Slow path: verify `[ptr, slot_end)` region by region.
        let mut cur = ptr;
        let mut ok = true;
        let mut skip_until: Option<usize> = None;
        let mut last_readable: Option<(usize, usize)> = None;

        while cur < slot_end {
            let Some(r) = query_fn(cur) else {
                return;
            };
            let Some(r_end) = r.base.checked_add(r.size) else {
                return;
            };
            if cur < r.base || r_end <= cur {
                return;
            }
            if !r.readable() {
                ok = false;
                skip_until = Some(r_end);
                break;
            }
            last_readable = Some((r.base, r_end));
            cur = r_end;
        }

        if ok {
            if let Some((b, e)) = last_readable {
                cached_base = b;
                cached_end = e;
            }
            visit(i, ptr);
            i += 1;
        } else if let Some(unreadable_end) = skip_until {
            cached_base = 0;
            cached_end = 0;
            if unreadable_end <= storage {
                return;
            }
            let offset = unreadable_end - storage;
            let next_i = offset.div_ceil(stride);
            i = if next_i <= i { i + 1 } else { next_i };
        } else {
            return;
        }
    }
}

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

    // SAFETY: `BLIP_POOL` is pinned by `viper_layout::game::BLIP_POOL_READ`. Every header and
    // candidate slot span `[ptr, ptr + stride)` is verified committed and readable via
    // `VirtualQueryEx` (`viper_rt::sys::query`) before dereferencing, and every non-zero blip ID
    // is validated against `gameui::blip_from_id(id) == ptr`.
    unsafe {
        let pool_global = game_addr(g::BLIP_POOL);
        if !is_span_readable(pool_global, core::mem::size_of::<usize>(), &sys::query) {
            return out;
        }
        let pool_ptr = rd::<usize>(pool_global);
        if !plausible(pool_ptr) || !is_span_readable(pool_ptr, POOL_HEADER_SIZE, &sys::query) {
            return out;
        }
        let storage = rd::<usize>(pool_ptr + pool::STORAGE);
        let stride = rd::<u32>(pool_ptr + pool::STRIDE) as usize;
        let cap = rd::<u32>(pool_ptr + pool::CAPACITY) as usize;
        if !plausible(storage)
            || !(MIN_BLIP_STRIDE..=MAX_BLIP_STRIDE).contains(&stride)
            || !(1..=MAX_BLIP_CAP).contains(&cap)
        {
            return out;
        }

        for_each_readable_slot(storage, stride, cap, stride, sys::query, |_i, ptr| {
            let id = rd::<u32>(ptr + blip::ID);
            if id == 0 {
                return;
            }
            // Verify this pool slot is genuinely live in BlipMgr.
            if gameui::blip_from_id(id) != ptr {
                return;
            }
            if rd::<u8>(ptr + blip::REMOVING) != 0 {
                return;
            }
            // Read blip coordinates directly from BlipMgr's point provider instead of calling
            // HUD::DOES_BLIP_EXIST / GET_BLIP_COORDS / IS_BLIP_ATTACHED_TO_ANY_ENTITY, which
            // dereference a script-thread lock and crash with 0xC0000005 when invoked from
            // VIper's cheat-input hook thread.
            let Some(fields) = gameui::blip_fields(id) else {
                return;
            };
            if fields.removing != 0 {
                return;
            }
            let Some(p) = fields.point else {
                return;
            };
            let position = Vec3::new(p[0], p[1], p[2]);
            if !position.is_finite() || (position.x == 0.0 && position.y == 0.0) {
                return;
            }

            let type_hash = fields.type_hash;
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
        });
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

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_READONLY: u32 = 0x02;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE: u32 = 0x10;
    const PAGE_GUARD: u32 = 0x100;

    fn lookup_region(regions: &[Region], addr: usize) -> Option<Region> {
        regions
            .iter()
            .copied()
            .find(|r| addr >= r.base && addr < r.base.saturating_add(r.size))
    }

    #[test]
    fn exact_64k_crash_boundary_skips_slot_195_at_0xfff0() {
        // Exact parameters from the live 0xC0000005 crash dump:
        // storage = 0x265d30000, stride = 0x150 (336), cap = 0xce4 (3300),
        // slot 195 (0xc3) has offset 0xfff0 and blip::ID at +0x140 -> 0x265d40130 (MEM_RESERVE).
        let storage: usize = 0x2_65d3_0000;
        let stride: usize = 0x150;
        let cap: usize = 0xce4;
        let regions = [
            Region {
                base: storage,
                size: 0x1_0000,
                committed: true,
                protect: PAGE_READWRITE,
            },
            Region {
                base: storage + 0x1_0000,
                size: 0x10_0000,
                committed: false,
                protect: 0,
            },
        ];

        let queries = Cell::new(0usize);
        let mut visited = Vec::new();
        for_each_readable_slot(
            storage,
            stride,
            cap,
            stride,
            |addr| {
                queries.set(queries.get() + 1);
                lookup_region(&regions, addr)
            },
            |i, ptr| {
                assert!(
                    ptr + blip::ID + core::mem::size_of::<u32>() <= storage + 0x1_0000,
                    "slot {i} at {ptr:#x} would read blip::ID past 64 KiB committed region"
                );
                assert!(
                    ptr + stride <= storage + 0x1_0000,
                    "slot {i} at {ptr:#x} extends past 64 KiB committed region"
                );
                visited.push((i, ptr));
            },
        );

        assert_eq!(visited.len(), 195);
        assert_eq!(visited[0], (0, storage));
        assert_eq!(visited[194], (194, storage + 194 * stride));
        assert_eq!(194 * stride, 0xfea0);
        assert_eq!(195 * stride, 0xfff0);
        // Must NOT visit slot 195 (offset 0xfff0 -> +0x140 crosses into 0x10130).
        assert!(!visited.iter().any(|&(i, _)| i == 195));
        // Region caching + O(1) skip over reserved tail keeps VirtualQuery calls minimal.
        assert!(queries.get() <= 4, "expected <= 4 queries, got {}", queries.get());
    }

    #[test]
    fn real_64k_buffer_never_reads_past_end_at_0xfff0() {
        // Backing 64 KiB buffer (8-byte aligned so `plausible(storage)` holds).
        let mut backing = alloc::vec![0u64; 0x1_0000 / 8];
        let buf_ptr = backing.as_mut_ptr() as usize;
        let stride: usize = 0x150;
        let cap: usize = 0xce4;

        // Plant recognizable IDs at slot 0 and the last in-bounds slot 194 (off = 0xfea0).
        // SAFETY: both offsets lie strictly inside the 64 KiB `backing` allocation.
        unsafe {
            let bytes = backing.as_mut_ptr() as *mut u8;
            (bytes.add(blip::ID) as *mut u32).write_unaligned(0x1111_2222);
            (bytes.add(194 * stride + blip::ID) as *mut u32).write_unaligned(0x3333_4444);
            bytes.add(194 * stride + blip::REMOVING).write(0);
        }

        let regions = [
            Region {
                base: buf_ptr,
                size: 0x1_0000,
                committed: true,
                protect: PAGE_READWRITE,
            },
            Region {
                base: buf_ptr + 0x1_0000,
                size: 0x20_0000,
                committed: false,
                protect: 0,
            },
        ];

        let mut seen_ids = Vec::new();
        for_each_readable_slot(
            buf_ptr,
            stride,
            cap,
            stride,
            |addr| lookup_region(&regions, addr),
            |i, ptr| {
                let off = ptr - buf_ptr;
                assert!(off + stride <= 0x1_0000);
                // SAFETY: verified strictly within the 64 KiB `backing` buffer above.
                let id = unsafe { rd::<u32>(ptr + blip::ID) };
                let removing = unsafe { rd::<u8>(ptr + blip::REMOVING) };
                if id != 0 && removing == 0 {
                    seen_ids.push((i, id));
                }
            },
        );

        assert_eq!(seen_ids, alloc::vec![(0, 0x1111_2222), (194, 0x3333_4444)]);
    }

    #[test]
    fn slot_straddling_two_committed_regions_is_visited() {
        let storage: usize = 0x2_65d3_0000;
        let stride: usize = 0x150;
        let cap: usize = 200;
        let regions = [
            Region {
                base: storage,
                size: 0x1_0000,
                committed: true,
                protect: PAGE_READWRITE,
            },
            Region {
                base: storage + 0x1_0000,
                size: 0x1_0000,
                committed: true,
                protect: PAGE_READONLY,
            },
        ];

        let mut visited = Vec::new();
        for_each_readable_slot(
            storage,
            stride,
            cap,
            stride,
            |addr| lookup_region(&regions, addr),
            |i, _| visited.push(i),
        );

        assert_eq!(visited.len(), cap);
        assert!(visited.contains(&195));
    }

    #[test]
    fn skips_uncommitted_hole_and_visits_later_committed_chunk() {
        let storage: usize = 0x2_65d3_0000;
        let stride: usize = 0x150;
        let cap: usize = 500;
        let regions = [
            Region {
                base: storage,
                size: 0x1_0000,
                committed: true,
                protect: PAGE_READWRITE,
            },
            Region {
                base: storage + 0x1_0000,
                size: 0x1_0000,
                committed: false,
                protect: 0,
            },
            Region {
                base: storage + 0x2_0000,
                size: 0x2_0000,
                committed: true,
                protect: PAGE_READWRITE,
            },
        ];

        let mut visited = Vec::new();
        for_each_readable_slot(
            storage,
            stride,
            cap,
            stride,
            |addr| lookup_region(&regions, addr),
            |i, ptr| {
                let in_first = ptr >= storage && ptr + stride <= storage + 0x1_0000;
                let in_third =
                    ptr >= storage + 0x2_0000 && ptr + stride <= storage + 0x4_0000;
                assert!(in_first || in_third, "slot {i} at {ptr:#x} overlapped hole");
                visited.push(i);
            },
        );

        // First chunk: 0..=194 (195 slots).
        // Hole: [0x10000, 0x20000). First slot starting at >= 0x20000 is ceil(0x20000 / 0x150) = 391.
        assert!(visited.contains(&0));
        assert!(visited.contains(&194));
        assert!(!visited.contains(&195));
        assert!(!visited.contains(&390));
        assert!(visited.contains(&391));
        assert!(visited.contains(&499));
    }

    #[test]
    fn rejects_guard_noaccess_execute_only_and_tiny_regions() {
        let base: usize = 0x2_65d3_0000;
        let bad_protects = [
            (true, PAGE_GUARD | PAGE_READWRITE),
            (true, PAGE_NOACCESS),
            (true, PAGE_EXECUTE),
            (false, PAGE_READWRITE),
        ];

        for (committed, protect) in bad_protects {
            let regions = [Region {
                base,
                size: 0x1_0000,
                committed,
                protect,
            }];
            assert!(!is_span_readable(base, 16, &|a| lookup_region(&regions, a)));

            let mut count = 0usize;
            for_each_readable_slot(
                base,
                0x150,
                10,
                0x150,
                |a| lookup_region(&regions, a),
                |_, _| count += 1,
            );
            assert_eq!(count, 0);
        }

        // Committed region smaller than slot size (0x100 < 0x150) followed by MEM_RESERVE.
        let tiny = [
            Region {
                base,
                size: 0x100,
                committed: true,
                protect: PAGE_READWRITE,
            },
            Region {
                base: base + 0x100,
                size: 0x1_0000,
                committed: false,
                protect: 0,
            },
        ];
        assert!(!is_span_readable(base, 0x150, &|a| lookup_region(&tiny, a)));
        let mut count = 0usize;
        for_each_readable_slot(
            base,
            0x150,
            10,
            0x150,
            |a| lookup_region(&tiny, a),
            |_, _| count += 1,
        );
        assert_eq!(count, 0);
    }

    #[test]
    fn handles_failed_query_zero_size_and_overflow_safely() {
        let base: usize = 0x2_65d3_0000;

        // VirtualQuery returning None.
        assert!(!is_span_readable(base, 16, &|_| None));
        let mut count = 0usize;
        for_each_readable_slot(base, 0x150, 10, 0x150, |_| None, |_, _| count += 1);
        assert_eq!(count, 0);

        // Malformed zero-size region must not infinite-loop.
        let zero_region = |_| {
            Some(Region {
                base,
                size: 0,
                committed: true,
                protect: PAGE_READWRITE,
            })
        };
        assert!(!is_span_readable(base, 16, &zero_region));
        for_each_readable_slot(base, 0x150, 10, 0x150, zero_region, |_, _| count += 1);
        assert_eq!(count, 0);

        // Overflowing pool size or end past user space.
        for_each_readable_slot(
            USER_SPACE_MAX - 0x100,
            0x150,
            10,
            0x150,
            |_| {
                Some(Region {
                    base: USER_SPACE_MAX - 0x1000,
                    size: 0x2000,
                    committed: true,
                    protect: PAGE_READWRITE,
                })
            },
            |_, _| count += 1,
        );
        assert_eq!(count, 0);
    }
}
