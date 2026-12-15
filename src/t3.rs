use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection};
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Result summary for a T3 Code project import run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct T3ImportSummary {
    pub imported: usize,
    pub skipped: usize,
}

/// Imports all project directories from `~/.gemini/antigravity/scratch`
/// into T3 Code's `statev2.sqlite` (both `orchestration_events` and `projection_projects`).
/// Strictly non-destructive and idempotent: never overwrites, modifies, or duplicates existing projects.
pub fn import_scratch_projects_to_t3() -> Result<String, String> {
    let home = dirs::home_dir().ok_or_else(|| "Could not resolve user home directory.".to_string())?;
    let scratch_dir = home.join(".gemini").join("antigravity").join("scratch");
    if !scratch_dir.is_dir() {
        return Err(format!("Scratch directory not found: {}", scratch_dir.display()));
    }

    let db_path: PathBuf = home.join(".t3").join("userdata").join("statev2.sqlite");
    if !db_path.is_file() {
        return Err(format!(
            "T3 Code database not found at {}. Launch T3 Code once first.",
            db_path.display()
        ));
    }

    let summary = import_projects_from_dir(&scratch_dir, &db_path)?;
    Ok(format!(
        "T3 Sync: {} new project(s) imported, {} already in T3 Code. Reload/restart T3 Code if open.",
        summary.imported, summary.skipped
    ))
}

/// Silently runs T3 Code project import if both `~/.gemini/antigravity/scratch`
/// and `~/.t3/userdata/statev2.sqlite` exist. Returns `Some(log_message)` only
/// when at least one new project was imported or an error occurred.
pub fn auto_import_if_t3_installed() -> Option<String> {
    let home = dirs::home_dir()?;
    let scratch_dir = home.join(".gemini").join("antigravity").join("scratch");
    let db_path = home.join(".t3").join("userdata").join("statev2.sqlite");
    if !scratch_dir.is_dir() || !db_path.is_file() {
        return None;
    }

    match import_projects_from_dir(&scratch_dir, &db_path) {
        Ok(summary) if summary.imported > 0 => Some(format!(
            "T3 Sync (auto): {} new project(s) imported ({} already present).",
            summary.imported, summary.skipped
        )),
        Ok(_) => None,
        Err(err) => Some(format!("T3 Sync (auto) warning: {err}")),
    }
}

/// Core event-sourced importer: appends a `project.created` event to
/// `orchestration_events` and inserts into `projection_projects` in one transaction.
/// Never modifies or deletes existing rows; skips any folder already present (case-insensitive,
/// slash-normalized, canonicalized path comparison).
pub fn import_projects_from_dir(scratch_dir: &Path, db_path: &Path) -> Result<T3ImportSummary, String> {
    let mut conn =
        Connection::open(db_path).map_err(|e| format!("Failed to open T3 Code DB: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Failed to set SQLite busy timeout: {e}"))?;

    let mut existing_roots = HashSet::new();
    let mut existing_ids = HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT project_id, workspace_root, deleted_at FROM projection_projects")
            .map_err(|e| format!("Failed to query projection_projects: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(|e| format!("Failed to read projection_projects: {e}"))?;
        for r in rows.flatten() {
            let (project_id, root, deleted_at) = r;
            existing_ids.insert(project_id);
            if deleted_at.is_none() {
                existing_roots.insert(normalize_path_key(&root));
                if let Ok(canon) = fs::canonicalize(&root) {
                    existing_roots.insert(normalize_path_key(&canon.to_string_lossy()));
                }
            }
        }
    }
    {
        let mut stmt = conn
            .prepare("SELECT DISTINCT stream_id FROM orchestration_events WHERE aggregate_kind = 'project'")
            .map_err(|e| format!("Failed to query orchestration_events: {e}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("Failed to read orchestration_events: {e}"))?;
        for r in rows.flatten() {
            existing_ids.insert(r);
        }
    }

    let entries = fs::read_dir(scratch_dir)
        .map_err(|e| format!("Failed to read {}: {e}", scratch_dir.display()))?;

    let mut dirs_to_check: Vec<(String, String, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let workspace_root = strip_extended_prefix(&path.to_string_lossy()).replace('/', "\\");
        let canon_key = fs::canonicalize(&path)
            .map(|p| normalize_path_key(&p.to_string_lossy()))
            .unwrap_or_else(|_| normalize_path_key(&workspace_root));
        dirs_to_check.push((name.to_string(), workspace_root, canon_key));
    }
    dirs_to_check.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));

    let now_iso = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let tx = conn
        .transaction()
        .map_err(|e| format!("Failed to start SQLite transaction: {e}"))?;

    let mut imported = 0usize;
    let mut skipped = 0usize;

    for (idx, (name, workspace_root, canon_key)) in dirs_to_check.into_iter().enumerate() {
        let raw_key = normalize_path_key(&workspace_root);
        if existing_roots.contains(&raw_key) || existing_roots.contains(&canon_key) {
            skipped += 1;
            continue;
        }

        let mut suffix = idx;
        let project_id = loop {
            let candidate = format!("proj_{now_nanos:x}_{suffix}");
            if !existing_ids.contains(&candidate) {
                break candidate;
            }
            suffix += 1;
        };
        let event_id = format!("evt_{now_nanos:x}_{suffix}");
        let command_id = format!("cmd_{now_nanos:x}_{suffix}");

        let payload = json!({
            "projectId": project_id,
            "title": name,
            "workspaceRoot": workspace_root,
            "defaultModelSelection": null,
            "faviconPath": null,
            "projectIcon": null,
            "scripts": [],
            "createdAt": now_iso,
            "updatedAt": now_iso,
        });
        let payload_json = payload.to_string();

        tx.execute(
            "INSERT INTO orchestration_events (
                event_id, aggregate_kind, stream_id, stream_version,
                event_type, occurred_at, command_id, causation_event_id,
                correlation_id, actor_kind, payload_json, metadata_json,
                application_event_version
            ) VALUES (
                ?1, 'project', ?2, 1,
                'project.created', ?3, ?4, NULL,
                ?4, 'client', ?5, '{}',
                1
            )",
            params![event_id, project_id, now_iso, command_id, payload_json],
        )
        .map_err(|e| format!("Failed to insert orchestration_events for '{name}': {e}"))?;

        tx.execute(
            "INSERT INTO projection_projects (
                project_id, title, workspace_root, scripts_json,
                created_at, updated_at, deleted_at,
                auto_pull, has_custom_title, tracked_folders_json
            ) VALUES (?1, ?2, ?3, '[]', ?4, ?4, NULL, 0, 0, '[]')",
            params![project_id, name, workspace_root, now_iso],
        )
        .map_err(|e| format!("Failed to insert projection_projects for '{name}': {e}"))?;

        existing_ids.insert(project_id);
        existing_roots.insert(raw_key);
        existing_roots.insert(canon_key);
        imported += 1;
    }

    tx.commit()
        .map_err(|e| format!("Failed to commit T3 Code DB transaction: {e}"))?;

    Ok(T3ImportSummary { imported, skipped })
}

fn strip_extended_prefix(path: &str) -> &str {
    path.strip_prefix(r"\\?\").unwrap_or(path)
}

fn normalize_path_key(path: &str) -> String {
    strip_extended_prefix(path)
        .trim()
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_t3_db(db_path: &Path) {
        let conn = Connection::open(db_path).unwrap();
        conn.execute_batch(
            "
            CREATE TABLE orchestration_events (
                sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT NOT NULL,
                aggregate_kind TEXT NOT NULL,
                stream_id TEXT NOT NULL,
                stream_version INTEGER NOT NULL,
                event_type TEXT NOT NULL,
                occurred_at TEXT NOT NULL,
                command_id TEXT,
                causation_event_id TEXT,
                correlation_id TEXT,
                actor_kind TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                metadata_json TEXT NOT NULL,
                application_event_version INTEGER NOT NULL DEFAULT 1
            );
            CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace_root TEXT NOT NULL,
                scripts_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                deleted_at TEXT,
                default_model_selection_json TEXT,
                default_thread_env_mode TEXT,
                favicon_path TEXT,
                project_icon_json TEXT,
                auto_pull INTEGER NOT NULL DEFAULT 0,
                pinned_at TEXT,
                archived_at TEXT,
                has_custom_title INTEGER NOT NULL DEFAULT 0,
                tracked_folders_json TEXT NOT NULL DEFAULT '[]'
            );
            ",
        )
        .unwrap();
    }

    #[test]
    fn imports_projects_event_sourced_and_non_destructively_across_repeated_runs() {
        let tmp = std::env::temp_dir().join(format!(
            "ag_t3_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let scratch = tmp.join("scratch");
        let alpha_dir = scratch.join("alpha-app");
        let beta_dir = scratch.join("beta-tool");
        fs::create_dir_all(&alpha_dir).unwrap();
        fs::create_dir_all(&beta_dir).unwrap();
        fs::create_dir_all(scratch.join(".hidden")).unwrap();
        fs::write(scratch.join("readme.txt"), b"ignore").unwrap();

        let db_path = tmp.join("statev2.sqlite");
        create_test_t3_db(&db_path);

        // Pre-populate alpha-app with a different slash style, trailing slash, and custom title
        // to prove existing projects are recognized and never modified or duplicated.
        {
            let conn = Connection::open(&db_path).unwrap();
            let alpha_alt = format!("{}/", alpha_dir.to_string_lossy().replace('\\', "/"));
            conn.execute(
                "INSERT INTO projection_projects (
                    project_id, title, workspace_root, scripts_json,
                    created_at, updated_at, deleted_at,
                    auto_pull, has_custom_title, tracked_folders_json
                ) VALUES ('existing_1', 'My Custom Alpha', ?1, '[{\"id\":\"s1\"}]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL, 1, 1, '[]')",
                params![alpha_alt],
            )
            .unwrap();
        }

        // First run: only beta-tool should be imported; alpha-app skipped
        let first = import_projects_from_dir(&scratch, &db_path).unwrap();
        assert_eq!(first, T3ImportSummary { imported: 1, skipped: 1 });

        // Repeated runs: must remain 100% idempotent (0 imported, 2 skipped)
        let second = import_projects_from_dir(&scratch, &db_path).unwrap();
        let third = import_projects_from_dir(&scratch, &db_path).unwrap();
        assert_eq!(second, T3ImportSummary { imported: 0, skipped: 2 });
        assert_eq!(third, T3ImportSummary { imported: 0, skipped: 2 });

        let conn = Connection::open(&db_path).unwrap();
        let proj_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM projection_projects", [], |r| r.get(0))
            .unwrap();
        let evt_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_events WHERE event_type = 'project.created'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let custom_title: String = conn
            .query_row(
                "SELECT title FROM projection_projects WHERE project_id = 'existing_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(proj_count, 2);
        assert_eq!(evt_count, 1);
        assert_eq!(custom_title, "My Custom Alpha");

        let _ = fs::remove_dir_all(&tmp);
    }
}
