//! Automatic pre-replay save backup, rotation, integrity verification, and atomic restore.
//!
//! Backups are stored under `<game_root>/mods/mission-selector/backups/backup_<epoch>_<tag>/`:
//! - `files/f<N>.bin`: exact copies of each discovered live GTA VI save file (written atomically).
//! - `manifest.toml`: written **last** via atomic replace so any interrupted backup without a
//!   manifest is ignored. Stores original paths, byte sizes, IEEE CRC32 checksums, and a
//!   lightweight pre-replay player/story snapshot.
//!
//! Supports both GTA VI save layouts across all runtimes:
//! - Versioned runtime containers (`<title>/saves/<user>/<scid>/<slot>/v<N>/` with `manifest`,
//!   `0`, `1`), picking the newest complete `v<N>` per slot.
//! - Offline XGameSave containers (`<saves>/<user>/<slot>/` with `Save%20Game%20Data`,
//!   `Save%20Game%20Header`, and optional `.display`).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use viper::{Game, Vec3};
#[cfg(not(test))]
use viper::{CriminalStatus, RelationshipLevel};
#[cfg(not(test))]
use viper_rt::sys::{self, WidePath};

#[cfg(not(test))]
use crate::blips;
use crate::missions;

/// Maximum number of completed backups retained under `mods/mission-selector/backups/`.
pub const MAX_BACKUPS: usize = 5;

/// Safety cap per individual save file read into memory (8 MiB; story saves are ~300 KiB).
pub const MAX_SAVE_FILE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum manifest size accepted when loading `manifest.toml`.
const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// Prefix for directories managed and rotated by Mission Selector.
const BACKUP_DIR_PREFIX: &str = "backup_";

/// Maximum directory recursion depth when locating save containers.
const MAX_SCAN_DEPTH: usize = 6;

/// Minimal directory entry returned by [`BackupFs::list_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: u64,
}

/// Filesystem abstraction allowing `no_std` Win32 execution in-game and deterministic
/// in-memory testing on the host.
pub trait BackupFs {
    fn is_dir(&self, path: &str) -> bool;
    fn create_dir_all(&mut self, path: &str) -> bool;
    fn list_dir(&self, path: &str) -> Option<Vec<FsEntry>>;
    fn read_file(&self, path: &str, max: usize) -> Option<Vec<u8>>;
    fn write_file_atomic(&mut self, path: &str, data: &[u8]) -> bool;
    fn delete_file(&mut self, path: &str) -> bool;
    fn remove_dir(&mut self, path: &str) -> bool;
}

/// Snapshot of in-world player & story state captured alongside save files so restoring a
/// pre-replay backup also returns the player cleanly to where they started.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerSnapshot {
    pub pos: Vec3,
    pub heading: f32,
    pub health: i32,
    pub relationship_level: Option<u32>,
    pub criminal_status: Option<u32>,
}

/// Metadata for one backed-up save file stored inside `files/f<index>.bin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupFileEntry {
    pub index: usize,
    pub orig_path: String,
    pub size: usize,
    pub crc32: u32,
}

/// Complete manifest committed at `<backup_dir>/manifest.toml`.
#[derive(Clone, Debug, PartialEq)]
pub struct BackupManifest {
    pub id: String,
    pub created_epoch: u64,
    pub label: String,
    pub save_root: String,
    pub player: Option<PlayerSnapshot>,
    pub files: Vec<BackupFileEntry>,
}

impl BackupManifest {
    pub fn total_bytes(&self) -> usize {
        self.files.iter().map(|f| f.size).sum()
    }

    pub fn summary_detail(&self) -> String {
        let ts = format_epoch_short(self.created_epoch);
        if self.files.is_empty() {
            format!("checkpoint only | {ts}")
        } else {
            format!("{} file(s) | {ts}", self.files.len())
        }
    }
}

/// Summary returned after creating a backup.
#[derive(Clone, Debug, PartialEq)]
pub struct BackupCreated {
    pub manifest: BackupManifest,
    pub pruned: usize,
}

/// Summary returned after atomically restoring a backup.
#[derive(Clone, Debug, PartialEq)]
pub struct RestoreSummary {
    pub backup_id: String,
    pub label: String,
    pub files_restored: usize,
    pub total_bytes: usize,
    pub player: Option<PlayerSnapshot>,
}

/// Safe, descriptive backup/restore error variants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackupError {
    SaveInProgress,
    NoBackupDir,
    IoFailed(&'static str),
    NotFound,
    CorruptBackup(String),
}

impl BackupError {
    pub fn message(&self) -> String {
        match self {
            Self::SaveInProgress => {
                String::from("Game autosave is in progress — wait a moment and try again")
            }
            Self::NoBackupDir => String::from("Could not locate mods/mission-selector/backups"),
            Self::IoFailed(what) => format!("Backup I/O failed: {what}"),
            Self::NotFound => String::from("No pre-replay save backup found"),
            Self::CorruptBackup(detail) => format!("Backup integrity check failed ({detail})"),
        }
    }
}

/// Standard IEEE 802.3 CRC32 used to verify every backed-up save file before restoring.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Joins two path segments with `\` (normalizing duplicate separators).
pub fn join_path(base: &str, tail: &str) -> String {
    let b = base.trim_end_matches(['\\', '/']);
    let t = tail.trim_start_matches(['\\', '/']);
    if b.is_empty() {
        t.to_string()
    } else if t.is_empty() {
        b.to_string()
    } else {
        format!("{b}\\{t}")
    }
}

/// Returns the parent directory of `path`, or `None` if at root.
pub fn parent_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches(['\\', '/']);
    let idx = trimmed.rfind(['\\', '/'])?;
    if idx == 0 {
        return None;
    }
    let parent = &trimmed[..idx];
    // Don't strip Windows drive root like `C:` into empty/invalid string.
    if parent.len() == 2 && parent.as_bytes()[1] == b':' {
        return Some(format!("{parent}\\"));
    }
    Some(parent.to_string())
}

/// Sanitizes a mission/chapter label into a compact ASCII filename tag (max 24 chars).
pub fn sanitize_tag(label: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in label.chars() {
        if out.len() >= 24 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        String::from("replay")
    } else {
        out
    }
}

/// Formats a Unix epoch timestamp into `YYYY-MM-DD HH:MM UTC` (or `t+<secs>s` for monotonic fallback).
pub fn format_epoch_short(epoch: u64) -> String {
    if epoch < 1_500_000_000 {
        return format!("t+{epoch}s");
    }
    // Howard Hinnant's civil-from-days algorithm (UTC, exact for Gregorian calendar).
    let secs_of_day = epoch % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let z = (epoch / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// Discovered live save file with modification timestamp for source ranking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredSave {
    pub path: String,
    pub modified: u64,
}

fn is_story_or_player_slot(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("sarc") || lower == "player" || lower.starts_with("player~")
}

fn parse_version_dir(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('v').or_else(|| name.strip_prefix('V'))?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

fn collect_saves_in_dir(
    fs: &dyn BackupFs,
    dir: &str,
    depth: usize,
    out: &mut Vec<DiscoveredSave>,
) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Some(entries) = fs.list_dir(dir) else {
        return;
    };

    // 1. Check for offline XGameSave container (`Save%20Game%20Data` + `Save%20Game%20Header`).
    let has_offline_data = entries.iter().any(|e| !e.is_dir && e.name == "Save%20Game%20Data");
    let has_offline_hdr = entries
        .iter()
        .any(|e| !e.is_dir && e.name == "Save%20Game%20Header");
    if has_offline_data && has_offline_hdr {
        let dir_name = dir
            .trim_end_matches(['\\', '/'])
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("");
        if is_story_or_player_slot(dir_name) {
            for e in &entries {
                if !e.is_dir
                    && (e.name == "Save%20Game%20Data"
                        || e.name == "Save%20Game%20Header"
                        || e.name == ".display")
                {
                    out.push(DiscoveredSave {
                        path: join_path(dir, &e.name),
                        modified: e.modified,
                    });
                }
            }
        }
        return;
    }

    // 2. Check for versioned runtime container (`v<N>` subdirs containing `manifest`, `0`, `1`).
    let dir_name = dir
        .trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("");
    if is_story_or_player_slot(dir_name) {
        let mut best_ver: Option<(u64, String, Vec<FsEntry>)> = None;
        for e in &entries {
            if !e.is_dir {
                continue;
            }
            let Some(v) = parse_version_dir(&e.name) else {
                continue;
            };
            let vpath = join_path(dir, &e.name);
            let Some(ventries) = fs.list_dir(&vpath) else {
                continue;
            };
            let has_0 = ventries.iter().any(|f| !f.is_dir && f.name == "0");
            let has_1 = ventries.iter().any(|f| !f.is_dir && f.name == "1");
            if has_0 && has_1 && best_ver.as_ref().is_none_or(|(bv, _, _)| v > *bv) {
                best_ver = Some((v, vpath, ventries));
            }
        }
        if let Some((_, vpath, ventries)) = best_ver {
            for f in ventries {
                if !f.is_dir && (f.name == "0" || f.name == "1" || f.name == "manifest") {
                    out.push(DiscoveredSave {
                        path: join_path(&vpath, &f.name),
                        modified: f.modified,
                    });
                }
            }
            return;
        }
    }

    // 3. Recurse into subdirectories (skipping caches, logs, and backup dirs).
    for e in entries {
        if !e.is_dir {
            continue;
        }
        let lower = e.name.to_ascii_lowercase();
        if lower == "backups"
            || lower == "save-backups"
            || lower == "logs"
            || lower == "shaders"
            || lower == "cache"
            || lower == "mods"
        {
            continue;
        }
        let sub = join_path(dir, &e.name);
        collect_saves_in_dir(fs, &sub, depth + 1, out);
    }
}

/// Scans candidate save roots and selects the best live save root + its story/player save files.
///
/// Priority roots (e.g. explicitly configured via runtime env vars) win immediately when they
/// contain valid saves; otherwise the candidate root with the newest modified save file wins.
pub fn discover_save_files(
    fs: &dyn BackupFs,
    priority_roots: &[String],
    fallback_roots: &[String],
) -> Option<(String, Vec<DiscoveredSave>)> {
    for root in priority_roots {
        if root.is_empty() || !fs.is_dir(root) {
            continue;
        }
        let mut found = Vec::new();
        collect_saves_in_dir(fs, root, 0, &mut found);
        if !found.is_empty() {
            found.sort_by(|a, b| a.path.cmp(&b.path));
            return Some((root.clone(), found));
        }
    }

    let mut best: Option<(u64, String, Vec<DiscoveredSave>)> = None;
    for root in fallback_roots {
        if root.is_empty() || !fs.is_dir(root) {
            continue;
        }
        let mut found = Vec::new();
        collect_saves_in_dir(fs, root, 0, &mut found);
        if found.is_empty() {
            continue;
        }
        let newest = found.iter().map(|f| f.modified).max().unwrap_or(0);
        if best.as_ref().is_none_or(|(bn, _, _)| newest > *bn) {
            found.sort_by(|a, b| a.path.cmp(&b.path));
            best = Some((newest, root.clone(), found));
        }
    }
    best.map(|(_, root, files)| (root, files))
}

fn escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

fn unescape_str(s: &str) -> String {
    let inner = s
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(s);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Serializes a [`BackupManifest`] to deterministic TOML text.
pub fn serialize_manifest(m: &BackupManifest) -> String {
    let mut s = String::new();
    s.push_str("version = 1\n");
    s.push_str(&format!("id = \"{}\"\n", escape_str(&m.id)));
    s.push_str(&format!("created_epoch = {}\n", m.created_epoch));
    s.push_str(&format!("label = \"{}\"\n", escape_str(&m.label)));
    s.push_str(&format!("save_root = \"{}\"\n", escape_str(&m.save_root)));
    s.push_str(&format!("file_count = {}\n", m.files.len()));
    if let Some(p) = m.player {
        s.push_str(&format!(
            "player_pos = \"{:.3},{:.3},{:.3}\"\n",
            p.pos.x, p.pos.y, p.pos.z
        ));
        s.push_str(&format!("player_heading = \"{:.4}\"\n", p.heading));
        s.push_str(&format!("player_health = {}\n", p.health));
        if let Some(r) = p.relationship_level {
            s.push_str(&format!("relationship_level = {r}\n"));
        }
        if let Some(c) = p.criminal_status {
            s.push_str(&format!("criminal_status = {c}\n"));
        }
    }
    for f in &m.files {
        s.push_str(&format!(
            "file.{}.orig = \"{}\"\n",
            f.index,
            escape_str(&f.orig_path)
        ));
        s.push_str(&format!("file.{}.size = {}\n", f.index, f.size));
        s.push_str(&format!("file.{}.crc32 = {:#010x}\n", f.index, f.crc32));
    }
    s
}

/// Parses a `manifest.toml` back into a [`BackupManifest`]. Returns `None` on malformed data.
pub fn parse_manifest(text: &str) -> Option<BackupManifest> {
    let mut version: Option<u32> = None;
    let mut id: Option<String> = None;
    let mut created_epoch: Option<u64> = None;
    let mut label = String::from("Pre-Replay Save");
    let mut save_root = String::new();
    let mut file_count: usize = 0;

    let mut pos: Option<Vec3> = None;
    let mut heading: f32 = 0.0;
    let mut health: i32 = 200;
    let mut rel: Option<u32> = None;
    let mut crim: Option<u32> = None;

    let mut origs: Vec<(usize, String)> = Vec::new();
    let mut sizes: Vec<(usize, usize)> = Vec::new();
    let mut crcs: Vec<(usize, u32)> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "version" => version = val.parse().ok(),
            "id" => id = Some(unescape_str(val)),
            "created_epoch" => created_epoch = val.parse().ok(),
            "label" => label = unescape_str(val),
            "save_root" => save_root = unescape_str(val),
            "file_count" => file_count = val.parse().ok()?,
            "player_pos" => {
                let s = unescape_str(val);
                let mut parts = s.split(',');
                let x: f32 = parts.next()?.trim().parse().ok()?;
                let y: f32 = parts.next()?.trim().parse().ok()?;
                let z: f32 = parts.next()?.trim().parse().ok()?;
                if x.is_finite() && y.is_finite() && z.is_finite() {
                    pos = Some(Vec3::new(x, y, z));
                }
            }
            "player_heading" => {
                let s = unescape_str(val);
                if let Ok(h) = s.trim().parse::<f32>() {
                    if h.is_finite() {
                        heading = h;
                    }
                }
            }
            "player_health" => {
                if let Ok(h) = val.parse::<i32>() {
                    health = h;
                }
            }
            "relationship_level" => rel = val.parse().ok(),
            "criminal_status" => crim = val.parse().ok(),
            other => {
                if let Some(rest) = other.strip_prefix("file.") {
                    if let Some((idx_s, field)) = rest.split_once('.') {
                        if let Ok(idx) = idx_s.parse::<usize>() {
                            match field {
                                "orig" => origs.push((idx, unescape_str(val))),
                                "size" => {
                                    if let Ok(sz) = val.parse::<usize>() {
                                        sizes.push((idx, sz));
                                    }
                                }
                                "crc32" => {
                                    let parsed = val
                                        .strip_prefix("0x")
                                        .or_else(|| val.strip_prefix("0X"))
                                        .and_then(|h| u32::from_str_radix(h, 16).ok())
                                        .or_else(|| val.parse::<u32>().ok());
                                    if let Some(c) = parsed {
                                        crcs.push((idx, c));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }

    if version != Some(1) {
        return None;
    }
    let id = id.filter(|s| !s.is_empty())?;
    let created_epoch = created_epoch?;

    let mut files = Vec::with_capacity(file_count);
    for idx in 0..file_count {
        let orig_path = origs
            .iter()
            .find(|(i, _)| *i == idx)
            .map(|(_, p)| p.clone())?;
        let size = sizes.iter().find(|(i, _)| *i == idx).map(|(_, s)| *s)?;
        let crc = crcs.iter().find(|(i, _)| *i == idx).map(|(_, c)| *c)?;
        files.push(BackupFileEntry {
            index: idx,
            orig_path,
            size,
            crc32: crc,
        });
    }

    let player = pos.map(|p| PlayerSnapshot {
        pos: p,
        heading,
        health,
        relationship_level: rel,
        criminal_status: crim,
    });

    Some(BackupManifest {
        id,
        created_epoch,
        label,
        save_root,
        player,
        files,
    })
}

/// Lists all valid committed backups in `backups_root`, sorted newest-first.
pub fn list_backups(fs: &dyn BackupFs, backups_root: &str) -> Vec<BackupManifest> {
    let Some(entries) = fs.list_dir(backups_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in entries {
        if !e.is_dir || !e.name.starts_with(BACKUP_DIR_PREFIX) {
            continue;
        }
        let dir = join_path(backups_root, &e.name);
        let manifest_path = join_path(&dir, "manifest.toml");
        let Some(bytes) = fs.read_file(&manifest_path, MAX_MANIFEST_BYTES) else {
            continue;
        };
        let Ok(text) = core::str::from_utf8(&bytes) else {
            continue;
        };
        if let Some(m) = parse_manifest(text) {
            out.push(m);
        }
    }
    out.sort_by(|a, b| {
        b.created_epoch
            .cmp(&a.created_epoch)
            .then_with(|| b.id.cmp(&a.id))
    });
    out
}

fn delete_dir_tree(fs: &mut dyn BackupFs, dir: &str, depth: usize) {
    if depth > 4 {
        return;
    }
    if let Some(entries) = fs.list_dir(dir) {
        for e in entries {
            let p = join_path(dir, &e.name);
            if e.is_dir {
                delete_dir_tree(fs, &p, depth + 1);
            } else {
                let _ = fs.delete_file(&p);
            }
        }
    }
    let _ = fs.remove_dir(dir);
}

/// Prunes older committed `backup_*` directories beyond `max_keep`, keeping `keep_id` protected.
pub fn prune_old_backups(
    fs: &mut dyn BackupFs,
    backups_root: &str,
    max_keep: usize,
    keep_id: Option<&str>,
) -> usize {
    let keep = max_keep.max(1);
    let list = list_backups(fs, backups_root);
    if list.len() <= keep {
        return 0;
    }
    let mut pruned = 0usize;
    for m in list.iter().skip(keep) {
        if keep_id.is_some_and(|k| k == m.id) {
            continue;
        }
        let dir = join_path(backups_root, &m.id);
        delete_dir_tree(fs, &dir, 0);
        pruned += 1;
    }
    pruned
}

/// Creates a timestamped, atomically-committed pre-replay backup and rotates older backups.
pub fn create_backup(
    fs: &mut dyn BackupFs,
    backups_root: &str,
    priority_roots: &[String],
    fallback_roots: &[String],
    label: &str,
    created_epoch: u64,
    player: Option<PlayerSnapshot>,
    max_keep: usize,
) -> Result<BackupCreated, BackupError> {
    if backups_root.is_empty() {
        return Err(BackupError::NoBackupDir);
    }
    if !fs.create_dir_all(backups_root) {
        return Err(BackupError::IoFailed("cannot create backups folder"));
    }

    let tag = sanitize_tag(label);
    let mut id = format!("{BACKUP_DIR_PREFIX}{created_epoch:012}_{tag}");
    // Guarantee uniqueness if two backups are triggered within the same second.
    let mut suffix = 1u32;
    while fs.is_dir(&join_path(backups_root, &id)) && suffix < 100 {
        id = format!("{BACKUP_DIR_PREFIX}{created_epoch:012}_{tag}_{suffix}");
        suffix += 1;
    }

    let backup_dir = join_path(backups_root, &id);
    let files_dir = join_path(&backup_dir, "files");
    if !fs.create_dir_all(&files_dir) {
        return Err(BackupError::IoFailed("cannot create backup snapshot folder"));
    }

    let (save_root, discovered) = discover_save_files(fs, priority_roots, fallback_roots)
        .unwrap_or_else(|| (String::new(), Vec::new()));

    let mut file_entries = Vec::with_capacity(discovered.len());
    for (idx, item) in discovered.iter().enumerate() {
        let Some(data) = fs.read_file(&item.path, MAX_SAVE_FILE_BYTES) else {
            delete_dir_tree(fs, &backup_dir, 0);
            return Err(BackupError::IoFailed("could not read live save file"));
        };
        let dst = join_path(&files_dir, &format!("f{idx}.bin"));
        if !fs.write_file_atomic(&dst, &data) {
            delete_dir_tree(fs, &backup_dir, 0);
            return Err(BackupError::IoFailed("could not write backup copy"));
        }
        file_entries.push(BackupFileEntry {
            index: idx,
            orig_path: item.path.clone(),
            size: data.len(),
            crc32: crc32(&data),
        });
    }

    let manifest = BackupManifest {
        id: id.clone(),
        created_epoch,
        label: label.to_string(),
        save_root,
        player,
        files: file_entries,
    };

    let manifest_text = serialize_manifest(&manifest);
    let manifest_path = join_path(&backup_dir, "manifest.toml");
    if !fs.write_file_atomic(&manifest_path, manifest_text.as_bytes()) {
        delete_dir_tree(fs, &backup_dir, 0);
        return Err(BackupError::IoFailed("could not commit backup manifest"));
    }

    let pruned = prune_old_backups(fs, backups_root, max_keep, Some(&id));
    Ok(BackupCreated { manifest, pruned })
}

/// Verifies every file in `backup_id` (size + CRC32) before atomically restoring all files
/// back to their original live save paths. Never overwrites live files if any check fails.
pub fn restore_backup(
    fs: &mut dyn BackupFs,
    backups_root: &str,
    backup_id: &str,
) -> Result<RestoreSummary, BackupError> {
    let backup_dir = join_path(backups_root, backup_id);
    let manifest_path = join_path(&backup_dir, "manifest.toml");
    let bytes = fs
        .read_file(&manifest_path, MAX_MANIFEST_BYTES)
        .ok_or(BackupError::NotFound)?;
    let text = core::str::from_utf8(&bytes)
        .map_err(|_| BackupError::CorruptBackup(String::from("invalid UTF-8 manifest")))?;
    let manifest = parse_manifest(text)
        .ok_or_else(|| BackupError::CorruptBackup(String::from("malformed manifest.toml")))?;

    // Phase 1: load and CRC-verify EVERY file before touching any live save file.
    let files_dir = join_path(&backup_dir, "files");
    let mut verified: Vec<(&BackupFileEntry, Vec<u8>)> = Vec::with_capacity(manifest.files.len());
    for entry in &manifest.files {
        let src = join_path(&files_dir, &format!("f{}.bin", entry.index));
        let data = fs.read_file(&src, MAX_SAVE_FILE_BYTES).ok_or_else(|| {
            BackupError::CorruptBackup(format!("missing f{}.bin", entry.index))
        })?;
        if data.len() != entry.size {
            return Err(BackupError::CorruptBackup(format!(
                "size mismatch on f{}.bin ({} != {})",
                entry.index,
                data.len(),
                entry.size
            )));
        }
        let actual_crc = crc32(&data);
        if actual_crc != entry.crc32 {
            return Err(BackupError::CorruptBackup(format!(
                "CRC32 mismatch on f{}.bin ({actual_crc:#010x} != {:#010x})",
                entry.index, entry.crc32
            )));
        }
        verified.push((entry, data));
    }

    // Phase 2: atomically restore all verified save files to their original paths.
    let mut total_bytes = 0usize;
    for (entry, data) in &verified {
        if let Some(parent) = parent_path(&entry.orig_path) {
            let _ = fs.create_dir_all(&parent);
        }
        if !fs.write_file_atomic(&entry.orig_path, data) {
            return Err(BackupError::IoFailed("could not write restored save file"));
        }
        total_bytes += data.len();
    }

    Ok(RestoreSummary {
        backup_id: manifest.id,
        label: manifest.label,
        files_restored: verified.len(),
        total_bytes,
        player: manifest.player,
    })
}

// ---------------------------------------------------------------------------
// Live Win32 `no_std` backend (`WinSysFs`) & in-game runtime integration
// ---------------------------------------------------------------------------

#[cfg(not(test))]
struct WinSysFs;

#[cfg(not(test))]
impl WinSysFs {
    fn wide(path: &str) -> WidePath {
        WidePath::join(&[], path)
    }

    fn remove_dir_raw(path: &WidePath) -> bool {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static CACHE: AtomicUsize = AtomicUsize::new(0);
        let mut f = CACHE.load(Ordering::Relaxed);
        if f == 0 && viper_rt::link::is_linked() {
            f = viper_rt::link::optional_import("RemoveDirectoryW").unwrap_or(1);
            CACHE.store(f, Ordering::Relaxed);
        }
        if f <= 1 {
            return false;
        }
        // SAFETY: verified game import `RemoveDirectoryW(LPCWSTR) -> BOOL`.
        let func: unsafe extern "system" fn(*const u16) -> i32 =
            unsafe { core::mem::transmute(f) };
        unsafe { func(path.units().as_ptr()) != 0 }
    }
}

#[cfg(not(test))]
impl BackupFs for WinSysFs {
    fn is_dir(&self, path: &str) -> bool {
        sys::is_dir(&Self::wide(path))
    }

    fn create_dir_all(&mut self, path: &str) -> bool {
        let wp = Self::wide(path);
        if sys::is_dir(&wp) {
            return true;
        }
        let mut stack = Vec::new();
        let mut cur = path.to_string();
        while !cur.is_empty() && !sys::is_dir(&Self::wide(&cur)) {
            stack.push(cur.clone());
            match parent_path(&cur) {
                Some(p) if p != cur => cur = p,
                _ => break,
            }
        }
        for dir in stack.into_iter().rev() {
            if !sys::create_dir(&Self::wide(&dir)) {
                return false;
            }
        }
        sys::is_dir(&wp)
    }

    fn list_dir(&self, path: &str) -> Option<Vec<FsEntry>> {
        let entries = sys::list_dir(&Self::wide(path))?;
        Some(
            entries
                .into_iter()
                .map(|e| FsEntry {
                    name: e.name,
                    is_dir: e.is_dir,
                    size: e.size,
                    modified: e.modified,
                })
                .collect(),
        )
    }

    fn read_file(&self, path: &str, max: usize) -> Option<Vec<u8>> {
        sys::read_file(&Self::wide(path), max)
    }

    fn write_file_atomic(&mut self, path: &str, data: &[u8]) -> bool {
        sys::write_file_atomic(&Self::wide(path), data)
    }

    fn delete_file(&mut self, path: &str) -> bool {
        sys::delete_file(&Self::wide(path))
    }

    fn remove_dir(&mut self, path: &str) -> bool {
        Self::remove_dir_raw(&Self::wide(path))
    }
}

#[cfg(not(test))]
fn current_utc_epoch() -> u64 {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static CACHE: AtomicUsize = AtomicUsize::new(0);
    let mut f = CACHE.load(Ordering::Relaxed);
    if f == 0 && viper_rt::link::is_linked() {
        f = viper_rt::link::optional_import("GetSystemTimeAsFileTime")
            .or_else(|| viper_rt::link::optional_import("GetSystemTimePreciseAsFileTime"))
            .unwrap_or(1);
        CACHE.store(f, Ordering::Relaxed);
    }
    if f > 1 {
        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        let mut ft = FileTime { low: 0, high: 0 };
        // SAFETY: verified game import `GetSystemTimeAsFileTime(LPFILETIME)`.
        let func: unsafe extern "system" fn(*mut FileTime) = unsafe { core::mem::transmute(f) };
        unsafe { func(&mut ft) };
        let ticks = ((ft.high as u64) << 32) | (ft.low as u64);
        // Windows FILETIME epoch (1601-01-01) -> Unix epoch (1970-01-01) = 11644473600s.
        const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
        let secs = ticks / 10_000_000;
        if secs > EPOCH_DIFF_SECS {
            return secs - EPOCH_DIFF_SECS;
        }
    }
    sys::now_ms() / 1_000
}

#[cfg(not(test))]
fn exe_dir_string() -> Option<String> {
    let units = sys::exe_dir();
    if units.is_empty() {
        return None;
    }
    let s = String::from_utf16_lossy(&units);
    let trimmed = s.trim_end_matches(['\\', '/']).to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Resolves `<game_root>\mods\mission-selector\backups` from the running executable folder.
#[cfg(not(test))]
pub fn live_backups_root() -> Option<String> {
    let exe_dir = exe_dir_string()?;
    let direct_mods = join_path(&exe_dir, "mods");
    if sys::is_dir(&WinSysFs::wide(&direct_mods)) {
        return Some(join_path(&direct_mods, "mission-selector\\backups"));
    }
    if let Some(parent) = parent_path(&exe_dir) {
        let parent_mods = join_path(&parent, "mods");
        if sys::is_dir(&WinSysFs::wide(&parent_mods)) {
            return Some(join_path(&parent_mods, "mission-selector\\backups"));
        }
    }
    Some(join_path(&exe_dir, "mods\\mission-selector\\backups"))
}

#[cfg(not(test))]
fn live_save_candidates() -> (Vec<String>, Vec<String>) {
    let mut priority = Vec::new();
    let mut fallback = Vec::new();

    for key in [
        "LEONIDA_SAVE_DIR",
        "VICTORY_DATA_DIR",
        "DARNER_DATA_DIR",
        "LARP_DATA_DIR",
    ] {
        if let Some(val) = viper_rt::win32::env_var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                priority.push(trimmed.to_string());
            }
        }
    }

    if let Some(local) = viper_rt::win32::env_var("LOCALAPPDATA") {
        let trimmed = local.trim();
        if !trimmed.is_empty() {
            fallback.push(join_path(trimmed, "VIper\\data"));
            fallback.push(join_path(trimmed, "victory\\data"));
            fallback.push(join_path(trimmed, "darner\\data"));
        }
    }

    if let Some(exe_dir) = exe_dir_string() {
        fallback.push(join_path(&exe_dir, "saves"));
        fallback.push(join_path(&exe_dir, "data"));
        if let Some(parent) = parent_path(&exe_dir) {
            fallback.push(join_path(&parent, "saves"));
            fallback.push(join_path(&parent, "data"));
        }
    }

    (priority, fallback)
}

/// Captures the player's current in-world position, health, and story tier.
pub fn capture_player_snapshot(g: &Game<'_>) -> Option<PlayerSnapshot> {
    let me = g.player().ok()?;
    let pos = me.position().ok()?;
    if !pos.x.is_finite() || !pos.y.is_finite() || !pos.z.is_finite() {
        return None;
    }
    let heading = me.heading().unwrap_or(0.0);
    let health = me
        .entity()
        .health()
        .map(|(hp, _)| hp as i32)
        .unwrap_or(200);
    let relationship_level = g.relationship_level().ok().map(|r| r.level());
    let criminal_status = g.criminal_status().ok().map(|c| c.level());
    Some(PlayerSnapshot {
        pos,
        heading: if heading.is_finite() { heading } else { 0.0 },
        health,
        relationship_level,
        criminal_status,
    })
}

/// Creates a live pre-replay save backup under `mods/mission-selector/backups/`.
#[cfg(not(test))]
pub fn create_live_backup(g: &Game<'_>, label: &str) -> Result<BackupCreated, BackupError> {
    if viper::stats::is_saving(g) {
        return Err(BackupError::SaveInProgress);
    }
    let root = live_backups_root().ok_or(BackupError::NoBackupDir)?;
    let (priority, fallback) = live_save_candidates();
    let epoch = current_utc_epoch();
    let snap = capture_player_snapshot(g);
    let mut fs = WinSysFs;
    let res = create_backup(
        &mut fs,
        &root,
        &priority,
        &fallback,
        label,
        epoch,
        snap,
        MAX_BACKUPS,
    )?;
    viper::log!(
        "mission-selector: created backup '{}' ({} file(s), {} bytes, pruned={}, root='{}')",
        res.manifest.id,
        res.manifest.files.len(),
        res.manifest.total_bytes(),
        res.pruned,
        res.manifest.save_root
    );
    Ok(res)
}

#[cfg(test)]
pub fn create_live_backup(_g: &Game<'_>, _label: &str) -> Result<BackupCreated, BackupError> {
    Err(BackupError::NoBackupDir)
}

/// Lists all valid backups currently stored in `mods/mission-selector/backups/`.
#[cfg(not(test))]
pub fn list_live_backups() -> Vec<BackupManifest> {
    let Some(root) = live_backups_root() else {
        return Vec::new();
    };
    list_backups(&WinSysFs, &root)
}

#[cfg(test)]
pub fn list_live_backups() -> Vec<BackupManifest> {
    Vec::new()
}

/// Restores a live backup cleanly: verifies CRC32 of all backed-up save files, aborts active
/// mod-launched replay scripts, atomically restores the save files on disk, and returns the
/// player to their pre-replay position & story state.
#[cfg(not(test))]
pub fn restore_live_backup(
    g: &Game<'_>,
    backup_id: &str,
    launched: &mut Vec<missions::LaunchedScript>,
) -> Result<RestoreSummary, BackupError> {
    if viper::stats::is_saving(g) {
        return Err(BackupError::SaveInProgress);
    }
    let root = live_backups_root().ok_or(BackupError::NoBackupDir)?;

    // Verify & atomically restore files on disk first (if verification fails, nothing is touched).
    let mut fs = WinSysFs;
    let summary = restore_backup(&mut fs, &root, backup_id)?;

    // Stop any mod-launched replay threads and clear lingering mission flags.
    let _ = missions::abort_or_reset_mission(g, launched);

    // Restore captured player position, health, wanted level, and story state in-world.
    if let Some(p) = summary.player {
        let _ = blips::teleport_safely(g, p.pos);
        if let Ok(me) = g.player() {
            let _ = me.clear_wanted_level();
            if p.health > 0 {
                let _ = me.set_health(p.health);
            } else {
                let _ = me.heal();
            }
        }
        if let Some(lvl) = p.relationship_level {
            if let Some(rl) = RelationshipLevel::from_level(lvl) {
                let _ = g.set_relationship_level(rl);
            }
        }
        if let Some(lvl) = p.criminal_status {
            if let Some(cs) = CriminalStatus::from_level(lvl) {
                let _ = g.set_criminal_status(cs);
            }
        }
    }

    viper::log!(
        "mission-selector: restored backup '{}' ({} file(s), {} bytes)",
        summary.backup_id,
        summary.files_restored,
        summary.total_bytes
    );
    Ok(summary)
}

#[cfg(test)]
pub fn restore_live_backup(
    _g: &Game<'_>,
    _backup_id: &str,
    _launched: &mut Vec<missions::LaunchedScript>,
) -> Result<RestoreSummary, BackupError> {
    Err(BackupError::NotFound)
}

// ---------------------------------------------------------------------------
// Host unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::{BTreeMap, BTreeSet};

    /// Deterministic in-memory filesystem for testing backup creation, rotation, atomic restore,
    /// CRC verification, and I/O failure handling on the host.
    #[derive(Default)]
    struct MemFs {
        dirs: BTreeSet<String>,
        files: BTreeMap<String, (Vec<u8>, u64)>,
        fail_writes_containing: Option<String>,
    }

    impl MemFs {
        fn norm(path: &str) -> String {
            path.replace('/', "\\").trim_end_matches('\\').to_string()
        }

        fn add_file(&mut self, path: &str, data: &[u8], modified: u64) {
            let n = Self::norm(path);
            if let Some(p) = parent_path(&n) {
                self.create_dir_all(&p);
            }
            self.files.insert(n, (data.to_vec(), modified));
        }

        fn read_exact(&self, path: &str) -> Option<&[u8]> {
            self.files.get(&Self::norm(path)).map(|(b, _)| b.as_slice())
        }
    }

    impl BackupFs for MemFs {
        fn is_dir(&self, path: &str) -> bool {
            self.dirs.contains(&Self::norm(path))
        }

        fn create_dir_all(&mut self, path: &str) -> bool {
            let n = Self::norm(path);
            if n.is_empty() {
                return false;
            }
            let mut acc = String::new();
            for part in n.split('\\') {
                if !acc.is_empty() {
                    acc.push('\\');
                }
                acc.push_str(part);
                self.dirs.insert(acc.clone());
            }
            true
        }

        fn list_dir(&self, path: &str) -> Option<Vec<FsEntry>> {
            let base = Self::norm(path);
            if !self.dirs.contains(&base) {
                return None;
            }
            let prefix = format!("{base}\\");
            let mut seen_dirs = BTreeSet::new();
            let mut out = Vec::new();
            for d in &self.dirs {
                if let Some(rest) = d.strip_prefix(&prefix) {
                    if !rest.is_empty() && !rest.contains('\\') && seen_dirs.insert(rest.to_string()) {
                        out.push(FsEntry {
                            name: rest.to_string(),
                            is_dir: true,
                            size: 0,
                            modified: 0,
                        });
                    }
                }
            }
            for (f, (data, mtime)) in &self.files {
                if let Some(rest) = f.strip_prefix(&prefix) {
                    if !rest.is_empty() && !rest.contains('\\') {
                        out.push(FsEntry {
                            name: rest.to_string(),
                            is_dir: false,
                            size: data.len() as u64,
                            modified: *mtime,
                        });
                    }
                }
            }
            Some(out)
        }

        fn read_file(&self, path: &str, max: usize) -> Option<Vec<u8>> {
            let (data, _) = self.files.get(&Self::norm(path))?;
            let len = data.len().min(max);
            Some(data[..len].to_vec())
        }

        fn write_file_atomic(&mut self, path: &str, data: &[u8]) -> bool {
            let n = Self::norm(path);
            if let Some(pat) = &self.fail_writes_containing {
                if n.contains(pat.as_str()) {
                    return false;
                }
            }
            let Some(p) = parent_path(&n) else {
                return false;
            };
            if !self.dirs.contains(&Self::norm(&p)) {
                return false;
            }
            self.files.insert(n, (data.to_vec(), 1));
            true
        }

        fn delete_file(&mut self, path: &str) -> bool {
            self.files.remove(&Self::norm(path)).is_some()
        }

        fn remove_dir(&mut self, path: &str) -> bool {
            let base = Self::norm(path);
            let prefix = format!("{base}\\");
            let has_children = self.files.keys().any(|k| k.starts_with(&prefix))
                || self.dirs.iter().any(|d| d.starts_with(&prefix));
            if has_children {
                return false;
            }
            self.dirs.remove(&base)
        }
    }

    #[test]
    fn offline_save_backup_and_atomic_restore_roundtrip() {
        let mut fs = MemFs::default();
        let save_root = "C:\\game\\saves";
        let data_path = "C:\\game\\saves\\local-user\\SARC0015\\Save%20Game%20Data";
        let hdr_path = "C:\\game\\saves\\local-user\\SARC0015\\Save%20Game%20Header";
        let orig_data = b"ORIGINAL-STORY-SAVE-BYTES-0123456789";
        let orig_hdr = b"ORIGINAL-HEADER-296";
        fs.add_file(data_path, orig_data, 500);
        fs.add_file(hdr_path, orig_hdr, 500);
        // Unrelated settings slot should NOT be touched.
        fs.add_file(
            "C:\\game\\saves\\local-user\\SettingsProfileSettings\\Save%20Game%20Data",
            b"SETTINGS",
            500,
        );

        let backups_root = "C:\\game\\mods\\mission-selector\\backups";
        let snap = PlayerSnapshot {
            pos: Vec3::new(-2351.63, -5522.83, 8.42),
            heading: 1.25,
            health: 185,
            relationship_level: Some(3),
            criminal_status: Some(2),
        };
        let created = create_backup(
            &mut fs,
            backups_root,
            &[save_root.to_string()],
            &[],
            "Jason's House (Keys Hub)",
            1_797_300_000,
            Some(snap),
            MAX_BACKUPS,
        )
        .expect("backup succeeds");

        assert_eq!(created.manifest.files.len(), 2);
        assert_eq!(created.pruned, 0);

        // Simulate autosave overwriting live save during a mission replay.
        fs.add_file(data_path, b"REPLAY-OVERWRITTEN-DATA", 600);
        fs.add_file(hdr_path, b"REPLAY-OVERWRITTEN-HDR", 600);
        assert_eq!(fs.read_exact(data_path), Some(&b"REPLAY-OVERWRITTEN-DATA"[..]));

        // Restore pre-replay backup and verify exact original bytes & player state return.
        let restored = restore_backup(&mut fs, backups_root, &created.manifest.id)
            .expect("restore succeeds");
        assert_eq!(restored.files_restored, 2);
        assert_eq!(restored.total_bytes, orig_data.len() + orig_hdr.len());
        assert_eq!(fs.read_exact(data_path), Some(&orig_data[..]));
        assert_eq!(fs.read_exact(hdr_path), Some(&orig_hdr[..]));
        let rp = restored.player.expect("player snapshot restored");
        assert!((rp.pos.x - (-2351.63)).abs() < 0.01);
        assert_eq!(rp.health, 185);
        assert_eq!(rp.relationship_level, Some(3));
        assert_eq!(rp.criminal_status, Some(2));
    }

    #[test]
    fn versioned_runtime_save_picks_newest_version_only() {
        let mut fs = MemFs::default();
        let data_root = "C:\\runtime\\data";
        let slot = "C:\\runtime\\data\\0001\\saves\\u1\\scid\\SARC0015~deadbeef";
        fs.add_file(&format!("{slot}\\v10\\0"), b"OLD-V10", 100);
        fs.add_file(&format!("{slot}\\v10\\1"), b"OLD-HDR-10", 100);
        fs.add_file(&format!("{slot}\\v42\\0"), b"NEW-V42-STORY", 420);
        fs.add_file(&format!("{slot}\\v42\\1"), b"NEW-HDR-42", 420);
        fs.add_file(&format!("{slot}\\v42\\manifest"), b"MANIFEST-42", 420);

        let backups_root = "C:\\game\\mods\\mission-selector\\backups";
        let created = create_backup(
            &mut fs,
            backups_root,
            &[],
            &[data_root.to_string()],
            "Raul's Houseboat",
            1_797_300_100,
            None,
            MAX_BACKUPS,
        )
        .expect("versioned backup succeeds");

        assert_eq!(created.manifest.files.len(), 3);
        assert!(created
            .manifest
            .files
            .iter()
            .all(|f| f.orig_path.contains("\\v42\\")));
    }

    #[test]
    fn backup_rotation_keeps_newest_max_backups_and_prunes_oldest() {
        let mut fs = MemFs::default();
        let save_root = "C:\\game\\saves";
        fs.add_file(
            "C:\\game\\saves\\local-user\\SARC0015\\Save%20Game%20Data",
            b"STORY",
            100,
        );
        fs.add_file(
            "C:\\game\\saves\\local-user\\SARC0015\\Save%20Game%20Header",
            b"HDR",
            100,
        );

        let backups_root = "C:\\game\\mods\\mission-selector\\backups";
        // Create 7 sequential backups with MAX_BACKUPS = 5 -> oldest 2 must be pruned.
        for i in 0..7u64 {
            let res = create_backup(
                &mut fs,
                backups_root,
                &[save_root.to_string()],
                &[],
                &format!("Mission {i}"),
                1_797_300_000 + i * 10,
                None,
                MAX_BACKUPS,
            )
            .expect("backup succeeds");
            if i < 5 {
                assert_eq!(res.pruned, 0);
            } else {
                assert_eq!(res.pruned, 1);
            }
        }

        let remaining = list_backups(&fs, backups_root);
        assert_eq!(remaining.len(), MAX_BACKUPS);
        // Sorted newest-first: Mission 6 down to Mission 2.
        assert_eq!(remaining[0].label, "Mission 6");
        assert_eq!(remaining[4].label, "Mission 2");
        assert!(remaining.iter().all(|m| m.label != "Mission 0" && m.label != "Mission 1"));
    }

    #[test]
    fn corrupt_backup_fails_crc_without_touching_live_save() {
        let mut fs = MemFs::default();
        let save_root = "C:\\game\\saves";
        let live_data = "C:\\game\\saves\\local-user\\SARC0015\\Save%20Game%20Data";
        let live_hdr = "C:\\game\\saves\\local-user\\SARC0015\\Save%20Game%20Header";
        fs.add_file(live_data, b"PRE-REPLAY-GOOD", 100);
        fs.add_file(live_hdr, b"PRE-REPLAY-HDR", 100);

        let backups_root = "C:\\game\\mods\\mission-selector\\backups";
        let created = create_backup(
            &mut fs,
            backups_root,
            &[save_root.to_string()],
            &[],
            "Heist",
            1_797_300_200,
            None,
            MAX_BACKUPS,
        )
        .expect("backup created");

        // Corrupt f0.bin inside the backup folder (same size, flipped byte).
        let f0 = format!("{backups_root}\\{}\\files\\f0.bin", created.manifest.id);
        fs.add_file(&f0, b"PRE-REPLAY-BAD!", 200);

        // Live save has newer content that must NOT be overwritten on CRC failure.
        fs.add_file(live_data, b"CURRENT-LIVE-SAVE", 300);

        let err = restore_backup(&mut fs, backups_root, &created.manifest.id)
            .expect_err("corrupt backup must fail CRC check");
        assert!(matches!(err, BackupError::CorruptBackup(_)));
        assert_eq!(fs.read_exact(live_data), Some(&b"CURRENT-LIVE-SAVE"[..]));
    }

    #[test]
    fn failed_manifest_write_rolls_back_and_incomplete_dirs_are_ignored() {
        let mut fs = MemFs::default();
        let save_root = "C:\\game\\saves";
        fs.add_file(
            "C:\\game\\saves\\local-user\\SARC0015\\Save%20Game%20Data",
            b"STORY",
            100,
        );
        fs.add_file(
            "C:\\game\\saves\\local-user\\SARC0015\\Save%20Game%20Header",
            b"HDR",
            100,
        );
        let backups_root = "C:\\game\\mods\\mission-selector\\backups";
        // Simulate a stray incomplete backup folder with no manifest.toml.
        fs.create_dir_all(&format!("{backups_root}\\backup_000000000001_crashed\\files"));
        assert!(list_backups(&fs, backups_root).is_empty());

        // Simulate disk-full failure when committing manifest.toml -> must return IoFailed & leave 0 valid backups.
        fs.fail_writes_containing = Some(String::from("manifest.toml"));
        let err = create_backup(
            &mut fs,
            backups_root,
            &[save_root.to_string()],
            &[],
            "Broken",
            1_797_300_300,
            None,
            MAX_BACKUPS,
        )
        .expect_err("manifest write failure must return error");
        assert!(matches!(err, BackupError::IoFailed(_)));
        assert!(list_backups(&fs, backups_root).is_empty());
    }

    #[test]
    fn missing_save_dir_still_captures_checkpoint_snapshot_safely() {
        let mut fs = MemFs::default();
        let backups_root = "C:\\game\\mods\\mission-selector\\backups";
        let snap = PlayerSnapshot {
            pos: Vec3::new(10.0, 20.0, 30.0),
            heading: 0.5,
            health: 200,
            relationship_level: None,
            criminal_status: None,
        };
        let created = create_backup(
            &mut fs,
            backups_root,
            &[String::from("C:\\nonexistent\\saves")],
            &[],
            "Custom Script",
            1_797_300_400,
            Some(snap),
            MAX_BACKUPS,
        )
        .expect("checkpoint-only backup succeeds");
        assert!(created.manifest.files.is_empty());
        assert!(created.manifest.player.is_some());

        let restored = restore_backup(&mut fs, backups_root, &created.manifest.id)
            .expect("checkpoint-only restore succeeds");
        assert_eq!(restored.files_restored, 0);
        assert!(restored.player.is_some());
    }

    #[test]
    fn tag_sanitization_and_epoch_formatting() {
        assert_eq!(sanitize_tag("Jason's House (Keys Hub)"), "jason_s_house_keys_hub");
        assert_eq!(sanitize_tag("   !!!   "), "replay");
        assert_eq!(format_epoch_short(1_797_300_000), "2026-12-15 02:00 UTC");
        assert_eq!(format_epoch_short(42), "t+42s");
    }
}
