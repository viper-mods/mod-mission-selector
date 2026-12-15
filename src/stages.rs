//! Verified-safe Checkpoint & Mid-Mission Stage Jump helpers.
//!
//! Only exposes transitions backed by verified GTA VI script/controller state:
//! - Active story mission controller (`MOD_CONTROLLER` `0xB63FE7D7`):
//!   - Advance to next checkpoint via verified fail-screen Skip Checkpoint (X) patch.
//!   - Pass / complete active mission via verified `MissionManager::PassMission` (`Game::skip_mission`).
//!   - Restart active mission script cleanly from Stage 0 (with automatic pre-replay save backup).
//! - Active mission objective blips (live `BlipCategory::Mission` markers):
//!   - Ground-safe warp + waypoint lock directly to any live mission objective/stage marker.
//! - Player-captured mid-mission stage bookmarks (up to [`MAX_BOOKMARKS`] recent positions).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use viper::{Game, Vec3};

use crate::blips::{self, ActiveBlip, BlipCategory};
use crate::missions::{self, LaunchedScript, RunningScriptInfo};
use crate::natives;

/// Maximum number of player-captured mid-mission stage bookmarks retained in memory.
pub const MAX_BOOKMARKS: usize = 6;

/// Player-captured mid-mission stage bookmark.
#[derive(Clone, Debug, PartialEq)]
pub struct StageBookmark {
    pub id: u32,
    pub label: String,
    pub position: Vec3,
    pub script_hash: Option<u32>,
}

/// Verified safe action attached to one row of the Checkpoints & Stage Jump menu.
#[derive(Clone, Debug, PartialEq)]
pub enum StageAction {
    InfoOnly,
    EnableSkipCheckpoint,
    PassCurrentMission,
    RestartActiveMission {
        thread_id: u32,
        name_hash: u32,
    },
    JumpToObjective {
        label: String,
        position: Vec3,
    },
    CaptureBookmark,
    JumpToBookmark {
        id: u32,
        label: String,
        position: Vec3,
    },
}

/// One display row in the Checkpoints & Stage Jump submenu.
#[derive(Clone, Debug, PartialEq)]
pub struct StageItem {
    pub title: String,
    pub detail: String,
    pub description: String,
    pub action: StageAction,
}

/// Pure snapshot of live mission/checkpoint state used to construct the safe stage list.
#[derive(Clone, Debug)]
pub struct StageSnapshot {
    pub controller: Option<RunningScriptInfo>,
    pub active_launched: Option<(u32, u32, String)>,
    pub mission_blips: Vec<ActiveBlip>,
    pub bookmarks: Vec<StageBookmark>,
}

/// Captures a new stage bookmark into `bookmarks`, keeping at most [`MAX_BOOKMARKS`] newest entries.
pub fn record_bookmark(
    bookmarks: &mut Vec<StageBookmark>,
    next_id: &mut u32,
    position: Vec3,
    script_hash: Option<u32>,
    label_hint: Option<&str>,
) -> StageBookmark {
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    let label = match label_hint {
        Some(h) if !h.trim().is_empty() => format!("Stage #{id}: {}", h.trim()),
        _ => match script_hash {
            Some(h) => format!("Stage #{id} ({h:#010x})"),
            None => format!("Stage Bookmark #{id}"),
        },
    };
    let bm = StageBookmark {
        id,
        label,
        position,
        script_hash,
    };
    bookmarks.insert(0, bm.clone());
    if bookmarks.len() > MAX_BOOKMARKS {
        bookmarks.truncate(MAX_BOOKMARKS);
    }
    bm
}

/// Builds the verified-safe Checkpoints & Mid-Mission Stage Jump list from a [`StageSnapshot`].
pub fn build_stage_items(snap: &StageSnapshot) -> Vec<StageItem> {
    let mut items = Vec::new();

    if let Some(ctl) = &snap.controller {
        items.push(StageItem {
            title: String::from("Advance to Next Checkpoint (Skip Checkpoint X)"),
            detail: format!("ctl tid {}", ctl.thread_id),
            description: String::from(
                "Enables verified Skip Checkpoint (X) on the mission fail screen so the game advances cleanly to the next checkpoint",
            ),
            action: StageAction::EnableSkipCheckpoint,
        });
        items.push(StageItem {
            title: String::from("Pass / Complete Current Mission"),
            detail: String::from("PassMission"),
            description: String::from(
                "Triggers GTA VI's native mission-pass & cleanup routine (Game::skip_mission)",
            ),
            action: StageAction::PassCurrentMission,
        });
        items.push(StageItem {
            title: String::from("Restart Active Mission From Start"),
            detail: format!("{:#010x}", ctl.name_hash),
            description: String::from(
                "Snapshots your save first (if Auto-Backup is ON), then cleanly restarts the active mission thread",
            ),
            action: StageAction::RestartActiveMission {
                thread_id: ctl.thread_id,
                name_hash: ctl.name_hash,
            },
        });
    } else if let Some((tid, hash, label)) = &snap.active_launched {
        items.push(StageItem {
            title: format!("Restart Active Script ({label})"),
            detail: format!("tid {tid}"),
            description: String::from(
                "Snapshots your save first (if Auto-Backup is ON), then relaunches this script from Stage 0",
            ),
            action: StageAction::RestartActiveMission {
                thread_id: *tid,
                name_hash: *hash,
            },
        });
    } else {
        items.push(StageItem {
            title: String::from("No Active Story Mission Controller"),
            detail: String::from("Free Roam"),
            description: String::from(
                "Start or replay a story mission to unlock native checkpoint skip/pass controls; live objective & bookmark jumps still work below",
            ),
            action: StageAction::InfoOnly,
        });
    }

    // Verified live mission/objective markers (`BlipCategory::Mission`).
    for (idx, b) in snap.mission_blips.iter().enumerate() {
        let stage_num = idx + 1;
        items.push(StageItem {
            title: format!("Objective Stage {stage_num}: {}", b.label),
            detail: format!("{:.0} m", b.distance),
            description: format!(
                "Ground-safe jump to active mission marker @ {:.0}, {:.0}, {:.0}",
                b.position.x, b.position.y, b.position.z
            ),
            action: StageAction::JumpToObjective {
                label: b.label.clone(),
                position: b.position,
            },
        });
    }

    // Capture current position as a mid-mission stage bookmark.
    items.push(StageItem {
        title: String::from("Bookmark Current Stage Position"),
        detail: format!("{}/{MAX_BOOKMARKS}", snap.bookmarks.len()),
        description: String::from(
            "Saves your current coordinates so you can jump straight back to this point safely",
        ),
        action: StageAction::CaptureBookmark,
    });

    for bm in &snap.bookmarks {
        items.push(StageItem {
            title: format!("Jump -> {}", bm.label),
            detail: format!("{:.0}, {:.0}", bm.position.x, bm.position.y),
            description: format!(
                "Teleport safely to saved bookmark @ {:.0}, {:.0}, {:.0}",
                bm.position.x, bm.position.y, bm.position.z
            ),
            action: StageAction::JumpToBookmark {
                id: bm.id,
                label: bm.label.clone(),
                position: bm.position,
            },
        });
    }

    items
}

/// Collects a live [`StageSnapshot`] safely from the running game.
pub fn snapshot_live_stages(
    g: &Game<'_>,
    launched: &[LaunchedScript],
    bookmarks: &[StageBookmark],
) -> StageSnapshot {
    let scripts = missions::running_scripts(g);
    let controller = scripts.into_iter().find(|s| s.is_controller);
    let active_launched = launched
        .iter()
        .rev()
        .find(|s| natives::is_thread_active(g, s.thread_id))
        .map(|s| (s.thread_id, s.name_hash, s.label.clone()));
    let mission_blips: Vec<ActiveBlip> = blips::scan_active_blips(g)
        .into_iter()
        .filter(|b| b.category == BlipCategory::Mission)
        .collect();
    StageSnapshot {
        controller,
        active_launched,
        mission_blips,
        bookmarks: bookmarks.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_roam_snapshot_shows_safe_info_and_objectives_without_unsafe_actions() {
        let snap = StageSnapshot {
            controller: None,
            active_launched: None,
            mission_blips: alloc::vec![ActiveBlip {
                id: 1,
                type_hash: 0x1234,
                label: String::from("Mission Objective"),
                category: BlipCategory::Mission,
                position: Vec3::new(100.0, 200.0, 10.0),
                distance: 42.0,
                entity_attached: false,
            }],
            bookmarks: Vec::new(),
        };
        let items = build_stage_items(&snap);
        assert!(matches!(items[0].action, StageAction::InfoOnly));
        assert!(matches!(items[1].action, StageAction::JumpToObjective { .. }));
        assert!(matches!(items[2].action, StageAction::CaptureBookmark));
        assert!(!items
            .iter()
            .any(|i| matches!(i.action, StageAction::PassCurrentMission | StageAction::EnableSkipCheckpoint)));
    }

    #[test]
    fn active_mission_controller_unlocks_verified_checkpoint_and_pass_stages() {
        let snap = StageSnapshot {
            controller: Some(RunningScriptInfo {
                thread_id: 77,
                name_hash: missions::MOD_CONTROLLER_HASH,
                statics_len: 16384,
                is_controller: true,
            }),
            active_launched: None,
            mission_blips: Vec::new(),
            bookmarks: Vec::new(),
        };
        let items = build_stage_items(&snap);
        assert!(matches!(items[0].action, StageAction::EnableSkipCheckpoint));
        assert!(matches!(items[1].action, StageAction::PassCurrentMission));
        assert!(matches!(
            items[2].action,
            StageAction::RestartActiveMission {
                thread_id: 77,
                name_hash: missions::MOD_CONTROLLER_HASH
            }
        ));
    }

    #[test]
    fn bookmark_recording_rotates_cleanly_at_max_bookmarks() {
        let mut bookmarks = Vec::new();
        let mut next_id = 1u32;
        for i in 0..9 {
            record_bookmark(
                &mut bookmarks,
                &mut next_id,
                Vec3::new(i as f32, 0.0, 5.0),
                Some(0xABCD_1234),
                None,
            );
        }
        assert_eq!(bookmarks.len(), MAX_BOOKMARKS);
        assert_eq!(bookmarks[0].id, 9);
        assert_eq!(bookmarks[MAX_BOOKMARKS - 1].id, 4);
    }
}
