use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Imports all project directories from `~/.gemini/antigravity/scratch`
/// into T3 Code's `statev2.sqlite` (`projection_projects`) if not already present.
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

    let conn = Connection::open(&db_path).map_err(|e| format!("Failed to open T3 Code DB: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Failed to set SQLite busy timeout: {e}"))?;

    let mut existing = HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT workspace_root FROM projection_projects WHERE deleted_at IS NULL")
            .map_err(|e| format!("Failed to query projection_projects: {e}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("Failed to read projection_projects: {e}"))?;
        for r in rows {
            if let Ok(root) = r {
                existing.insert(root.replace('/', "\\").to_lowercase());
            }
        }
    }

    let entries = fs::read_dir(&scratch_dir)
        .map_err(|e| format!("Failed to read {}: {e}", scratch_dir.display()))?;

    let now_iso = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    let mut imported = 0usize;
    let mut skipped = 0usize;

    for (idx, entry) in entries.flatten().enumerate() {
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

        let workspace_root = path.to_string_lossy().replace('/', "\\");
        let key = workspace_root.to_lowercase();
        if existing.contains(&key) {
            skipped += 1;
            continue;
        }

        let project_id = format!("proj_{now_ms:x}_{idx}");
        conn.execute(
            "INSERT INTO projection_projects (
                project_id, title, workspace_root, scripts_json,
                created_at, updated_at, deleted_at,
                auto_pull, has_custom_title, tracked_folders_json
            ) VALUES (?1, ?2, ?3, '[]', ?4, ?4, NULL, 0, 0, '[]')",
            params![project_id, name, workspace_root, now_iso],
        )
        .map_err(|e| format!("Failed to insert project '{name}': {e}"))?;

        existing.insert(key);
        imported += 1;
    }

    Ok(format!(
        "T3 Code: {imported} project(s) imported, {skipped} already present. Reload/restart T3 Code if open."
    ))
}
