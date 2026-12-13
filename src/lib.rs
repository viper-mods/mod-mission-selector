//! Mission Selector (`mission-selector`):
//!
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

mod blips;
mod missions;
mod natives;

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

use blips::ActiveBlip;
use missions::{ChapterEntry, LaunchedScript, RunningScriptInfo, STORY_CHAPTERS};

#[cfg(not(test))]
viper::register!(register);

const STORE_ALWAYS_SKIP_CP: &str = "mission_selector.always_skip_checkpoint";
const SKIP_CP_INTERVAL_MS: u64 = 3_000;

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

// Main page row indices.
const MAIN_TP_NEAREST: usize = 0;
const MAIN_MISSION_BLIPS: usize = 1;
const MAIN_ALL_BLIPS: usize = 2;
const MAIN_CHAPTERS: usize = 3;
const MAIN_LAUNCH_SCRIPT: usize = 4;
const MAIN_SCRIPTS: usize = 5;
const MAIN_HELPERS: usize = 6;
const MAIN_STORY: usize = 7;

// Helpers page row indices.
const HELP_SKIP_MISSION: usize = 0;
const HELP_ALWAYS_SKIP_CP: usize = 1;
const HELP_ABORT_MISSION: usize = 2;
const HELP_PREP_PLAYER: usize = 3;
const HELP_SHUTDOWN_LOAD: usize = 4;

// Script detail page row indices.
const SCRIPT_ACT_REPLAY: usize = 0;
const SCRIPT_ACT_STOP: usize = 1;
const SCRIPT_ACT_LOG: usize = 2;

// Story page row indices.
const STORY_REL_CYCLE: usize = 0;
const STORY_CRIM_CYCLE: usize = 1;

struct State {
    always_skip_checkpoint: bool,
    skip_cp_task: Option<TaskId>,
    launched: Vec<LaunchedScript>,
    // Cached menu lists for row-index dispatch.
    cached_mission_blips: Vec<ActiveBlip>,
    cached_all_blips: Vec<ActiveBlip>,
    cached_chapters: Vec<&'static str>,
    cached_chapter_items: Vec<ChapterEntry>,
    cached_scripts: Vec<RunningScriptInfo>,
    selected_script: Option<RunningScriptInfo>,
}

impl State {
    fn new() -> Self {
        Self {
            always_skip_checkpoint: false,
            skip_cp_task: None,
            launched: Vec::new(),
            cached_mission_blips: Vec::new(),
            cached_all_blips: Vec::new(),
            cached_chapters: Vec::new(),
            cached_chapter_items: Vec::new(),
            cached_scripts: Vec::new(),
            selected_script: None,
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

        let nearest_detail = mission_blips
            .first()
            .map(|b| format!("{:.0} m", b.distance))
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

        let mut st = self.state.borrow_mut();
        st.cached_mission_blips = mission_blips;
        st.cached_all_blips = all_blips;
        st.cached_scripts = scripts;

        let rows = vec![
            Row::action("Teleport to Nearest Mission Blip")
                .detail(nearest_detail)
                .description("One-click teleport to the closest active mission/objective blip (or waypoint fallback)"),
            Row::submenu(format!("Active Mission Blips ({})", st.cached_mission_blips.len()))
                .description("List all active mission/objective blips sorted by distance and teleport to any"),
            Row::submenu(format!("All Active Map Blips ({})", st.cached_all_blips.len()))
                .description("Browse every live blip on the map (stores, safehouses, objectives, markers)"),
            Row::submenu("Story Chapters & Mission Hubs")
                .description("Browse GTA VI regions/chapters to warp to mission hubs and launch chapter scripts"),
            Row::action("Launch Script by Name / Hash...")
                .description("Verify with DOES_SCRIPT_WITH_NAME_HASH_EXIST and start via START_NEW_SCRIPT_WITH_NAME_HASH"),
            Row::submenu(format!("Running Scripts & Replay ({})", st.cached_scripts.len()))
                .description("Inspect live script threads, replay/relaunch a script, or stop a thread"),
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
                .description("Terminates this thread and starts a fresh instance via START_NEW_SCRIPT_WITH_NAME_HASH"),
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

            // Story chapters navigation.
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
                    let _ = missions::launch_chapter(g, &entry, &mut st.launched);
                }
            }

            // Running scripts & detail actions.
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
        "Mission Selector: teleport to nearest active mission blip, browse story chapters/scripts, and skip/abort active missions.",
    );

    let state: Shared = Rc::new(RefCell::new(State::new()));

    // Restore persistent toggle on start.
    let s_start = Rc::clone(&state);
    m.on_start(move |g| {
        let on = g.store().get_bool(STORE_ALWAYS_SKIP_CP).unwrap_or(false);
        s_start.borrow_mut().always_skip_checkpoint = on;
        if on {
            sync_skip_cp_timer(g, &s_start);
        }
        viper::log!(
            "mission-selector v{} ready (menu: F10, always_skip_checkpoint={on})",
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
            let tid = missions::launch_script_by_hash(g, &label, hash, &mut st.launched)?;
            Ok(Args::new().with(format!("started {label} ({hash:#010x}) tid {tid}")))
        },
    );
}
