use rusqlite::{Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const MTIME_TOLERANCE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct EntryMeta {
    len: u64,
    modified: SystemTime,
}

fn snapshot(dir: &Path) -> Result<HashMap<String, EntryMeta>, String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed to read '{}': {e}", dir.display()))?;
    let mut files = HashMap::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read directory entry: {e}"))?;
        let meta = entry.metadata().map_err(|e| format!("Failed to read metadata: {e}"))?;
        if meta.is_file() {
            if let Some(name) = entry.file_name().to_str() {
                files.insert(name.to_owned(), EntryMeta {
                    len: meta.len(),
                    modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                });
            }
        }
    }
    Ok(files)
}

fn unchanged(candidate: EntryMeta, existing: EntryMeta) -> bool {
    candidate.len == existing.len
        && candidate.modified.duration_since(existing.modified)
            .or_else(|_| existing.modified.duration_since(candidate.modified))
            .is_ok_and(|d| d <= MTIME_TOLERANCE)
}

fn newer_or_better(candidate: EntryMeta, existing: EntryMeta) -> bool {
    if let Ok(diff) = candidate.modified.duration_since(existing.modified) {
        if diff > MTIME_TOLERANCE { return true; }
    }
    if let Ok(diff) = existing.modified.duration_since(candidate.modified) {
        if diff > MTIME_TOLERANCE { return false; }
    }
    if candidate.len != existing.len { return candidate.len > existing.len; }
    candidate.modified > existing.modified
}

/// Conservatively identifies paths on local storage. Unknown/network/FUSE volumes are staged.
pub fn is_local_ssd_path(path: &Path) -> bool {
    let absolute = if path.is_absolute() { path.to_path_buf() } else {
        let Ok(cwd) = std::env::current_dir() else { return false; };
        cwd.join(path)
    };
    if absolute.components().any(|part| {
        let name = part.as_os_str().to_string_lossy().to_ascii_lowercase();
        name.contains("drivefs") || name.contains("google drive") || name.contains("googledrive")
    }) { return false; }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::path::{Component, Prefix};
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDriveTypeW(root: *const u16) -> u32;
            fn GetVolumeInformationW(root: *const u16, volume: *mut u16, volume_len: u32,
                serial: *mut u32, max_component: *mut u32, flags: *mut u32,
                filesystem: *mut u16, filesystem_len: u32) -> i32;
        }
        let drive = match absolute.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
                _ => return false,
            },
            _ => return false,
        };
        let root: Vec<u16> = std::ffi::OsStr::new(&format!("{}:\\", drive as char))
            .encode_wide().chain(Some(0)).collect();
        let mut filesystem = [0u16; 64];
        // DriveFS has a synthetic filesystem, even when it reports DRIVE_FIXED (3).
        unsafe {
            if GetDriveTypeW(root.as_ptr()) != 3 || GetVolumeInformationW(root.as_ptr(),
                std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(),
                std::ptr::null_mut(), filesystem.as_mut_ptr(), filesystem.len() as u32) == 0 {
                return false;
            }
        }
        let end = filesystem.iter().position(|&c| c == 0).unwrap_or(filesystem.len());
        matches!(String::from_utf16_lossy(&filesystem[..end]).to_ascii_lowercase().as_str(), "ntfs" | "refs")
    }
    #[cfg(not(windows))]
    {
        absolute.starts_with(std::env::temp_dir())
            || std::env::var_os("HOME").is_some_and(|home| absolute.starts_with(home))
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Owns only a scratch database and its SQLite sidecars, including on error/cancellation.
struct StagedSqlite {
    path: PathBuf,
    directory: Option<PathBuf>,
}

impl StagedSqlite {
    fn new(path: Option<PathBuf>) -> Result<Self, String> {
        if let Some(path) = path {
            return Ok(Self { path, directory: None });
        }
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("antigravity_sqlite_{}_{}_{}",
            std::process::id(), SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default().as_nanos(), NEXT_TEMP.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).map_err(|e| format!("Failed to create SQLite staging directory: {e}"))?;
        Ok(Self { path: dir.join("staged.db"), directory: Some(dir) })
    }

    // `None` probes sidecars by copying, not by opening SQLite on the source.
    fn copy_from(&self, src: &Path, sidecars: Option<[bool; 2]>) -> Result<(), String> {
        remove_sqlite_sidecars(&self.path);
        fs::copy(src, &self.path).map_err(|e| format!("Failed to stage '{}': {e}", src.display()))?;
        for (index, suffix) in ["-wal", "-shm"].iter().enumerate() {
            if sidecars.is_some_and(|present| !present[index]) { continue; }
            if let Err(e) = fs::copy(sidecar(src, suffix), sidecar(&self.path, suffix)) {
                if sidecars.is_some() || e.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!("Failed to stage '{}{suffix}': {e}", src.display()));
                }
            }
        }
        Ok(())
    }
}

impl Drop for StagedSqlite {
    fn drop(&mut self) {
        remove_sqlite_sidecars(&self.path);
        let _ = fs::remove_file(&self.path);
        if let Some(dir) = &self.directory { let _ = fs::remove_dir(dir); }
    }
}

fn active_wal(files: &HashMap<String, EntryMeta>, name: &str) -> bool {
    files.get(&format!("{name}-wal")).is_some_and(|meta| meta.len > 32)
}

fn snapshot_sidecars(files: &HashMap<String, EntryMeta>, name: &str) -> [bool; 2] {
    let active = active_wal(files, name);
    [active, active && files.contains_key(&format!("{name}-shm"))]
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct MergeStats {
    pub copied: usize,
    pub updated: usize,
    pub kept_existing: usize,
    pub conflicts_resolved: usize,
    pub orphans_removed: usize,
    pub rows_merged: usize,
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Sync cancelled by user.".to_string())
    } else {
        Ok(())
    }
}

fn file_mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn is_excluded_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".log") || lower.ends_with(".tmp") || lower.ends_with(".bak")
        || lower.ends_with(".sync_tmp")
}

/// Detects Google Drive conflict copies like `foo (1).pb`, `uuid (2).db`, or `name (1)`.
/// Returns the canonical base filename if `file_name` matches a Drive conflict pattern.
pub fn canonical_name_if_conflict(file_name: &str) -> Option<String> {
    // Split stem and extension (only last dot after any ')')
    let (stem, ext) = match file_name.rfind('.') {
        Some(dot_idx) => (&file_name[..dot_idx], &file_name[dot_idx..]),
        None => (file_name, ""),
    };

    let open = stem.rfind(" (")?;
    if !stem.ends_with(')') {
        return None;
    }
    let digits = &stem[open + 2..stem.len() - 1];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let base_stem = &stem[..open];
    if base_stem.is_empty() {
        return None;
    }
    Some(format!("{base_stem}{ext}"))
}

/// Runs `PRAGMA wal_checkpoint(TRUNCATE)` on a SQLite database so all WAL pages are flushed
/// into the main `.db` file and sidecar `-wal`/`-shm` files are cleanly removed.
pub fn checkpoint_sqlite_file(db_path: &Path) -> bool {
    if !is_local_ssd_path(db_path) || !db_path.is_file() {
        return false;
    }
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return false;
    };
    let _ = conn.busy_timeout(Duration::from_millis(2000));
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| row.get::<_, i64>(0))
        .is_ok_and(|busy| busy == 0)
}

/// Returns `true` if `db_path` opens cleanly and passes `PRAGMA quick_check`.
pub fn sqlite_quick_check(db_path: &Path) -> bool {
    if !is_local_ssd_path(db_path) || !db_path.is_file() || file_size(db_path) == 0 {
        return false;
    }
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return false;
    };
    let _ = conn.busy_timeout(Duration::from_millis(1500));
    conn.query_row("PRAGMA quick_check;", [], |row| row.get::<_, String>(0))
        .map(|res| res.eq_ignore_ascii_case("ok"))
        .unwrap_or(false)
}

/// Returns `true` if `candidate` should replace `existing` (newest-wins with 2s Drive tolerance;
/// within 2s, prefers larger file if sizes differ, otherwise strictly newer mtime).
fn is_newer_or_better(candidate: &Path, existing: &Path) -> bool {
    newer_or_better(
        EntryMeta { len: file_size(candidate), modified: file_mtime(candidate) },
        EntryMeta { len: file_size(existing), modified: file_mtime(existing) },
    )
}

fn copy_file_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    copy_file_atomic_with_mtime(src, dst, file_mtime(src))
}

fn preserve_mtime(path: &Path, modified: SystemTime) {
    if let Ok(file) = fs::File::options().write(true).open(path) {
        let _ = file.set_modified(modified);
    }
}

fn copy_file_atomic_with_mtime(src: &Path, dst: &Path, modified: SystemTime) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create directory '{}': {e}", parent.display()))?;
    }
    let tmp = dst.with_extension("sync_tmp");
    fs::copy(src, &tmp).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "Failed to copy '{}' -> '{}': {e}",
            src.display(),
            dst.display()
        )
    })?;
    finalize_atomic(&tmp, dst)?;
    preserve_mtime(dst, modified);
    Ok(())
}

fn finalize_atomic(tmp: &Path, dst: &Path) -> Result<(), String> {
    // Rust uses replacement semantics on Windows too. Do not delete the old file on failure.
    fs::rename(tmp, dst).map_err(|e| {
        let _ = fs::remove_file(tmp);
        format!("Failed to finalize '{}': {e}", dst.display())
    })
}

fn remove_sqlite_sidecars(db_path: &Path) {
    let _ = fs::remove_file(sidecar(db_path, "-wal"));
    let _ = fs::remove_file(sidecar(db_path, "-shm"));
}

/// Resolves Google Drive conflict duplicates using the same snapshot as the merge.
fn cleanup_snapshot_conflicts(dir: &Path, files: &mut HashMap<String, EntryMeta>) -> usize {
    let mut conflicts: Vec<_> = files.keys().filter_map(|name| {
        canonical_name_if_conflict(name).map(|base| (name.clone(), base))
    }).collect();
    conflicts.sort();
    let mut resolved = 0;
    for (name, base) in conflicts {
        let Some(&meta) = files.get(&name) else { continue; };
        let base_meta = files.get(&base).copied();
        let src = dir.join(&name);
        let dst = dir.join(&base);
        let is_db = base.to_ascii_lowercase().ends_with(".db");
        // Conflict checks are rare; stage even local copies to avoid modifying either contender.
        let staged = if is_db {
            let Ok(tmp) = StagedSqlite::new(None) else { continue; };
            if tmp.copy_from(&src, Some(snapshot_sidecars(files, &name))).is_err() {
                continue;
            }
            if active_wal(files, &name) && !checkpoint_sqlite_file(&tmp.path) { continue; }
            Some(tmp)
        } else { None };
        let candidate = staged.as_ref().map_or(src.as_path(), |tmp| tmp.path.as_path());
        let candidate_valid = !is_db || sqlite_quick_check(candidate);
        let base_valid = base_meta.is_some() && (!is_db || {
            StagedSqlite::new(None).is_ok_and(|tmp| {
                tmp.copy_from(&dst, Some(snapshot_sidecars(files, &base))).is_ok()
                    && (!active_wal(files, &base) || checkpoint_sqlite_file(&tmp.path))
                    && sqlite_quick_check(&tmp.path)
            })
        });
        let replace = candidate_valid && (!base_valid
            || base_meta.is_none_or(|old| newer_or_better(meta, old)));
        if replace {
            let len = if is_db { file_size(candidate) } else { meta.len };
            if copy_file_atomic_with_mtime(candidate, &dst, meta.modified).is_err() { continue; }
            if is_db {
                remove_sqlite_sidecars(&dst);
                files.remove(&format!("{base}-wal"));
                files.remove(&format!("{base}-shm"));
            }
            files.insert(base, EntryMeta { len, ..meta });
        }
        if (replace || base_valid) && fs::remove_file(&src).is_ok() {
            files.remove(&name);
            if is_db {
                remove_sqlite_sidecars(&src);
                files.remove(&format!("{name}-wal"));
                files.remove(&format!("{name}-shm"));
            }
            resolved += 1;
        }
    }
    resolved
}

/// Resolves Google Drive conflict copies in one directory (non-recursive).
pub fn cleanup_drive_conflicts_in_dir(dir: &Path) -> usize {
    snapshot(dir).map(|mut files| cleanup_snapshot_conflicts(dir, &mut files)).unwrap_or(0)
}

fn cleanup_snapshot_orphans(dir: &Path, files: &mut HashMap<String, EntryMeta>) -> usize {
    let orphans: Vec<_> = files.keys().filter(|name| {
        name.strip_suffix("-wal").or_else(|| name.strip_suffix("-shm"))
            .is_some_and(|base| !files.contains_key(base))
    }).cloned().collect();
    let mut removed = 0;
    for name in orphans {
        if fs::remove_file(dir.join(&name)).is_ok() {
            files.remove(&name);
            removed += 1;
        }
    }
    removed
}

/// Removes orphaned SQLite sidecars without probing each parent database.
#[allow(dead_code)]
pub fn cleanup_orphaned_wal_files(dir: &Path) -> usize {
    snapshot(dir).map(|mut files| cleanup_snapshot_orphans(dir, &mut files)).unwrap_or(0)
}

/// Non-destructive merge for conversations, with one directory snapshot per side.
#[allow(dead_code)]
pub fn merge_conversations_dir(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
) -> Result<MergeStats, String> {
    merge_conversations_dir_with_progress(src, dst, cancel, &mut |_, _, _| {})
}

pub fn merge_conversations_dir_with_progress(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<MergeStats, String> {
    check_cancelled(cancel)?;
    fs::create_dir_all(dst).map_err(|e| format!("Failed to create '{}': {e}", dst.display()))?;
    let mut source = snapshot(src)?;
    let mut destination = snapshot(dst)?;
    let mut stats = MergeStats::default();
    stats.conflicts_resolved = cleanup_snapshot_conflicts(src, &mut source)
        + cleanup_snapshot_conflicts(dst, &mut destination);
    stats.orphans_removed = cleanup_snapshot_orphans(src, &mut source)
        + cleanup_snapshot_orphans(dst, &mut destination);
    let mut candidates: Vec<_> = source.keys().filter(|name| {
        let lower = name.to_ascii_lowercase();
        !lower.ends_with("-wal") && !lower.ends_with("-shm") && !is_excluded_file(name)
            && canonical_name_if_conflict(name).is_none()
    }).cloned().collect();
    candidates.sort();
    let total = candidates.len();
    let src_local = is_local_ssd_path(src);
    let dst_local = is_local_ssd_path(dst);
    for (index, name) in candidates.iter().enumerate() {
        check_cancelled(cancel)?;
        let result = (|| -> Result<(), String> {
            let src_path = src.join(name);
            let dst_path = dst.join(name);
            let meta = source[name];
            let mut existing = destination.get(name).copied();
            if name.to_ascii_lowercase().ends_with(".db") {
                let src_wal = active_wal(&source, name);
                let dst_wal = active_wal(&destination, name);
                if existing.is_some_and(|old| unchanged(meta, old)) && !src_wal && !dst_wal {
                    stats.kept_existing += 1;
                    return Ok(());
                }
                // A local destination is checked before keeping it: corrupt newer files
                // must not prevent recovery from a valid source. Never inspect a Drive DB.
                if existing.is_some() && dst_local && dst_wal {
                    if !checkpoint_sqlite_file(&dst_path) {
                        return Err(format!("Failed to checkpoint '{}'.", dst_path.display()));
                    }
                    // Pending local writes can change both size and mtime after the
                    // snapshot. Refresh only this checkpointed local file.
                    let refreshed = fs::metadata(&dst_path).map_err(|e| {
                        format!("Failed to read checkpointed '{}': {e}", dst_path.display())
                    })?;
                    existing = Some(EntryMeta {
                        len: refreshed.len(),
                        modified: refreshed.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    });
                }
                let dst_valid = existing.is_some() && (!dst_local || sqlite_quick_check(&dst_path));
                if dst_valid && !src_wal && existing.is_some_and(|old| !newer_or_better(meta, old)) {
                    stats.kept_existing += 1;
                    return Ok(());
                }
                let staged = if !src_local {
                    let tmp = StagedSqlite::new(if dst_local { Some(dst_path.with_extension("sync_tmp")) } else { None })?;
                    tmp.copy_from(&src_path, Some(snapshot_sidecars(&source, name)))?;
                    Some(tmp)
                } else { None };
                let candidate = staged.as_ref().map_or(src_path.as_path(), |tmp| tmp.path.as_path());
                if (src_wal && !checkpoint_sqlite_file(candidate)) || !sqlite_quick_check(candidate) {
                    return Ok(());
                }
                let effective = if src_wal {
                    // A checkpoint can grow the main DB. Its WAL timestamp describes the
                    // pending content without treating the scratch file's creation as an edit.
                    EntryMeta { len: file_size(candidate), modified: meta.modified.max(
                        source.get(&format!("{name}-wal")).map_or(meta.modified, |wal| wal.modified)) }
                } else { meta };
                if !dst_valid || existing.is_none_or(|old| newer_or_better(effective, old)) {
                    check_cancelled(cancel)?;
                    if let Some(tmp) = &staged {
                        if dst_local {
                            remove_sqlite_sidecars(&tmp.path);
                            finalize_atomic(&tmp.path, &dst_path)?;
                            preserve_mtime(&dst_path, meta.modified);
                        } else {
                            copy_file_atomic_with_mtime(candidate, &dst_path, meta.modified)?;
                        }
                    } else {
                        // Checkpointing may have updated the local source's mtime.
                        let modified = if src_wal { file_mtime(candidate) } else { meta.modified };
                        copy_file_atomic_with_mtime(candidate, &dst_path, modified)?;
                    }
                    remove_sqlite_sidecars(&dst_path);
                    if existing.is_some() { stats.updated += 1; } else { stats.copied += 1; }
                } else { stats.kept_existing += 1; }
            } else if existing.is_none_or(|old| newer_or_better(meta, old)) {
                copy_file_atomic_with_mtime(&src_path, &dst_path, meta.modified)?;
                if existing.is_some() { stats.updated += 1; } else { stats.copied += 1; }
            } else { stats.kept_existing += 1; }
            Ok(())
        })();
        on_progress(index + 1, total, name);
        result?;
    }
    Ok(stats)
}

/// Newest-wins project JSON merge; destination-only projects are retained.
pub fn merge_projects_dir(src: &Path, dst: &Path, cancel: &AtomicBool) -> Result<MergeStats, String> {
    check_cancelled(cancel)?;
    fs::create_dir_all(dst).map_err(|e| format!("Failed to create '{}': {e}", dst.display()))?;
    let mut source = snapshot(src)?;
    let mut destination = snapshot(dst)?;
    source.retain(|name, _| name.to_ascii_lowercase().ends_with(".json"));
    destination.retain(|name, _| name.to_ascii_lowercase().ends_with(".json"));
    let mut stats = MergeStats::default();
    stats.conflicts_resolved = cleanup_snapshot_conflicts(src, &mut source)
        + cleanup_snapshot_conflicts(dst, &mut destination);
    for (name, meta) in &source {
        check_cancelled(cancel)?;
        if !name.to_ascii_lowercase().ends_with(".json") || canonical_name_if_conflict(name).is_some() {
            continue;
        }
        let existing = destination.get(name).copied();
        if existing.is_none_or(|old| meta.modified > old.modified) {
            copy_file_atomic_with_mtime(&src.join(name), &dst.join(name), meta.modified)?;
            if existing.is_some() { stats.updated += 1; } else { stats.copied += 1; }
        } else { stats.kept_existing += 1; }
    }
    Ok(stats)
}

fn project_order(value: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    match value {
        serde_json::Value::Array(items) => Some(items.clone()),
        serde_json::Value::String(encoded) => serde_json::from_str::<Vec<serde_json::Value>>(encoded).ok(),
        _ => None,
    }
}

/// Merge project/sidebar preferences while preserving machine-specific destination state.
pub fn merge_app_storage_json(src: &Path, dst: &Path, cancel: &AtomicBool) -> Result<MergeStats, String> {
    check_cancelled(cancel)?;
    let src_bytes = fs::read(src).map_err(|e| format!("Failed to read '{}': {e}", src.display()))?;
    let mut stats = MergeStats::default();
    let local = fs::read(dst).ok().and_then(|bytes| {
        serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes).ok()
    });
    let Some(mut local) = local else {
        copy_file_atomic(src, dst)?;
        stats.copied = 1;
        return Ok(stats);
    };
    let remote: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&src_bytes)
        .map_err(|e| format!("Invalid app storage '{}': {e}", src.display()))?;
    let src_newer = file_mtime(src) > file_mtime(dst);
    let mut changed = false;
    if let Some(remote_order) = remote.get("projectsOrder") {
        if let Some(other) = project_order(remote_order) {
            let original = local.get("projectsOrder").unwrap_or(remote_order);
            let mut merged = local.get("projectsOrder").and_then(project_order).unwrap_or_default();
            for id in other {
                if !merged.contains(&id) { merged.push(id); }
            }
            let value = if original.is_string() {
                serde_json::Value::String(serde_json::to_string(&merged).map_err(|e| e.to_string())?)
            } else { serde_json::Value::Array(merged) };
            // Avoid reformatting an unchanged JSON-encoded array.
            if local.get("projectsOrder").and_then(project_order) != project_order(&value) {
                local.insert("projectsOrder".into(), value);
                changed = true;
            }
        }
    }
    for key in ["projectsGroupBy", "lastCreatedProjectId", "new-convo-last-selected-project",
        "sidebar_collapsed_sections", "sidebar_collapsed_section_headers", "sidebar_section_display"] {
        if let Some(value) = remote.get(key) {
            if (src_newer || !local.contains_key(key)) && local.get(key) != Some(value) {
                local.insert(key.to_owned(), value.clone());
                changed = true;
            }
        }
    }
    if changed {
        check_cancelled(cancel)?;
        let bytes = serde_json::to_vec_pretty(&local).map_err(|e| e.to_string())?;
        let tmp = dst.with_extension("sync_tmp");
        fs::write(&tmp, bytes).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Failed to write '{}': {e}", tmp.display())
        })?;
        finalize_atomic(&tmp, dst)?;
        stats.updated = 1;
    } else { stats.kept_existing = 1; }
    Ok(stats)
}
/// True row-level SQLite merge for `conversation_summaries.db`.
/// Merges `conversation_summaries` by `conversation_id` (keeping the row with the newer
/// `last_modified_time` or higher `step_count`) and `conversation_parents` by `conversation_id`,
/// so chats from both PC and Laptop always appear together without overwriting each other.
pub fn merge_conversation_summaries_db(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
) -> Result<MergeStats, String> {
    check_cancelled(cancel)?;
    let mut stats = MergeStats::default();

    // Never ATTACH a Drive/FUSE source: SQLite may acquire locks even for a read.
    let remote = StagedSqlite::new(None)?;
    remote.copy_from(src, None)?;
    if !checkpoint_sqlite_file(&remote.path) || !sqlite_quick_check(&remote.path) {
        return Err(format!(
            "Source Chat Index DB '{}' failed integrity check.",
            src.display()
        ));
    }

    // The destination may also be Drive on Push. Merge into a local copy in that case.
    let destination = if dst.is_file() && !is_local_ssd_path(dst) {
        let tmp = StagedSqlite::new(None)?;
        tmp.copy_from(dst, None)?;
        Some(tmp)
    } else { None };
    let local_dst = destination.as_ref().map_or(dst, |tmp| tmp.path.as_path());
    if !dst.is_file() || !sqlite_quick_check(local_dst) {
        check_cancelled(cancel)?;
        copy_file_atomic_with_mtime(&remote.path, dst, file_mtime(src))?;
        remove_sqlite_sidecars(dst);
        stats.copied = 1;
        return Ok(stats);
    }

    if !checkpoint_sqlite_file(local_dst) {
        return Err(format!("Failed to checkpoint '{}'.", dst.display()));
    }

    let conn = Connection::open_with_flags(
        local_dst,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed to open '{}': {e}", dst.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(3000));

    let src_str = remote.path.to_string_lossy().replace('\'', "''");
    conn.execute_batch(&format!("ATTACH DATABASE '{src_str}' AS remote_sync;"))
        .map_err(|e| format!("Failed to attach '{}': {e}", src.display()))?;

    // Discover shared columns in `conversation_summaries` so schema upgrades remain compatible.
    let main_cols = table_columns(&conn, "main", "conversation_summaries");
    let remote_cols = table_columns(&conn, "remote_sync", "conversation_summaries");
    let remote_set: HashSet<&str> = remote_cols.iter().map(|s| s.as_str()).collect();
    let shared_cols: Vec<String> = main_cols
        .into_iter()
        .filter(|c| remote_set.contains(c.as_str()))
        .collect();

    if shared_cols.iter().any(|c| c == "conversation_id") {
        let col_list = shared_cols
            .iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let r_col_list = shared_cols
            .iter()
            .map(|c| {
                if c == "project_id" || c == "group_id" {
                    format!("CASE WHEN r.`{c}` != '' THEN r.`{c}` ELSE COALESCE(m.`{c}`, '') END")
                } else { format!("r.`{c}`") }
            })
            .collect::<Vec<_>>()
            .join(", ");

        let has_mtime = shared_cols.iter().any(|c| c == "last_modified_time");
        let has_steps = shared_cols.iter().any(|c| c == "step_count");

        let mut conditions = vec!["m.conversation_id IS NULL".to_owned()];
        if has_mtime {
            conditions.push("r.last_modified_time > m.last_modified_time".to_owned());
        }
        if has_steps {
            conditions.push(if has_mtime {
                "(r.last_modified_time = m.last_modified_time AND r.step_count > m.step_count)"
            } else { "r.step_count > m.step_count" }.to_owned());
        }
        for column in ["project_id", "group_id"] {
            if shared_cols.iter().any(|c| c == column) {
                conditions.push(format!("(COALESCE(m.`{column}`, '') = '' AND r.`{column}` != '')"));
            }
        }
        let sql = format!(
            "INSERT OR REPLACE INTO main.conversation_summaries ({col_list}) \
             SELECT {r_col_list} FROM remote_sync.conversation_summaries r \
             LEFT JOIN main.conversation_summaries m ON m.conversation_id = r.conversation_id \
             WHERE {};", conditions.join(" OR "));

        check_cancelled(cancel)?;
        let merged = conn
            .execute(&sql, [])
            .map_err(|e| format!("Failed merging conversation_summaries rows: {e}"))?;
        stats.rows_merged += merged;
    }

    // Merge conversation_parents (subagent links) if present in both DBs
    let main_parents = table_columns(&conn, "main", "conversation_parents");
    let remote_parents = table_columns(&conn, "remote_sync", "conversation_parents");
    if !main_parents.is_empty() && !remote_parents.is_empty() {
        let _ = conn.execute(
            "INSERT OR IGNORE INTO main.conversation_parents (conversation_id, parent_id) \
             SELECT conversation_id, parent_id FROM remote_sync.conversation_parents;",
            [],
        );
    }

    let _ = conn.execute_batch("DETACH DATABASE remote_sync;");
    drop(conn);
    if !checkpoint_sqlite_file(local_dst) {
        return Err(format!("Failed to checkpoint merged '{}'.", dst.display()));
    }
    if destination.is_some() {
        check_cancelled(cancel)?;
        copy_file_atomic(local_dst, dst)?;
    }
    remove_sqlite_sidecars(dst);
    stats.updated = 1;
    Ok(stats)
}

fn table_columns(conn: &Connection, schema: &str, table: &str) -> Vec<String> {
    let sql = format!("PRAGMA {schema}.table_info(`{table}`);");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

/// Safe newest-wins copy for non-SQLite single files (e.g. `agyhub_summaries_proto.pb`, `antigravity_state.pbtxt`).
pub fn merge_single_file(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
) -> Result<MergeStats, String> {
    check_cancelled(cancel)?;
    let mut stats = MergeStats::default();
    if !dst.is_file() {
        copy_file_atomic(src, dst)?;
        stats.copied = 1;
    } else if is_newer_or_better(src, dst) {
        copy_file_atomic(src, dst)?;
        stats.updated = 1;
    } else {
        stats.kept_existing = 1;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "antigravity_sync_merge_{label}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn create_test_summary_db(path: &Path, rows: &[(&str, &str, i64, &str)]) {
        let conn = Connection::open(path).expect("open test db");
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE conversation_summaries (
                 conversation_id TEXT PRIMARY KEY,
                 title TEXT NOT NULL DEFAULT '',
                 step_count INTEGER NOT NULL DEFAULT 0,
                 last_modified_time TEXT NOT NULL
             );
             CREATE TABLE conversation_parents (
                 conversation_id TEXT PRIMARY KEY,
                 parent_id TEXT NOT NULL
             ) WITHOUT ROWID;",
        )
        .expect("create schema");
        for (id, title, steps, mtime) in rows {
            conn.execute(
                "INSERT INTO conversation_summaries (conversation_id, title, step_count, last_modified_time) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![id, title, steps, mtime],
            )
            .expect("insert row");
        }
    }

    fn set_test_mtime(path: &Path, seconds: u64) {
        fs::File::options().write(true).open(path).unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
    }

    #[test]
    fn merge_conversations_progress_idle_wal_and_mtime_preservation() {
        let root = unique_temp_dir("progress");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        // Intentionally invalid SQLite: a quick_check would fail, so only the
        // metadata fast path can count this database as kept.
        fs::write(src.join("a.db"), b"unchanged").unwrap();
        fs::write(dst.join("a.db"), b"unchanged").unwrap();
        fs::write(src.join("a.db-wal"), [0u8; 32]).unwrap();
        fs::write(dst.join("a.db-wal"), []).unwrap();
        fs::write(src.join("b.pb"), b"new conversation").unwrap();
        fs::write(src.join("ignored.log"), b"skip").unwrap();
        fs::create_dir(src.join("subdir")).unwrap();
        for path in [src.join("a.db"), dst.join("a.db"), src.join("b.pb")] {
            set_test_mtime(&path, 1_700_000_000);
        }
        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let stats = merge_conversations_dir_with_progress(&src, &dst, &cancel, &mut |done, total, name| {
            progress.push((done, total, name.to_owned()));
        }).unwrap();
        assert_eq!(progress, vec![(1, 2, "a.db".into()), (2, 2, "b.pb".into())]);
        assert_eq!(stats.kept_existing, 1);
        assert_eq!(stats.copied, 1);
        assert_eq!(file_mtime(&src.join("b.pb")), file_mtime(&dst.join("b.pb")));
        let second = merge_conversations_dir(&src, &dst, &cancel).unwrap();
        assert_eq!(second.kept_existing, 2);
        assert_eq!(second.updated, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_conversations_database_copy_preserves_mtime_and_recovers_corruption() {
        let root = unique_temp_dir("db_copy");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        create_test_summary_db(&src.join("chat.db"), &[("chat", "valid", 1, "2026")]);
        set_test_mtime(&src.join("chat.db"), 1_700_000_000);
        fs::write(dst.join("chat.db"), b"corrupt but newer").unwrap();
        let cancel = AtomicBool::new(false);
        let stats = merge_conversations_dir(&src, &dst, &cancel).unwrap();
        assert_eq!(stats.updated, 1);
        assert!(sqlite_quick_check(&dst.join("chat.db")));
        assert_eq!(file_mtime(&src.join("chat.db")), file_mtime(&dst.join("chat.db")));
        assert_eq!(merge_conversations_dir(&src, &dst, &cancel).unwrap().kept_existing, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_conversations_stages_remote_wal_with_correct_sidecar_names() {
        let root = unique_temp_dir("pull_wal");
        let src = root.join("Google Drive");
        let dst = root.join("local");
        fs::create_dir_all(&src).unwrap();
        let db = src.join("chat.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE messages (text TEXT); INSERT INTO messages VALUES ('pending WAL');").unwrap();
        assert!(file_size(&sidecar(&db, "-wal")) > 32);
        assert!(!is_local_ssd_path(&db));
        let source_size = file_size(&db);
        let source_wal_size = file_size(&sidecar(&db, "-wal"));
        let cancel = AtomicBool::new(false);
        assert_eq!(merge_conversations_dir(&src, &dst, &cancel).unwrap().copied, 1);
        let local = Connection::open(dst.join("chat.db")).unwrap();
        assert_eq!(local.query_row("SELECT text FROM messages", [], |r| r.get::<_, String>(0)).unwrap(), "pending WAL");
        drop(local);
        assert_eq!(file_size(&db), source_size, "remote source must not be checkpointed");
        assert_eq!(file_size(&sidecar(&db, "-wal")), source_wal_size);
        assert!(!dst.join("chat.sync_tmp").exists());
        assert!(!dst.join("chat.sync_tmp-wal").exists());
        assert!(!dst.join("chat.sync_tmp-shm").exists());
        assert!(!dst.join("chat.db-wal").exists());
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_conversations_push_checkpoints_only_local_source() {
        let root = unique_temp_dir("push_wal");
        let src = root.join("local");
        let dst = root.join("Google Drive");
        fs::create_dir_all(&src).unwrap();
        let conn = Connection::open(src.join("chat.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE messages (text TEXT); INSERT INTO messages VALUES ('pushed');").unwrap();
        let stats = merge_conversations_dir(&src, &dst, &AtomicBool::new(false)).unwrap();
        assert_eq!(stats.copied, 1);
        assert_eq!(file_size(&src.join("chat.db-wal")), 0);
        assert_eq!(file_mtime(&src.join("chat.db")), file_mtime(&dst.join("chat.db")));
        let staged = StagedSqlite::new(None).unwrap();
        staged.copy_from(&dst.join("chat.db"), None).unwrap();
        assert!(sqlite_quick_check(&staged.path));
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_conversations_keeps_newer_destination_wal_content() {
        let root = unique_temp_dir("destination_wal");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        create_test_summary_db(&src.join("chat.db"), &[("chat", "remote", 1, "2026")]);
        create_test_summary_db(&dst.join("chat.db"), &[("chat", "local", 1, "2026")]);
        // Make the stale source larger so it would win a comparison against
        // the destination's pre-checkpoint metadata within the mtime tolerance.
        Connection::open(src.join("chat.db")).unwrap()
            .execute_batch("CREATE TABLE padding (value TEXT); INSERT INTO padding VALUES (zeroblob(32768));").unwrap();
        set_test_mtime(&src.join("chat.db"), 1_700_000_000);
        set_test_mtime(&dst.join("chat.db"), 1_700_000_000);
        let conn = Connection::open(dst.join("chat.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            UPDATE conversation_summaries SET title='pending local edit';").unwrap();
        let stats = merge_conversations_dir(&src, &dst, &AtomicBool::new(false)).unwrap();
        assert_eq!(stats.kept_existing, 1);
        assert_eq!(stats.updated, 0);
        assert_eq!(conn.query_row("SELECT title FROM conversation_summaries", [], |r| r.get::<_, String>(0)).unwrap(), "pending local edit");
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staged_sqlite_cleans_database_and_sidecars_on_error() {
        let root = unique_temp_dir("staging_cleanup");
        let src = root.join("source.db");
        fs::write(&src, b"database").unwrap();
        let staged = StagedSqlite::new(None).unwrap();
        let path = staged.path.clone();
        let directory = staged.directory.clone().unwrap();
        // The requested WAL is absent: copy_from must fail after creating the main scratch file.
        assert!(staged.copy_from(&src, Some([true, false])).is_err());
        fs::write(sidecar(&path, "-wal"), b"wal").unwrap();
        fs::write(sidecar(&path, "-shm"), b"shm").unwrap();
        drop(staged);
        assert!(!path.exists());
        assert!(!sidecar(&path, "-wal").exists());
        assert!(!sidecar(&path, "-shm").exists());
        assert!(!directory.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_projects_keeps_destination_only_and_newer_projects() {
        let root = unique_temp_dir("projects");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        for (dir, name, text, time) in [
            (&src, "shared.json", "old", 1_700_000_000),
            (&src, "shared (1).json", "new", 1_700_000_010),
            (&dst, "shared.json", "older", 1_700_000_000),
            (&src, "local-newer.json", "remote", 1_700_000_000),
            (&dst, "local-newer.json", "local", 1_700_000_010),
            (&src, "remote-only.json", "remote-only", 1_700_000_000),
            (&dst, "local-only.json", "local-only", 1_700_000_000),
            (&src, "ignored.txt", "ignore", 1_700_000_000),
        ] {
            fs::write(dir.join(name), text).unwrap();
            set_test_mtime(&dir.join(name), time);
        }
        let stats = merge_projects_dir(&src, &dst, &AtomicBool::new(false)).unwrap();
        assert_eq!(stats.conflicts_resolved, 1);
        assert_eq!((stats.copied, stats.updated, stats.kept_existing), (1, 1, 1));
        assert_eq!(fs::read_to_string(dst.join("shared.json")).unwrap(), "new");
        assert_eq!(fs::read_to_string(dst.join("local-newer.json")).unwrap(), "local");
        assert!(dst.join("local-only.json").exists());
        assert!(!dst.join("ignored.txt").exists());
        assert!(!src.join("shared (1).json").exists());
        assert_eq!(file_mtime(&src.join("shared.json")), file_mtime(&dst.join("shared.json")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_app_storage_unions_both_order_representations_and_preserves_local_keys() {
        for encoded in [false, true] {
            let root = unique_temp_dir("storage");
            let src = root.join("src.json");
            let dst = root.join("dst.json");
            let order = serde_json::json!(["local", "shared"]);
            let local_order = if encoded { serde_json::json!(order.to_string()) } else { order };
            // Mix representations across machines, retaining the destination's representation.
            let remote_order = serde_json::json!(["shared", "remote"]);
            let remote_order = if encoded { remote_order } else { serde_json::json!(remote_order.to_string()) };
            fs::write(&dst, serde_json::json!({"projectsOrder": local_order, "window": {"x": 42},
                "loginToken": "local-token", "projectsGroupBy": "old", "sidebar_section_display": "old"}).to_string()).unwrap();
            fs::write(&src, serde_json::json!({"projectsOrder": remote_order, "window": {"x": 999},
                "loginToken": "remote-token", "projectsGroupBy": "folder", "sidebar_section_display": "new",
                "lastCreatedProjectId": "remote", "remoteMachineKey": true}).to_string()).unwrap();
            set_test_mtime(&dst, 1_700_000_000);
            set_test_mtime(&src, 1_700_000_010);
            let cancel = AtomicBool::new(false);
            assert_eq!(merge_app_storage_json(&src, &dst, &cancel).unwrap().updated, 1);
            let merged: serde_json::Value = serde_json::from_slice(&fs::read(&dst).unwrap()).unwrap();
            assert_eq!(project_order(&merged["projectsOrder"]).unwrap(), serde_json::json!(["local", "shared", "remote"]).as_array().unwrap().clone());
            assert_eq!(merged["projectsOrder"].is_string(), encoded);
            assert_eq!(merged["window"]["x"], 42);
            assert_eq!(merged["loginToken"], "local-token");
            assert_eq!(merged["projectsGroupBy"], "folder");
            assert_eq!(merged["sidebar_section_display"], "new");
            assert_eq!(merged["lastCreatedProjectId"], "remote");
            assert!(merged.get("remoteMachineKey").is_none());
            assert_eq!(merge_app_storage_json(&src, &dst, &cancel).unwrap().kept_existing, 1);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn merge_app_storage_older_source_fills_missing_keys_and_invalid_destination_is_copied() {
        let root = unique_temp_dir("storage_recovery");
        let src = root.join("src.json");
        let dst = root.join("dst.json");
        fs::write(&src, r#"{"projectsGroupBy":"remote","sidebar_collapsed_sections":["a"]}"#).unwrap();
        set_test_mtime(&src, 1_700_000_000);
        let cancel = AtomicBool::new(false);
        assert_eq!(merge_app_storage_json(&src, &dst, &cancel).unwrap().copied, 1);
        assert_eq!(file_mtime(&src), file_mtime(&dst));
        fs::write(&dst, "invalid JSON").unwrap();
        assert_eq!(merge_app_storage_json(&src, &dst, &cancel).unwrap().copied, 1);
        assert_eq!(fs::read(&src).unwrap(), fs::read(&dst).unwrap());
        fs::write(&dst, r#"{"projectsGroupBy":"local","window":1}"#).unwrap();
        let stats = merge_app_storage_json(&src, &dst, &cancel).unwrap();
        assert_eq!(stats.updated, 1);
        let merged: serde_json::Value = serde_json::from_slice(&fs::read(&dst).unwrap()).unwrap();
        assert_eq!(merged["projectsGroupBy"], "local");
        assert_eq!(merged["sidebar_collapsed_sections"], serde_json::json!(["a"]));
        assert_eq!(merged["window"], 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_summaries_preserves_and_backfills_project_and_group_ids() {
        let root = unique_temp_dir("summary_projects");
        let src = root.join("remote.db");
        let dst = root.join("local.db");
        let rows = [("preserve-project", "title", 1, "2026"), ("preserve-group", "title", 1, "2026"),
            ("backfill-project", "title", 1, "2026"), ("backfill-group", "title", 1, "2026")];
        create_test_summary_db(&src, &rows);
        create_test_summary_db(&dst, &rows);
        for path in [&src, &dst] {
            Connection::open(path).unwrap().execute_batch("ALTER TABLE conversation_summaries ADD COLUMN project_id TEXT NOT NULL DEFAULT '';
                ALTER TABLE conversation_summaries ADD COLUMN group_id TEXT NOT NULL DEFAULT '';").unwrap();
        }
        Connection::open(&dst).unwrap().execute_batch("UPDATE conversation_summaries SET project_id='local-project' WHERE conversation_id='preserve-project';
            UPDATE conversation_summaries SET group_id='local-group' WHERE conversation_id='preserve-group';").unwrap();
        Connection::open(&src).unwrap().execute_batch("UPDATE conversation_summaries SET step_count=2 WHERE conversation_id LIKE 'preserve-%';
            UPDATE conversation_summaries SET project_id='remote-project' WHERE conversation_id='backfill-project';
            UPDATE conversation_summaries SET group_id='remote-group' WHERE conversation_id='backfill-group';").unwrap();
        let stats = merge_conversation_summaries_db(&src, &dst, &AtomicBool::new(false)).unwrap();
        assert_eq!(stats.rows_merged, 4);
        let conn = Connection::open(&dst).unwrap();
        for (id, project, group) in [("preserve-project", "local-project", ""), ("preserve-group", "", "local-group"),
            ("backfill-project", "remote-project", ""), ("backfill-group", "", "remote-group")] {
            let actual: (String, String) = conn.query_row("SELECT project_id, group_id FROM conversation_summaries WHERE conversation_id=?1",
                [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            assert_eq!(actual, (project.to_owned(), group.to_owned()));
        }
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_summaries_stages_live_source_wal_without_checkpointing_source() {
        let root = unique_temp_dir("summary_wal");
        let src = root.join("remote.db");
        let dst = root.join("local.db");
        create_test_summary_db(&src, &[]);
        create_test_summary_db(&dst, &[]);
        let conn = Connection::open(&src).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            INSERT INTO conversation_summaries VALUES ('wal-only', 'pending', 3, '2026');").unwrap();
        let wal_len = file_size(&sidecar(&src, "-wal"));
        assert!(wal_len > 32);
        let stats = merge_conversation_summaries_db(&src, &dst, &AtomicBool::new(false)).unwrap();
        assert_eq!(stats.rows_merged, 1);
        assert_eq!(file_size(&sidecar(&src, "-wal")), wal_len);
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_summaries_stages_remote_destination_on_push() {
        let root = unique_temp_dir("summary_push");
        let src = root.join("local.db");
        let remote_dir = root.join("Google Drive");
        fs::create_dir_all(&remote_dir).unwrap();
        let dst = remote_dir.join("remote.db");
        create_test_summary_db(&src, &[("local-only", "local", 1, "2026")]);
        create_test_summary_db(&dst, &[("remote-only", "remote", 1, "2026")]);
        let stats = merge_conversation_summaries_db(&src, &dst, &AtomicBool::new(false)).unwrap();
        assert_eq!(stats.rows_merged, 1);
        let staged = StagedSqlite::new(None).unwrap();
        staged.copy_from(&dst, None).unwrap();
        let conn = Connection::open(&staged.path).unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM conversation_summaries", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        drop(conn);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn canonical_name_detects_google_drive_conflicts() {
        assert_eq!(
            canonical_name_if_conflict("agyhub_summaries_proto (1).pb"),
            Some("agyhub_summaries_proto.pb".to_string())
        );
        assert_eq!(
            canonical_name_if_conflict("abc-123 (2).db"),
            Some("abc-123.db".to_string())
        );
        assert_eq!(canonical_name_if_conflict("normal.db"), None);
        assert_eq!(canonical_name_if_conflict("file (draft).txt"), None);
    }

    #[test]
    fn merge_conversations_keeps_both_machines_chats_and_cleans_orphans() {
        let root = unique_temp_dir("conv");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        create_test_summary_db(&src.join("laptop-chat.db"), &[("1", "Laptop", 5, "2026-11-27 14:00:00")]);
        create_test_summary_db(&dst.join("pc-chat.db"), &[("2", "PC", 8, "2026-11-27 14:05:00")]);
        // Orphan WAL on dst without matching .db
        fs::write(dst.join("deleted-chat.db-wal"), b"orphan").unwrap();

        let cancel = AtomicBool::new(false);
        let stats = merge_conversations_dir(&src, &dst, &cancel).expect("merge ok");

        assert!(dst.join("laptop-chat.db").is_file());
        assert!(dst.join("pc-chat.db").is_file(), "PC chat must never be deleted!");
        assert!(!dst.join("deleted-chat.db-wal").exists(), "Orphan WAL must be removed");
        assert_eq!(stats.copied, 1);
        assert_eq!(stats.orphans_removed, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_conversation_summaries_preserves_all_chats_and_picks_newer_row() {
        let root = unique_temp_dir("summaries");
        let src = root.join("remote.db");
        let dst = root.join("local.db");

        create_test_summary_db(
            &dst,
            &[
                ("pc-only", "PC Chat", 10, "2026-11-27 13:00:00"),
                ("shared", "Shared Old", 3, "2026-11-27 12:00:00"),
            ],
        );
        create_test_summary_db(
            &src,
            &[
                ("laptop-only", "Laptop Chat", 4, "2026-11-27 14:00:00"),
                ("shared", "Shared Newer", 9, "2026-11-27 14:30:00"),
            ],
        );

        let cancel = AtomicBool::new(false);
        let stats = merge_conversation_summaries_db(&src, &dst, &cancel).expect("row merge ok");
        assert_eq!(stats.rows_merged, 2);

        let conn = Connection::open(&dst).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM conversation_summaries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3, "All 3 chats (PC + Laptop + Shared) must exist");

        let shared_title: String = conn
            .query_row(
                "SELECT title FROM conversation_summaries WHERE conversation_id = 'shared'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(shared_title, "Shared Newer");

        let _ = fs::remove_dir_all(&root);
    }
}
