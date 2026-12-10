//! Story chapters / mission hubs catalog, script thread launcher, running script inspector,
//! and active mission status / skip / abort helpers.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use viper::{Error, Game, Result, Vec3};
use viper_rt::hash::joaat;

use crate::{blips, natives};

/// The mission-flow controller module hash checked by `Game::skip_mission` (`crates/viper-rt/src/script.rs`).
pub const MOD_CONTROLLER_HASH: u32 = 0xB63F_E7D7;
/// Default stack size passed to `START_NEW_SCRIPT_WITH_NAME_HASH`.
pub const DEFAULT_SCRIPT_STACK: i32 = 4096;

#[derive(Clone, Copy)]
pub struct ChapterEntry {
    pub chapter: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub position: Vec3,
    /// Optional script name candidates to probe with `DOES_SCRIPT_WITH_NAME_HASH_EXIST`.
    pub script_candidates: &'static [&'static str],
}

/// Curated GTA VI story chapters, mission hubs, and safehouse start points.
/// Selecting an entry probes any associated mission script (launching it if present in this build)
/// and teleports the player to the chapter's hub / trigger area.
pub const STORY_CHAPTERS: &[ChapterEntry] = &[
    ChapterEntry {
        chapter: "Leonida Keys",
        title: "Jason's House (Keys Hub)",
        subtitle: "Early-game safehouse & Leonida Keys mission hub",
        position: Vec3::new(-2351.63, -5522.83, 8.42),
        script_candidates: &["keys_intro", "jason_house", "ch1_intro"],
    },
    ChapterEntry {
        chapter: "Leonida Keys",
        title: "Watson Bay Safehouse",
        subtitle: "Keys coastal hideout & boat staging area",
        position: Vec3::new(-2202.06, -5238.58, 3.50),
        script_candidates: &["watson_bay", "keys_dock"],
    },
    ChapterEntry {
        chapter: "Leonida Keys",
        title: "Key Lento Residence",
        subtitle: "Leonida Keys residential hub",
        position: Vec3::new(-2214.50, -5454.20, 3.60),
        script_candidates: &["key_lento"],
    },
    ChapterEntry {
        chapter: "Leonida Keys",
        title: "Manatee Motel",
        subtitle: "Keys highway motel rendezvous",
        position: Vec3::new(-3018.10, -4118.74, 2.90),
        script_candidates: &["manatee_motel"],
    },
    ChapterEntry {
        chapter: "Vice City & Bay",
        title: "Raul's Houseboat",
        subtitle: "Raul Bautista heist & bay staging hub",
        position: Vec3::new(-785.47, -1984.69, 1.31),
        script_candidates: &["raul_heist", "raul_houseboat"],
    },
    ChapterEntry {
        chapter: "Vice City & Bay",
        title: "Kingfishers Stilt House",
        subtitle: "Bayside stilt house mission area",
        position: Vec3::new(79.04, -3049.01, 2.40),
        script_candidates: &["kingfishers"],
    },
    ChapterEntry {
        chapter: "Vice City & Bay",
        title: "Southside Hub",
        subtitle: "Vice City Southside neighborhood & motels",
        position: Vec3::new(-1356.46, -726.73, 4.48),
        script_candidates: &["southside_hub"],
    },
    ChapterEntry {
        chapter: "Vice City & Bay",
        title: "Sunrise & Velvet Palm Motels",
        subtitle: "Mid-story Vice City motel strip",
        position: Vec3::new(-947.42, -930.32, 3.20),
        script_candidates: &["sunrise_motel", "velvet_palm"],
    },
    ChapterEntry {
        chapter: "Vice City & Bay",
        title: "Calder & Sunlite District",
        subtitle: "East Vice City / Beachside area",
        position: Vec3::new(1840.19, 347.09, 3.90),
        script_candidates: &["calder_house", "sunlite_motel"],
    },
    ChapterEntry {
        chapter: "Vice City & Bay",
        title: "Ardler Estate",
        subtitle: "North-east Vice City upscale estate",
        position: Vec3::new(1438.60, 2111.10, 5.00),
        script_candidates: &["ardler_house"],
    },
    ChapterEntry {
        chapter: "West Coast & Islands",
        title: "Plaza Island Motel",
        subtitle: "West island motel & coastal missions",
        position: Vec3::new(-5151.67, -3125.22, 3.90),
        script_candidates: &["plaza_island"],
    },
    ChapterEntry {
        chapter: "West Coast & Islands",
        title: "Abandoned Cabin (West Coast)",
        subtitle: "Secluded coastal hideout",
        position: Vec3::new(-4536.23, -2379.90, 2.92),
        script_candidates: &["abandoned_cabin"],
    },
    ChapterEntry {
        chapter: "North Leonida",
        title: "Starlet Motel",
        subtitle: "North-west Leonida highway hub",
        position: Vec3::new(-5338.86, 3504.67, 67.00),
        script_candidates: &["starlet_motel"],
    },
    ChapterEntry {
        chapter: "North Leonida",
        title: "Big Day Motel",
        subtitle: "Central-north Leonida staging area",
        position: Vec3::new(-2787.20, 4519.99, 24.24),
        script_candidates: &["big_day_motel"],
    },
    ChapterEntry {
        chapter: "North Leonida",
        title: "Hillside Winery",
        subtitle: "Northern highlands winery estate",
        position: Vec3::new(-3866.96, 5318.86, 56.51),
        script_candidates: &["hillside_winery"],
    },
    ChapterEntry {
        chapter: "North Leonida",
        title: "Lake View Cabin",
        subtitle: "Lake Leonida northern cabin",
        position: Vec3::new(-2019.21, 7045.94, 41.80),
        script_candidates: &["lake_view_cabin"],
    },
    ChapterEntry {
        chapter: "North Leonida",
        title: "Grayson Motel",
        subtitle: "Far north-west Leonida motel",
        position: Vec3::new(-4238.50, 7337.77, 51.92),
        script_candidates: &["grayson_motel"],
    },
];

#[derive(Clone, Debug)]
pub struct LaunchedScript {
    pub label: String,
    pub name_hash: u32,
    pub thread_id: u32,
}

#[derive(Clone, Debug)]
pub struct RunningScriptInfo {
    pub thread_id: u32,
    pub name_hash: u32,
    pub statics_len: usize,
    pub is_controller: bool,
}

/// Parses either a `0x...` hex hash or a plain script name (hashed with `joaat`).
pub fn parse_script_hash(input: &str) -> Option<(String, u32)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        let h = u32::from_str_radix(hex, 16).ok()?;
        return Some((format!("{h:#010x}"), h));
    }
    Some((trimmed.to_string(), joaat(trimmed)))
}

/// Launches a script cleanly by hash after verifying it exists via
/// `SCRIPT::DOES_SCRIPT_WITH_NAME_HASH_EXIST`.
pub fn launch_script_by_hash(
    g: &Game<'_>,
    label: &str,
    script_hash: u32,
    launched: &mut Vec<LaunchedScript>,
) -> Result<u32> {
    if !natives::does_script_exist(g, script_hash) {
        return Err(Error::NotFound);
    }
    let tid = natives::start_new_script_with_name_hash(g, script_hash, DEFAULT_SCRIPT_STACK)
        .ok_or(Error::Refused("START_NEW_SCRIPT_WITH_NAME_HASH returned 0"))?;
    natives::release_script_hash(g, script_hash);
    launched.push(LaunchedScript {
        label: label.to_string(),
        name_hash: script_hash,
        thread_id: tid,
    });
    viper::log!(
        "mission-selector: started script '{}' ({:#010x}) -> thread {}",
        label,
        script_hash,
        tid
    );
    Ok(tid)
}

/// Launches a chapter entry: probes any candidate mission scripts first, then teleports the
/// player to the chapter hub and sets a map waypoint.
pub fn launch_chapter(
    g: &Game<'_>,
    entry: &ChapterEntry,
    launched: &mut Vec<LaunchedScript>,
) -> Result<String> {
    let mut started_script: Option<(&str, u32)> = None;
    for &cand in entry.script_candidates {
        let h = joaat(cand);
        if natives::does_script_exist(g, h) {
            if let Ok(tid) = launch_script_by_hash(g, cand, h, launched) {
                started_script = Some((cand, tid));
                break;
            }
        }
    }

    let _ = blips::teleport_safely(g, entry.position)?;
    let _ = g.set_waypoint(entry.position);

    let msg = if let Some((name, tid)) = started_script {
        format!("Launched {} (script '{name}' tid {tid})", entry.title)
    } else {
        format!("Warped to {} ({})", entry.title, entry.chapter)
    };
    let _ = g.notify(&msg);
    viper::log!("mission-selector: {msg}");
    Ok(msg)
}

/// Lists all currently running script threads via `Game::scripts()`, marking the mission
/// controller if present.
pub fn running_scripts(g: &Game<'_>) -> Vec<RunningScriptInfo> {
    let mut list: Vec<RunningScriptInfo> = g
        .scripts()
        .into_iter()
        .map(|s| {
            let tid = s.id();
            let h = natives::get_hash_of_thread(g, tid).unwrap_or_else(|| s.name_hash());
            RunningScriptInfo {
                thread_id: tid,
                name_hash: h,
                statics_len: s.statics_len().unwrap_or(0),
                is_controller: h == MOD_CONTROLLER_HASH,
            }
        })
        .collect();
    // Put mission controller & largest scripts first (mission scripts tend to have larger statics).
    list.sort_by(|a, b| {
        b.is_controller
            .cmp(&a.is_controller)
            .then_with(|| b.statics_len.cmp(&a.statics_len))
    });
    list
}

/// Replays (restarts) a running script thread by requesting exit, terminating it, and launching
/// a fresh instance of the same script hash.
pub fn replay_script_thread(
    g: &Game<'_>,
    thread_id: u32,
    name_hash: u32,
    launched: &mut Vec<LaunchedScript>,
) -> Result<u32> {
    let _ = natives::request_thread_exit(g, thread_id);
    let _ = natives::terminate_thread(g, thread_id);
    let label = format!("{name_hash:#010x}");
    launch_script_by_hash(g, &label, name_hash, launched)
}

/// Stops a running script thread cleanly (`_REQUEST_THREAD_EXIT` + `TERMINATE_THREAD`).
pub fn stop_script_thread(g: &Game<'_>, thread_id: u32) -> bool {
    let a = natives::request_thread_exit(g, thread_id);
    let b = natives::terminate_thread(g, thread_id);
    a || b
}

/// Aborts/resets active mission state: stops mod-launched mission threads, clears the mission flag,
/// clears cached objective text, and dismisses any stuck loading screen.
pub fn abort_or_reset_mission(g: &Game<'_>, launched: &mut Vec<LaunchedScript>) -> String {
    let mut stopped = 0usize;
    for s in launched.iter() {
        if natives::is_thread_active(g, s.thread_id) && stop_script_thread(g, s.thread_id) {
            viper::log!(
                "mission-selector: stopped launched script '{}' ({:#010x}) tid {}",
                s.label,
                s.name_hash,
                s.thread_id
            );
            stopped += 1;
        }
    }
    launched.retain(|s| natives::is_thread_active(g, s.thread_id));

    let flag_cleared = natives::set_mission_flag(g, false);
    natives::clear_cached_objective(g);
    natives::shutdown_loading_screen(g);
    let _ = natives::set_waypoint_off(g);

    let msg = format!(
        "Mission reset: stopped {stopped} launched script(s), mission flag {}",
        if flag_cleared { "cleared" } else { "unchanged" }
    );
    let _ = g.notify(&msg);
    viper::log!("mission-selector: {msg}");
    msg
}
