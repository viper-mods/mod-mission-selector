//! Mission Selector (`mission-selector`):
//!
//! - **Automatic Pre-Replay Save Backup & Clean Restore**: automatically snapshots live GTA VI
//!   save slots + player checkpoint state under `mods/mission-selector/backups/` (keeping the last
//!   5 timestamped backups with atomic writes and CRC32 integrity checks) before launching/replaying
//!   a mission, with one-click **Restore Pre-Replay Save** and optional post-replay reminder.
//! - **Checkpoints & Mid-Mission Stage Jump**: verified-safe checkpoint advance (`Skip Checkpoint`),
//!   native mission pass, clean mission restart, live objective stage jumps, and mid-mission stage
//!   position bookmarks.
//! - **One-click Teleport to Nearest Active Mission Blip** (plus a full list of all active
//!   mission/objective blips and all live map blips sorted by distance).
//! - **Story Chapters & Mission Hubs browser** + **Custom Script Launcher** (verifies script
//!   existence via `DOES_SCRIPT_WITH_NAME_HASH_EXIST` and starts via `START_NEW_SCRIPT_WITH_NAME_HASH`).
//! - **Running Scripts & Replay inspector** (`Game::scripts()` + `_GET_HASH_OF_THREAD` +
//!   `_REQUEST_THREAD_EXIT` / `TERMINATE_THREAD` + relaunch).
//! - **Active Mission Status & Helpers**: Skip / Pass active story mission (`Game::skip_mission`),
//!   Always Offer Skip Checkpoint (`Game::set_always_offer_skip_checkpoint`), Abort / Reset
//!   mission state (`SET_MISSION_FLAG(false)`, clear cached objective, stop launched threads),
//!   and Story State controls (`RelationshipLevel` & `CriminalStatus` from `viper::story`).
//! - **In-game menu**: default `F10`, rebindable in `mods/viper_mission_selector.toml`
//!   (`[keys] menu = "..."`) or VIper's Key Bindings tab.

#![cfg_attr(not(test), no_std)]
#![cfg_attr(test, allow(dead_code))]

extern crate alloc;

mod backups;
mod blips;
mod missions;
mod natives;
mod stages;

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use viper::menu::{Event, Menu, MenuHandler, Page, Row};
use viper::{
    Args, CriminalStatus, Error, Flow, Game, Key, Mod, RelationshipLevel, Result, TaskId,
};

use backups::{BackupManifest, MAX_BACKUPS};
use blips::ActiveBlip;
use missions::{ChapterEntry, LaunchedScript, RunningScriptInfo, STORY_CHAPTERS};
use stages::{StageAction, StageBookmark, StageItem};

#[cfg(not(test))]
viper::register!(register);

const STORE_ALWAYS_SKIP_CP: &str = "mission_selector.always_skip_checkpoint";
const STORE_AUTO_BACKUP: &str = "mission_selector.auto_backup";
const STORE_RESTORE_REMINDER: &str = "mission_selector.restore_reminder";
const SKIP_CP_INTERVAL_MS: u64 = 3_000;
const REPLAY_WATCH_INTERVAL_MS: u64 = 1_500;

// Menu page IDs.
const PAGE_MAIN: u32 = 0;
const PAGE_MISSION_BLIPS: u32 = 1;
const PAGE_ALL_BLIPS: u32 = 2;
const PAGE_CHAPTERS: u32 = 3;
const PAGE_CHAPTER_ITEMS: u32 = 4;
const PAGE_SCRIPTS: u32 = 5;
const PAGE_SCRIPT_DETAIL: u32 = 6;
const PAGE_HELPERS: u32 = 7;
const PAGE_STORY: u32 = 8;
const PAGE_BACKUPS: u32 = 9;
const PAGE_STAGES: u32 = 10;

// Main page row indices.
const MAIN_TP_NEAREST: usize = 0;
const MAIN_MISSION_BLIPS: usize = 1;
const MAIN_ALL_BLIPS: usize = 2;
const MAIN_CHAPTERS: usize = 3;
const MAIN_STAGES: usize = 4;
const MAIN_RESTORE_LATEST: usize = 5;
const MAIN_BACKUPS: usize = 6;
const MAIN_LAUNCH_SCRIPT: usize = 7;
const MAIN_SCRIPTS: usize = 8;
const MAIN_HELPERS: usize = 9;
const MAIN_STORY: usize = 10;

// Helpers page row indices.
const HELP_SKIP_MISSION: usize = 0;
const HELP_ALWAYS_SKIP_CP: usize = 1;
const HELP_ABORT_MISSION: usize = 2;
const HELP_PREP_PLAYER: usize = 3;
const HELP_SHUTDOWN_LOAD: usize = 4;

// Backups page fixed header row indices (individual backups follow from `BACKUP_LIST_OFFSET`).
const BACKUP_RESTORE_LATEST: usize = 0;
const BACKUP_CREATE_NOW: usize = 1;
const BACKUP_TOGGLE_AUTO: usize = 2;
const BACKUP_TOGGLE_REMIND: usize = 3;
const BACKUP_LIST_OFFSET: usize = 4;

// Script detail page row indices.
const SCRIPT_ACT_REPLAY: usize = 0;
const SCRIPT_ACT_STOP: usize = 1;
const SCRIPT_ACT_LOG: usize = 2;

// Story page row indices.
const STORY_REL_CYCLE: usize = 0;
const STORY_CRIM_CYCLE: usize = 1;

#[derive(Clone, Debug)]
struct ActiveReplay {
    label: String,
    backup_id: Option<String>,
    saw_active: bool,
    reminded: bool,
}

struct State {
    always_skip_checkpoint: bool,
    auto_backup: bool,
    restore_reminder: bool,
    skip_cp_task: Option<TaskId>,
    replay_watch_task: Option<TaskId>,
    active_replay: Option<ActiveReplay>,
    launched: Vec<LaunchedScript>,
    bookmarks: Vec<StageBookmark>,
    next_bookmark_id: u32,
    // Cached menu lists for row-index dispatch.
    cached_mission_blips: Vec<ActiveBlip>,
    cached_all_blips: Vec<ActiveBlip>,
    cached_chapters: Vec<&'static str>,
    cached_chapter_items: Vec<ChapterEntry>,
    cached_scripts: Vec<RunningScriptInfo>,
    selected_script: Option<RunningScriptInfo>,
    cached_backups: Vec<BackupManifest>,
    cached_stages: Vec<StageItem>,
}

impl State {
    fn new() -> Self {
        Self {
            always_skip_checkpoint: false,
            auto_backup: true,
            restore_reminder: true,
            skip_cp_task: None,
            replay_watch_task: None,
            active_replay: None,
            launched: Vec::new(),
            bookmarks: Vec::new(),
            next_bookmark_id: 1,
            cached_mission_blips: Vec::new(),
            cached_all_blips: Vec::new(),
            cached_chapters: Vec::new(),
            cached_chapter_items: Vec::new(),
            cached_scripts: Vec::new(),
            selected_script: None,
            cached_backups: Vec::new(),
            cached_stages: Vec::new(),
        }
    }
}

type Shared = Rc<RefCell<State>>;

fn sync_skip_cp_timer(g: &Game<'_>, shared: &Shared) {
    let mut st = shared.borrow_mut();
    if let Some(tid) = st.skip_cp_task.take() {
        g.cancel(tid);
    }
    if st.always_skip_checkpoint {
        let _ = g.set_always_offer_skip_checkpoint(true);
        let st_tick = Rc::clone(shared);
        let tid = g.every(SKIP_CP_INTERVAL_MS, move |g| {
            if !st_tick.borrow().always_skip_checkpoint {
                return Ok(Flow::Stop);
            }
            let _ = g.set_always_offer_skip_checkpoint(true);
            Ok(Flow::Continue)
        });
        st.skip_cp_task = Some(tid);
    } else {
        let _ = g.set_always_offer_skip_checkpoint(false);
    }
}

/// Automatically snapshots the player's current live save slot + checkpoint before launching or
/// replaying a mission when `auto_backup` is enabled, and arms the post-replay restore reminder.
fn prepare_for_replay(g: &Game<'_>, st: &mut State, label: &str) {
    let mut backup_id: Option<String> = None;
    if st.auto_backup {
        match backups::create_live_backup(g, label) {
            Ok(created) => {
                let n = created.manifest.files.len();
                backup_id = Some(created.manifest.id.clone());
                let msg = if n > 0 {
                    format!("Pre-replay save backed up ({n} file(s))")
                } else {
                    String::from("Pre-replay checkpoint snapshot saved")
                };
                let _ = g.notify(&msg);
            }
            Err(e) => {
                viper::log!("mission-selector: pre-replay backup skipped ({})", e.message());
            }
        }
    }
    st.active_replay = Some(ActiveReplay {
        label: label.to_string(),
        backup_id,
        saw_active: false,
        reminded: false,
    });
}

/// Shows a one-shot reminder to restore the pre-replay save after a mission replay ends or aborts.
fn notify_restore_reminder(g: &Game<'_>, st: &mut State, reason: &str) {
    if !st.restore_reminder {
        return;
    }
    let Some(replay) = st.active_replay.as_mut() else {
        return;
    };
    if replay.reminded || replay.backup_id.is_none() {
        return;
    }
    replay.reminded = true;
    let label = replay.label.clone();
    let _ = g.notify(&format!(
        "Replay '{label}' {reason} — open Mission Selector -> Restore Pre-Replay Save to revert your main save."
    ));
}

fn ensure_replay_watcher(g: &Game<'_>, shared: &Shared) {
    if shared.borrow().replay_watch_task.is_some() {
        return;
    }
    let st_watch = Rc::clone(shared);
    let tid = g.every(REPLAY_WATCH_INTERVAL_MS, move |g| {
        let has_replay = st_watch
            .borrow()
            .active_replay
            .as_ref()
            .is_some_and(|r| !r.reminded && r.backup_id.is_some());
        if !has_replay {
            return Ok(Flow::Continue);
        }

        let any_launched_live = st_watch
            .borrow()
            .launched
            .iter()
            .any(|s| natives::is_thread_active(g, s.thread_id));
        let controller_live = g
            .scripts()
            .into_iter()
            .any(|s| s.name_hash() == missions::MOD_CONTROLLER_HASH);
        let active_now = any_launched_live || controller_live;

        let mut st = st_watch.borrow_mut();
        if let Some(replay) = st.active_replay.as_mut() {
            if active_now {
                replay.saw_active = true;
            } else if replay.saw_active {
                notify_restore_reminder(g, &mut st, "finished");
            }
        }
        Ok(Flow::Continue)
    });
    shared.borrow_mut().replay_watch_task = Some(tid);
}

fn restore_specific_backup(g: &Game<'_>, st: &mut State, backup_id: &str) -> String {
    match backups::restore_live_backup(g, backup_id, &mut st.launched) {
        Ok(summary) => {
            st.active_replay = None;
            let msg = if summary.files_restored > 0 {
                format!(
                    "Restored '{}' ({} save file(s))! Reload save in Pause Menu for full story state.",
                    summary.label, summary.files_restored
                )
            } else {
                format!("Restored pre-replay checkpoint '{}'", summary.label)
            };
            let _ = g.notify(&msg);
            msg
        }
        Err(e) => {
            let msg = e.message();
            let _ = g.notify(&msg);
            viper::log!("mission-selector: restore failed: {msg}");
            msg
        }
    }
}

fn restore_latest_backup(g: &Game<'_>, st: &mut State) -> String {
    let list = backups::list_live_backups();
    let Some(latest) = list.first() else {
        let msg = String::from("No pre-replay save backup available yet");
        let _ = g.notify(&msg);
        return msg;
    };
    restore_specific_backup(g, st, &latest.id)
}

struct MissionMenu {
    state: Shared,
}

impl MissionMenu {
    fn build_main(&self, g: &Game<'_>) -> Page {
        let all_blips = blips::scan_active_blips(g);
        let mission_blips: Vec<ActiveBlip> = all_blips
            .iter()
            .filter(|b| b.category == blips::BlipCategory::Mission)
            .cloned()
            .collect();
        let scripts = missions::running_scripts(g);
        let in_mission = scripts.iter().any(|s| s.is_controller);
        let backup_list = backups::list_live_backups();

        let nearest_detail = mission_blips
            .first()
            .map(|b| format!("{:.0} m", b.distance))
            .unwrap_or_else(|| String::from("none"));

        let latest_backup_detail = backup_list
            .first()
            .map(|b| b.summary_detail())
            .unwrap_or_else(|| String::from("none"));

        let launched_live = self
            .state
            .borrow()
            .launched
            .iter()
            .filter(|s| natives::is_thread_active(g, s.thread_id))
            .count();

        let status_tag = if in_mission {
            "In Mission"
        } else if launched_live > 0 {
            "Script Active"
        } else {
            "Free Roam"
        };

        let backup_count = backup_list.len();
        let mut st = self.state.borrow_mut();
        st.cached_mission_blips = mission_blips;
        st.cached_all_blips = all_blips;
        st.cached_scripts = scripts;
        st.cached_backups = backup_list;

        let rows = vec![
            Row::action("Teleport to Nearest Mission Blip")
                .detail(nearest_detail)
                .description("One-click teleport to the closest active mission/objective blip (or waypoint fallback)"),
            Row::submenu(format!("Active Mission Blips ({})", st.cached_mission_blips.len()))
                .description("List all active mission/objective blips sorted by distance and teleport to any"),
            Row::submenu(format!("All Active Map Blips ({})", st.cached_all_blips.len()))
                .description("Browse every live blip on the map (stores, safehouses, objectives, markers)"),
            Row::submenu("Story Chapters & Mission Hubs")
                .description("Browse GTA VI regions/chapters (auto-backs up your save before launching)"),
            Row::submenu("Checkpoints & Mid-Mission Stage Jump")
                .detail(status_tag)
                .description("Verified-safe checkpoint advance, mission stage restart, objective warps, and stage bookmarks"),
            Row::action("Restore Pre-Replay Save")
                .detail(latest_backup_detail)
                .description("CRC-verifies and atomically restores your latest pre-replay save backup + player checkpoint"),
            Row::submenu(format!("Save Backups & Restore ({backup_count}/{MAX_BACKUPS})"))
                .description("Manage automatic pre-replay save backups under mods/mission-selector/backups/"),
            Row::action("Launch Script by Name / Hash...")
                .description("Auto-backs up save, verifies with DOES_SCRIPT_WITH_NAME_HASH_EXIST, and starts script"),
            Row::submenu(format!("Running Scripts & Replay ({})", st.cached_scripts.len()))
                .description("Inspect live script threads, replay/relaunch safely with auto-backup, or stop a thread"),
            Row::submenu("Active Mission Helpers")
                .detail(status_tag)
                .description("Skip/pass active mission, always offer Skip Checkpoint (X), abort/reset mission state"),
            Row::submenu("Story State (Relationship & Profile)")
                .description("Adjust Jason & Lucia's Relationship Level and Criminal Profile tier"),
        ];

        Page::new(PAGE_MAIN, format!("Mission Selector [{status_tag}]"), rows)
    }

    fn build_blip_list(&self, g: &Game<'_>, only_mission: bool) -> Page {
        let all = blips::scan_active_blips(g);
        let list: Vec<ActiveBlip> = if only_mission {
            all.into_iter()
                .filter(|b| b.category == blips::BlipCategory::Mission)
                .collect()
        } else {
            all
        };

        let rows: Vec<Row> = if list.is_empty() {
            vec![Row::action("No active blips found")
                .description("Open the map or start a mission, then reopen this page")]
        } else {
            list.iter()
                .map(|b| {
                    let tag = if b.entity_attached { "entity" } else { "point" };
                    Row::action(b.label.clone())
                        .detail(format!("{:.0} m", b.distance))
                        .description(format!(
                            "Teleport ({tag}) @ {:.0}, {:.0}, {:.0} [id {} | {:#010x}]",
                            b.position.x, b.position.y, b.position.z, b.id, b.type_hash
                        ))
                })
                .collect()
        };

        let mut st = self.state.borrow_mut();
        if only_mission {
            st.cached_mission_blips = list;
            Page::new(
                PAGE_MISSION_BLIPS,
                format!("Active Mission Blips ({})", st.cached_mission_blips.len()),
                rows,
            )
        } else {
            st.cached_all_blips = list;
            Page::new(
                PAGE_ALL_BLIPS,
                format!("All Map Blips ({})", st.cached_all_blips.len()),
                rows,
            )
        }
    }

    fn build_chapters(&self) -> Page {
        let mut chapters: Vec<&'static str> = Vec::new();
        for entry in STORY_CHAPTERS {
            if !chapters.contains(&entry.chapter) {
                chapters.push(entry.chapter);
            }
        }
        let rows: Vec<Row> = chapters
            .iter()
            .map(|&ch| {
                let count = STORY_CHAPTERS.iter().filter(|e| e.chapter == ch).count();
                Row::submenu(format!("{ch} ({count})"))
                    .description("Browse story hubs and mission launch points in this region")
            })
            .collect();

        self.state.borrow_mut().cached_chapters = chapters;
        Page::new(PAGE_CHAPTERS, "Story Chapters & Regions", rows)
    }

    fn build_chapter_items(&self, g: &Game<'_>, chapter: &'static str) -> Page {
        let here = g.player().and_then(|p| p.position()).ok();
        let items: Vec<ChapterEntry> = STORY_CHAPTERS
            .iter()
            .copied()
            .filter(|e| e.chapter == chapter)
            .collect();

        let rows: Vec<Row> = items
            .iter()
            .map(|e| {
                let dist = here
                    .map(|h| format!("{:.0} m", h.distance(e.position)))
                    .unwrap_or_default();
                Row::action(e.title)
                    .detail(dist)
                    .description(e.subtitle)
            })
            .collect();

        self.state.borrow_mut().cached_chapter_items = items;
        Page::new(PAGE_CHAPTER_ITEMS, chapter, rows)
    }

    fn build_stages(&self, g: &Game<'_>) -> Page {
        let snap = {
            let st = self.state.borrow();
            stages::snapshot_live_stages(g, &st.launched, &st.bookmarks)
        };
        let items = stages::build_stage_items(&snap);
        let rows: Vec<Row> = items
            .iter()
            .map(|item| {
                Row::action(item.title.clone())
                    .detail(item.detail.clone())
                    .description(item.description.clone())
            })
            .collect();
        self.state.borrow_mut().cached_stages = items;
        let tag = if snap.controller.is_some() {
            "In Mission"
        } else {
            "Free Roam"
        };
        Page::new(PAGE_STAGES, format!("Checkpoints & Stage Jump [{tag}]"), rows)
    }

    fn build_backups(&self) -> Page {
        let list = backups::list_live_backups();
        let (auto_backup, restore_reminder) = {
            let st = self.state.borrow();
            (st.auto_backup, st.restore_reminder)
        };

        let latest_detail = list
            .first()
            .map(|b| b.summary_detail())
            .unwrap_or_else(|| String::from("none"));

        let mut rows = vec![
            Row::action("Restore Pre-Replay Save (Latest)")
                .detail(latest_detail)
                .description("CRC-verifies and atomically restores the newest pre-replay save backup + checkpoint"),
            Row::action("Create Manual Save Backup Now")
                .detail(format!("{}/{MAX_BACKUPS}", list.len()))
                .description("Snapshots live GTA VI save slots + player position into mods/mission-selector/backups/"),
            Row::toggle("Auto-Backup Before Replay", auto_backup)
                .description("Automatically backs up your live save before launching or replaying any mission"),
            Row::toggle("Post-Replay Restore Reminder", restore_reminder)
                .description("Shows a one-shot reminder to restore your save when a replay finishes or aborts"),
        ];

        for b in &list {
            let kb = (b.total_bytes() + 1023) / 1024;
            rows.push(
                Row::action(format!("Restore: {}", b.label))
                    .detail(b.summary_detail())
                    .description(format!(
                        "Backup {} ({} file(s), {kb} KiB) — select to verify CRC32 and restore atomically",
                        b.id,
                        b.files.len()
                    )),
            );
        }

        let count = list.len();
        self.state.borrow_mut().cached_backups = list;
        Page::new(
            PAGE_BACKUPS,
            format!("Save Backups & Restore ({count}/{MAX_BACKUPS})"),
            rows,
        )
    }

    fn build_scripts(&self, g: &Game<'_>) -> Page {
        let list = missions::running_scripts(g);
        let rows: Vec<Row> = if list.is_empty() {
            vec![Row::action("No running scripts reported")]
        } else {
            list.iter()
                .map(|s| {
                    let label = if s.is_controller {
                        format!("Mission Controller ({:#010x})", s.name_hash)
                    } else {
                        format!("Script {:#010x}", s.name_hash)
                    };
                    Row::submenu(label)
                        .detail(format!("tid {}", s.thread_id))
                        .description(format!(
                            "Statics: {} bytes — select to Replay/Relaunch or Stop",
                            s.statics_len
                        ))
                })
                .collect()
        };

        self.state.borrow_mut().cached_scripts = list;
        Page::new(
            PAGE_SCRIPTS,
            format!("Running Scripts ({})", self.state.borrow().cached_scripts.len()),
            rows,
        )
    }

    fn build_script_detail(&self, s: RunningScriptInfo) -> Page {
        self.state.borrow_mut().selected_script = Some(s.clone());
        let rows = vec![
            Row::action("Replay / Relaunch Script")
                .description("Auto-backs up your save, terminates this thread, and starts a fresh instance"),
            Row::action("Request Exit / Terminate Thread")
                .description("Calls _REQUEST_THREAD_EXIT and TERMINATE_THREAD on this script"),
            Row::action("Log Script Details to viper.log")
                .description("Writes thread ID, name hash, and statics size to viper.log"),
        ];
        Page::new(
            PAGE_SCRIPT_DETAIL,
            format!("Script {:#010x} (tid {})", s.name_hash, s.thread_id),
            rows,
        )
    }

    fn build_helpers(&self, g: &Game<'_>) -> Page {
        let always_skip = self.state.borrow().always_skip_checkpoint;
        let launched_live = self
            .state
            .borrow()
            .launched
            .iter()
            .filter(|s| natives::is_thread_active(g, s.thread_id))
            .count();

        let rows = vec![
            Row::action("Skip / Pass Active Story Mission")
                .description("Triggers the game's own mission-pass & cleanup routine (Game::skip_mission)"),
            Row::toggle("Always Offer Skip Checkpoint (X)", always_skip)
                .description("Patches mission fail screens so Skip Checkpoint is always available"),
            Row::action("Abort / Reset Mission State")
                .detail(format!("{launched_live} mod thread(s)"))
                .description("Stops mod-launched scripts, clears mission flag & cached objective, closes loading screen"),
            Row::action("Prep Player (Heal + Clear Wanted)")
                .description("Restores full health and clears wanted level before starting a mission"),
            Row::action("Shutdown Stuck Loading Screen")
                .description("Calls SCRIPT::SHUTDOWN_LOADING_SCREEN() if a transition hangs"),
        ];

        Page::new(PAGE_HELPERS, "Active Mission Helpers", rows)
    }

    fn build_story(&self, g: &Game<'_>) -> Page {
        let rel = g
            .relationship_level()
            .map(|r| r.label().to_string())
            .unwrap_or_else(|_| String::from("Unavailable"));
        let crim = g
            .criminal_status()
            .map(|c| c.label().to_string())
            .unwrap_or_else(|_| String::from("Unavailable"));

        let rows = vec![
            Row::action("Cycle Relationship Level")
                .detail(rel)
                .description("Cycles Jason & Lucia's story relationship tier (1/4 to 4/4)"),
            Row::action("Cycle Criminal Profile")
                .detail(crim)
                .description("Cycles protagonist Criminal Profile / temperament tier (1/4 to 4/4)"),
        ];

        Page::new(PAGE_STORY, "Story State", rows)
    }
}

impl MenuHandler for MissionMenu {
    fn open(&mut self, g: &Game<'_>) -> Result<Page> {
        Ok(self.build_main(g))
    }

    fn event(&mut self, g: &Game<'_>, menu: &mut Menu, event: Event) -> Result<()> {
        match event {
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_TP_NEAREST,
            } => {
                let _ = blips::teleport_nearest_mission_blip(g);
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_MISSION_BLIPS,
            } => {
                menu.push(self.build_blip_list(g, true));
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_ALL_BLIPS,
            } => {
                menu.push(self.build_blip_list(g, false));
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_CHAPTERS,
            } => {
                menu.push(self.build_chapters());
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_STAGES,
            } => {
                menu.push(self.build_stages(g));
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_RESTORE_LATEST,
            } => {
                let mut st = self.state.borrow_mut();
                let _ = restore_latest_backup(g, &mut st);
                drop(st);
                let refreshed = self.build_main(g);
                if let Some(p) = menu.page_mut() {
                    p.set_rows(refreshed.rows);
                }
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_BACKUPS,
            } => {
                menu.push(self.build_backups());
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_LAUNCH_SCRIPT,
            } => {
                menu.close();
                let st_cb = Rc::clone(&self.state);
                let _ = g.ask_text("Script name or 0xHash", "", move |g, answer| {
                    let Some(raw) = answer.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                        return Ok(());
                    };
                    let Some((label, hash)) = missions::parse_script_hash(raw) else {
                        let _ = g.notify("Invalid script name or hex hash");
                        return Ok(());
                    };
                    let mut st = st_cb.borrow_mut();
                    prepare_for_replay(g, &mut st, &label);
                    match missions::launch_script_by_hash(g, &label, hash, &mut st.launched) {
                        Ok(tid) => {
                            let _ = g.notify(&format!("Started '{label}' ({hash:#010x}) tid {tid}"));
                        }
                        Err(Error::NotFound) => {
                            let _ = g.notify(&format!("Script '{label}' ({hash:#010x}) not found"));
                        }
                        Err(e) => {
                            let _ = g.notify(&format!("Launch failed: {e}"));
                        }
                    }
                    Ok(())
                });
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_SCRIPTS,
            } => {
                menu.push(self.build_scripts(g));
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_HELPERS,
            } => {
                menu.push(self.build_helpers(g));
            }
            Event::Selected {
                page: PAGE_MAIN,
                row: MAIN_STORY,
            } => {
                menu.push(self.build_story(g));
            }

            // Blip teleport (mission blips or all blips).
            Event::Selected {
                page: PAGE_MISSION_BLIPS,
                row,
            } => {
                let target = self.state.borrow().cached_mission_blips.get(row).cloned();
                if let Some(b) = target {
                    if let Ok(dest) = blips::teleport_safely(g, b.position) {
                        let _ = g.set_waypoint(b.position);
                        let _ = g.notify(&format!(
                            "Teleported to {} @ {:.0}, {:.0}, {:.0}",
                            b.label, dest.x, dest.y, dest.z
                        ));
                    }
                }
            }
            Event::Selected {
                page: PAGE_ALL_BLIPS,
                row,
            } => {
                let target = self.state.borrow().cached_all_blips.get(row).cloned();
                if let Some(b) = target {
                    if let Ok(dest) = blips::teleport_safely(g, b.position) {
                        let _ = g.set_waypoint(b.position);
                        let _ = g.notify(&format!(
                            "Teleported to {} @ {:.0}, {:.0}, {:.0}",
                            b.label, dest.x, dest.y, dest.z
                        ));
                    }
                }
            }

            // Story chapters navigation (auto-backs up before launching/warping).
            Event::Selected {
                page: PAGE_CHAPTERS,
                row,
            } => {
                let ch = self.state.borrow().cached_chapters.get(row).copied();
                if let Some(chapter) = ch {
                    menu.push(self.build_chapter_items(g, chapter));
                }
            }
            Event::Selected {
                page: PAGE_CHAPTER_ITEMS,
                row,
            } => {
                let item = self.state.borrow().cached_chapter_items.get(row).copied();
                if let Some(entry) = item {
                    let mut st = self.state.borrow_mut();
                    prepare_for_replay(g, &mut st, entry.title);
                    let _ = missions::launch_chapter(g, &entry, &mut st.launched);
                }
            }

            // Checkpoints & Mid-Mission Stage Jump actions.
            Event::Selected {
                page: PAGE_STAGES,
                row,
            } => {
                let action = self
                    .state
                    .borrow()
                    .cached_stages
                    .get(row)
                    .map(|i| i.action.clone());
                if let Some(act) = action {
                    match act {
                        StageAction::InfoOnly => {
                            let _ = g.notify("No active story mission controller (Free Roam)");
                        }
                        StageAction::EnableSkipCheckpoint => {
                            self.state.borrow_mut().always_skip_checkpoint = true;
                            let _ = g.store().set(STORE_ALWAYS_SKIP_CP, true);
                            sync_skip_cp_timer(g, &self.state);
                            let _ = g.notify(
                                "Skip Checkpoint (X) armed — fail/retry to jump cleanly to the next checkpoint",
                            );
                        }
                        StageAction::PassCurrentMission => match g.skip_mission() {
                            Ok(true) => {
                                let _ = g.notify("Skipping / passing active story mission...");
                                let mut st = self.state.borrow_mut();
                                notify_restore_reminder(g, &mut st, "completed");
                            }
                            Ok(false) => {
                                let _ = g.notify("No active story mission controller loaded");
                            }
                            Err(e) => {
                                let _ = g.notify(&format!("Skip mission failed: {e}"));
                            }
                        },
                        StageAction::RestartActiveMission {
                            thread_id,
                            name_hash,
                        } => {
                            let mut st = self.state.borrow_mut();
                            let label = format!("restart_{name_hash:#010x}");
                            prepare_for_replay(g, &mut st, &label);
                            match missions::replay_script_thread(
                                g,
                                thread_id,
                                name_hash,
                                &mut st.launched,
                            ) {
                                Ok(new_tid) => {
                                    let _ = g.notify(&format!(
                                        "Restarted mission {name_hash:#010x} -> tid {new_tid}"
                                    ));
                                }
                                Err(e) => {
                                    let _ = g.notify(&format!("Restart failed: {e}"));
                                }
                            }
                        }
                        StageAction::JumpToObjective { label, position } => {
                            if let Ok(dest) = blips::teleport_safely(g, position) {
                                let _ = g.set_waypoint(position);
                                let _ = g.notify(&format!(
                                    "Jumped to stage '{label}' @ {:.0}, {:.0}, {:.0}",
                                    dest.x, dest.y, dest.z
                                ));
                            }
                        }
                        StageAction::CaptureBookmark => {
                            if let Ok(pos) = g.player().and_then(|p| p.position()) {
                                let active_hash = g
                                    .scripts()
                                    .into_iter()
                                    .find(|s| s.name_hash() == missions::MOD_CONTROLLER_HASH)
                                    .map(|s| s.name_hash());
                                let bm = {
                                    let mut st = self.state.borrow_mut();
                                    let mut next = st.next_bookmark_id;
                                    let b = stages::record_bookmark(
                                        &mut st.bookmarks,
                                        &mut next,
                                        pos,
                                        active_hash,
                                        None,
                                    );
                                    st.next_bookmark_id = next;
                                    b
                                };
                                let _ = g.notify(&format!("Saved {}", bm.label));
                                let refreshed = self.build_stages(g);
                                if let Some(p) = menu.page_mut() {
                                    p.set_rows(refreshed.rows);
                                }
                            }
                        }
                        StageAction::JumpToBookmark {
                            label, position, ..
                        } => {
                            if let Ok(dest) = blips::teleport_safely(g, position) {
                                let _ = g.notify(&format!(
                                    "Jumped to {label} @ {:.0}, {:.0}, {:.0}",
                                    dest.x, dest.y, dest.z
                                ));
                            }
                        }
                    }
                }
            }

            // Save Backups & Restore submenu.
            Event::Selected {
                page: PAGE_BACKUPS,
                row,
            } => match row {
                BACKUP_RESTORE_LATEST => {
                    let mut st = self.state.borrow_mut();
                    let _ = restore_latest_backup(g, &mut st);
                    drop(st);
                    let refreshed = self.build_backups();
                    if let Some(p) = menu.page_mut() {
                        p.set_rows(refreshed.rows);
                    }
                }
                BACKUP_CREATE_NOW => {
                    match backups::create_live_backup(g, "Manual Backup") {
                        Ok(created) => {
                            let n = created.manifest.files.len();
                            let _ = g.notify(&format!(
                                "Saved backup '{}' ({n} file(s))",
                                created.manifest.id
                            ));
                        }
                        Err(e) => {
                            let _ = g.notify(&e.message());
                        }
                    }
                    let refreshed = self.build_backups();
                    if let Some(p) = menu.page_mut() {
                        p.set_rows(refreshed.rows);
                    }
                }
                r if r >= BACKUP_LIST_OFFSET => {
                    let idx = r - BACKUP_LIST_OFFSET;
                    let chosen = self
                        .state
                        .borrow()
                        .cached_backups
                        .get(idx)
                        .map(|b| b.id.clone());
                    if let Some(id) = chosen {
                        let mut st = self.state.borrow_mut();
                        let _ = restore_specific_backup(g, &mut st, &id);
                        drop(st);
                        let refreshed = self.build_backups();
                        if let Some(p) = menu.page_mut() {
                            p.set_rows(refreshed.rows);
                        }
                    }
                }
                _ => {}
            },
            Event::Toggled {
                page: PAGE_BACKUPS,
                row: BACKUP_TOGGLE_AUTO,
                on,
            } => {
                self.state.borrow_mut().auto_backup = on;
                let _ = g.store().set(STORE_AUTO_BACKUP, on);
                let _ = g.notify(if on {
                    "Auto-Backup Before Replay: ON"
                } else {
                    "Auto-Backup Before Replay: OFF"
                });
            }
            Event::Toggled {
                page: PAGE_BACKUPS,
                row: BACKUP_TOGGLE_REMIND,
                on,
            } => {
                self.state.borrow_mut().restore_reminder = on;
                let _ = g.store().set(STORE_RESTORE_REMINDER, on);
                let _ = g.notify(if on {
                    "Post-Replay Restore Reminder: ON"
                } else {
                    "Post-Replay Restore Reminder: OFF"
                });
            }

            // Running scripts & detail actions (auto-backs up before replaying).
            Event::Selected {
                page: PAGE_SCRIPTS,
                row,
            } => {
                let item = self.state.borrow().cached_scripts.get(row).cloned();
                if let Some(s) = item {
                    menu.push(self.build_script_detail(s));
                }
            }
            Event::Selected {
                page: PAGE_SCRIPT_DETAIL,
                row,
            } => {
                let sel = self.state.borrow().selected_script.clone();
                if let Some(s) = sel {
                    match row {
                        SCRIPT_ACT_REPLAY => {
                            let mut st = self.state.borrow_mut();
                            let label = format!("script_{:#010x}", s.name_hash);
                            prepare_for_replay(g, &mut st, &label);
                            match missions::replay_script_thread(
                                g,
                                s.thread_id,
                                s.name_hash,
                                &mut st.launched,
                            ) {
                                Ok(new_tid) => {
                                    let _ = g.notify(&format!(
                                        "Replayed {:#010x} -> tid {new_tid}",
                                        s.name_hash
                                    ));
                                }
                                Err(e) => {
                                    let _ = g.notify(&format!("Replay failed: {e}"));
                                }
                            }
                        }
                        SCRIPT_ACT_STOP => {
                            let ok = missions::stop_script_thread(g, s.thread_id);
                            let _ = g.notify(if ok {
                                "Requested script thread termination"
                            } else {
                                "Failed to stop thread"
                            });
                        }
                        SCRIPT_ACT_LOG => {
                            viper::log!(
                                "mission-selector: script tid={} hash={:#010x} statics={} bytes controller={}",
                                s.thread_id,
                                s.name_hash,
                                s.statics_len,
                                s.is_controller
                            );
                            let _ = g.notify("Logged script details to viper.log");
                        }
                        _ => {}
                    }
                }
            }

            // Active mission helpers.
            Event::Selected {
                page: PAGE_HELPERS,
                row: HELP_SKIP_MISSION,
            } => match g.skip_mission() {
                Ok(true) => {
                    let _ = g.notify("Skipping / passing active story mission...");
                    let mut st = self.state.borrow_mut();
                    notify_restore_reminder(g, &mut st, "completed");
                }
                Ok(false) => {
                    let _ = g.notify("No active story mission controller loaded");
                }
                Err(e) => {
                    let _ = g.notify(&format!("Skip mission failed: {e}"));
                }
            },
            Event::Toggled {
                page: PAGE_HELPERS,
                row: HELP_ALWAYS_SKIP_CP,
                on,
            } => {
                self.state.borrow_mut().always_skip_checkpoint = on;
                let _ = g.store().set(STORE_ALWAYS_SKIP_CP, on);
                sync_skip_cp_timer(g, &self.state);
                let _ = g.notify(if on {
                    "Always Offer Skip Checkpoint (X): ON"
                } else {
                    "Always Offer Skip Checkpoint (X): OFF"
                });
            }
            Event::Selected {
                page: PAGE_HELPERS,
                row: HELP_ABORT_MISSION,
            } => {
                let mut st = self.state.borrow_mut();
                let _ = missions::abort_or_reset_mission(g, &mut st.launched);
                notify_restore_reminder(g, &mut st, "aborted");
            }
            Event::Selected {
                page: PAGE_HELPERS,
                row: HELP_PREP_PLAYER,
            } => {
                if let Ok(me) = g.player() {
                    let _ = me.heal();
                    let _ = me.clear_wanted_level();
                    let _ = g.notify("Player healed & wanted level cleared");
                }
            }
            Event::Selected {
                page: PAGE_HELPERS,
                row: HELP_SHUTDOWN_LOAD,
            } => {
                natives::shutdown_loading_screen(g);
                let _ = g.notify("Dismissed loading screen");
            }

            // Story state controls.
            Event::Selected {
                page: PAGE_STORY,
                row: STORY_REL_CYCLE,
            } => {
                let next = match g.relationship_level() {
                    Ok(cur) => {
                        let lvl = (cur.level() % 4) + 1;
                        RelationshipLevel::from_level(lvl).unwrap_or(RelationshipLevel::HotTogether)
                    }
                    Err(_) => RelationshipLevel::HotTogether,
                };
                match g.set_relationship_level(next) {
                    Ok(()) => {
                        let _ = g.notify(&format!("Relationship: {}", next.label()));
                    }
                    Err(e) => {
                        let _ = g.notify(&format!("Relationship change refused: {e}"));
                    }
                }
                let refreshed = self.build_story(g);
                if let Some(p) = menu.page_mut() {
                    p.set_rows(refreshed.rows);
                }
            }
            Event::Selected {
                page: PAGE_STORY,
                row: STORY_CRIM_CYCLE,
            } => {
                let next = match g.criminal_status() {
                    Ok(cur) => {
                        let lvl = (cur.level() % 4) + 1;
                        CriminalStatus::from_level(lvl).unwrap_or(CriminalStatus::Professional)
                    }
                    Err(_) => CriminalStatus::Professional,
                };
                match g.set_criminal_status(next) {
                    Ok(()) => {
                        let _ = g.notify(&format!("Criminal Profile: {}", next.label()));
                    }
                    Err(e) => {
                        let _ = g.notify(&format!("Criminal Profile change failed: {e}"));
                    }
                }
                let refreshed = self.build_story(g);
                if let Some(p) = menu.page_mut() {
                    p.set_rows(refreshed.rows);
                }
            }

            _ => {}
        }
        Ok(())
    }
}

fn register(m: &mut Mod) {
    m.author("VIper").description(
        "Mission Selector: automatic pre-replay save backups & restore, mid-mission checkpoint/stage jumps, mission blip teleport, story chapters/scripts, and skip/abort helpers.",
    );

    let state: Shared = Rc::new(RefCell::new(State::new()));

    // Restore persistent toggles on start & arm post-replay reminder watcher.
    let s_start = Rc::clone(&state);
    m.on_start(move |g| {
        let on = g.store().get_bool(STORE_ALWAYS_SKIP_CP).unwrap_or(false);
        let auto_backup = g.store().get_bool(STORE_AUTO_BACKUP).unwrap_or(true);
        let restore_reminder = g.store().get_bool(STORE_RESTORE_REMINDER).unwrap_or(true);
        {
            let mut st = s_start.borrow_mut();
            st.always_skip_checkpoint = on;
            st.auto_backup = auto_backup;
            st.restore_reminder = restore_reminder;
        }
        if on {
            sync_skip_cp_timer(g, &s_start);
        }
        ensure_replay_watcher(g, &s_start);
        let existing = backups::list_live_backups().len();
        viper::log!(
            "mission-selector v{} ready (menu: F10, auto_backup={auto_backup}, restore_reminder={restore_reminder}, backups={existing}/{MAX_BACKUPS}, always_skip_checkpoint={on})",
            env!("CARGO_PKG_VERSION")
        );
        Ok(())
    });

    // Clean up timers & script patch on hot-reload unload.
    let s_unload = Rc::clone(&state);
    m.on_unload(move |g| {
        let mut st = s_unload.borrow_mut();
        if let Some(tid) = st.skip_cp_task.take() {
            g.cancel(tid);
        }
        if let Some(tid) = st.replay_watch_task.take() {
            g.cancel(tid);
        }
        if st.always_skip_checkpoint {
            let _ = g.set_always_offer_skip_checkpoint(false);
        }
        Ok(())
    });

    // Rebindable in-game menu (default F10).
    let s_menu = Rc::clone(&state);
    m.menu(Key::F10, MissionMenu { state: s_menu });

    // Optional unbound actions (players can bind in VIper's Key Bindings tab).
    m.action("tp_nearest_mission", Key::None, |g| {
        let _ = blips::teleport_nearest_mission_blip(g)?;
        Ok(())
    });
    m.action("skip_active_mission", Key::None, |g| {
        let skipped = g.skip_mission()?;
        let _ = g.notify(if skipped {
            "Skipping / passing active story mission..."
        } else {
            "No active story mission to skip"
        });
        Ok(())
    });
    let s_abort = Rc::clone(&state);
    m.action("abort_active_mission", Key::None, move |g| {
        let mut st = s_abort.borrow_mut();
        let _ = missions::abort_or_reset_mission(g, &mut st.launched);
        notify_restore_reminder(g, &mut st, "aborted");
        Ok(())
    });
    let s_restore = Rc::clone(&state);
    m.action("restore_pre_replay_save", Key::None, move |g| {
        let mut st = s_restore.borrow_mut();
        let _ = restore_latest_backup(g, &mut st);
        Ok(())
    });

    // Console commands (usable with the VIper console mod).
    m.command(
        "mission_tp",
        "Teleport to the nearest active mission blip",
        |g, _| {
            let msg = blips::teleport_nearest_mission_blip(g)?;
            Ok(Args::new().with(msg))
        },
    );
    m.command(
        "mission_blips",
        "List active mission blips on the map",
        |g, _| {
            let list = blips::active_mission_blips(g);
            if list.is_empty() {
                return Ok(Args::new().with("no active mission blips"));
            }
            let summary: Vec<String> = list
                .iter()
                .take(8)
                .map(|b| format!("{} ({:.0}m)", b.label, b.distance))
                .collect();
            Ok(Args::new().with(summary.join(", ")))
        },
    );
    m.command("mission_skip", "Skip/pass active story mission", |g, _| {
        let ok = g.skip_mission()?;
        Ok(Args::new().with(if ok {
            "skipping active mission"
        } else {
            "no active mission controller"
        }))
    });
    let s_cmd_abort = Rc::clone(&state);
    m.command(
        "mission_abort",
        "Abort/reset active mission state & mod-launched scripts",
        move |g, _| {
            let mut st = s_cmd_abort.borrow_mut();
            let msg = missions::abort_or_reset_mission(g, &mut st.launched);
            notify_restore_reminder(g, &mut st, "aborted");
            Ok(Args::new().with(msg))
        },
    );
    let s_cmd_start = Rc::clone(&state);
    m.command(
        "mission_start",
        "<name_or_0xhash>: start a mission/story script by name or hash",
        move |g, a| {
            let raw = a
                .get(0)
                .map(|v| v.to_string())
                .ok_or(Error::InvalidArgument("mission_start <name_or_0xhash>"))?;
            let (label, hash) = missions::parse_script_hash(&raw)
                .ok_or(Error::InvalidArgument("invalid script name or hex hash"))?;
            let mut st = s_cmd_start.borrow_mut();
            prepare_for_replay(g, &mut st, &label);
            let tid = missions::launch_script_by_hash(g, &label, hash, &mut st.launched)?;
            Ok(Args::new().with(format!("started {label} ({hash:#010x}) tid {tid}")))
        },
    );
    m.command(
        "mission_backup",
        "Create a pre-replay save backup in mods/mission-selector/backups/",
        |g, a| {
            let label = a
                .get(0)
                .map(|v| v.to_string())
                .unwrap_or_else(|| String::from("Manual Backup"));
            match backups::create_live_backup(g, &label) {
                Ok(c) => Ok(Args::new().with(format!(
                    "backed up '{}' ({} file(s), {} bytes)",
                    c.manifest.id,
                    c.manifest.files.len(),
                    c.manifest.total_bytes()
                ))),
                Err(e) => Ok(Args::new().with(e.message())),
            }
        },
    );
    let s_cmd_restore = Rc::clone(&state);
    m.command(
        "mission_restore",
        "Verify and atomically restore the latest pre-replay save backup",
        move |g, _| {
            let mut st = s_cmd_restore.borrow_mut();
            let msg = restore_latest_backup(g, &mut st);
            Ok(Args::new().with(msg))
        },
    );
}
