use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Result summary for a T3 Code project & chat import run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct T3ImportSummary {
    pub projects_imported: usize,
    pub projects_skipped: usize,
    pub threads_imported: usize,
    pub threads_skipped: usize,
}

/// Imports all project directories from `~/.gemini/antigravity/scratch` AND matching
/// Antigravity chat histories from `~/.gemini/antigravity/brain/*/transcript.jsonl`
/// into T3 Code's `statev2.sqlite`.
/// Strictly non-destructive and idempotent: never overwrites, modifies, or duplicates existing data.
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

    let brain_dir = home.join(".gemini").join("antigravity").join("brain");
    let summary = import_all_to_t3(&scratch_dir, Some(&brain_dir), &db_path)?;
    Ok(format!(
        "T3 Sync: {} new project(s) ({} present), {} new chat(s) ({} present). Restart T3 Code if open.",
        summary.projects_imported,
        summary.projects_skipped,
        summary.threads_imported,
        summary.threads_skipped
    ))
}

/// Silently runs T3 Code project & chat import if both `~/.gemini/antigravity/scratch`
/// and `~/.t3/userdata/statev2.sqlite` exist. Returns `Some(log_message)` only
/// when at least one new project or chat was imported or an error occurred.
pub fn auto_import_if_t3_installed() -> Option<String> {
    let home = dirs::home_dir()?;
    let scratch_dir = home.join(".gemini").join("antigravity").join("scratch");
    let db_path = home.join(".t3").join("userdata").join("statev2.sqlite");
    if !scratch_dir.is_dir() || !db_path.is_file() {
        return None;
    }

    let brain_dir = home.join(".gemini").join("antigravity").join("brain");
    match import_all_to_t3(&scratch_dir, Some(&brain_dir), &db_path) {
        Ok(s) if s.projects_imported > 0 || s.threads_imported > 0 => Some(format!(
            "T3 Sync (auto): {} new project(s), {} new chat(s) imported.",
            s.projects_imported, s.threads_imported
        )),
        Ok(_) => None,
        Err(err) => Some(format!("T3 Sync (auto) warning: {err}")),
    }
}

/// Core event-sourced importer for projects and Antigravity chat histories.
/// - Projects: appends `project.created` to `orchestration_events` + inserts into `projection_projects`.
/// - Chats: inserts into `projection_threads` + `projection_thread_messages` so T3 Code's built-in
///   v1→v2 importer automatically promotes, indexes, and makes them searchable on next load.
pub fn import_all_to_t3(
    scratch_dir: &Path,
    brain_dir: Option<&Path>,
    db_path: &Path,
) -> Result<T3ImportSummary, String> {
    let mut conn =
        Connection::open(db_path).map_err(|e| format!("Failed to open T3 Code DB: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Failed to set SQLite busy timeout: {e}"))?;

    // 1. Load existing projects (normalized workspace_root -> project_id) and all known IDs.
    let mut existing_roots: HashMap<String, String> = HashMap::new();
    let mut existing_ids: HashSet<String> = HashSet::new();
    let mut project_name_to_id: HashMap<String, String> = HashMap::new();

    {
        let mut stmt = conn
            .prepare("SELECT project_id, title, workspace_root, deleted_at FROM projection_projects")
            .map_err(|e| format!("Failed to query projection_projects: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(|e| format!("Failed to read projection_projects: {e}"))?;
        for r in rows.flatten() {
            let (project_id, title, root, deleted_at) = r;
            existing_ids.insert(project_id.clone());
            if deleted_at.is_none() {
                existing_roots.insert(normalize_path_key(&root), project_id.clone());
                if let Ok(canon) = fs::canonicalize(&root) {
                    existing_roots.insert(
                        normalize_path_key(&canon.to_string_lossy()),
                        project_id.clone(),
                    );
                }
                if let Some(folder) = Path::new(&root).file_name().and_then(|n| n.to_str()) {
                    project_name_to_id.insert(folder.to_lowercase(), project_id.clone());
                }
                project_name_to_id.insert(title.to_lowercase(), project_id);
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

    // 2. Load existing thread IDs across both v1 and v2 tables so we never duplicate any chat.
    let mut existing_thread_ids: HashSet<String> = HashSet::new();
    for query in [
        "SELECT thread_id FROM projection_threads",
        "SELECT thread_id FROM orchestration_v2_projection_threads",
    ] {
        if let Ok(mut stmt) = conn.prepare(query) {
            if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
                for r in rows.flatten() {
                    existing_thread_ids.insert(r);
                }
            }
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

    let mut projects_imported = 0usize;
    let mut projects_skipped = 0usize;

    for (idx, (name, workspace_root, canon_key)) in dirs_to_check.into_iter().enumerate() {
        let raw_key = normalize_path_key(&workspace_root);
        if let Some(existing_pid) = existing_roots
            .get(&raw_key)
            .or_else(|| existing_roots.get(&canon_key))
            .cloned()
        {
            project_name_to_id.insert(name.to_lowercase(), existing_pid);
            projects_skipped += 1;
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

        existing_ids.insert(project_id.clone());
        existing_roots.insert(raw_key, project_id.clone());
        existing_roots.insert(canon_key, project_id.clone());
        project_name_to_id.insert(name.to_lowercase(), project_id);
        projects_imported += 1;
    }

    // 3. Import Antigravity chat transcripts matched to our projects into projection_threads + projection_thread_messages.
    let mut threads_imported = 0usize;
    let mut threads_skipped = 0usize;

    if let Some(brain) = brain_dir {
        if brain.is_dir() && !project_name_to_id.is_empty() {
            let mut project_names: Vec<String> = project_name_to_id.keys().cloned().collect();
            project_names.sort_by(|a, b| b.len().cmp(&a.len())); // longest name first

            if let Ok(conv_entries) = fs::read_dir(brain) {
                for entry in conv_entries.flatten() {
                    let conv_dir = entry.path();
                    if !conv_dir.is_dir() {
                        continue;
                    }
                    let Some(conv_id) = conv_dir.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let transcript_path = conv_dir
                        .join(".system_generated")
                        .join("logs")
                        .join("transcript.jsonl");
                    if !transcript_path.is_file() {
                        continue;
                    }

                    let thread_id = format!("ag_{conv_id}");
                    if existing_thread_ids.contains(&thread_id) {
                        threads_skipped += 1;
                        continue;
                    }

                    let Some(parsed) = parse_transcript(&transcript_path, &project_names) else {
                        continue;
                    };
                    let Some(project_id) = project_name_to_id.get(&parsed.matched_project) else {
                        continue;
                    };

                    tx.execute(
                        "INSERT INTO projection_threads (
                            thread_id, project_id, title,
                            created_at, updated_at, deleted_at,
                            runtime_mode, interaction_mode,
                            latest_user_message_at,
                            pending_approval_count, pending_user_input_count,
                            has_actionable_proposed_plan
                        ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, 'full-access', 'default', ?6, 0, 0, 0)",
                        params![
                            thread_id,
                            project_id,
                            parsed.title,
                            parsed.created_at,
                            parsed.updated_at,
                            parsed.latest_user_at,
                        ],
                    )
                    .map_err(|e| format!("Failed to insert thread '{thread_id}': {e}"))?;

                    for msg in &parsed.messages {
                        let msg_id = format!("ag_{conv_id}_{}", msg.step_index);
                        tx.execute(
                            "INSERT INTO projection_thread_messages (
                                message_id, thread_id, turn_id, role, text,
                                is_streaming, created_at, updated_at
                            ) VALUES (?1, ?2, NULL, ?3, ?4, 0, ?5, ?5)",
                            params![msg_id, thread_id, msg.role, msg.text, msg.created_at],
                        )
                        .map_err(|e| format!("Failed to insert message '{msg_id}': {e}"))?;
                    }

                    existing_thread_ids.insert(thread_id);
                    threads_imported += 1;
                }
            }
        }
    }

    tx.commit()
        .map_err(|e| format!("Failed to commit T3 Code DB transaction: {e}"))?;

    Ok(T3ImportSummary {
        projects_imported,
        projects_skipped,
        threads_imported,
        threads_skipped,
    })
}

struct ParsedMessage {
    step_index: u64,
    role: &'static str,
    text: String,
    created_at: String,
}

struct ParsedTranscript {
    matched_project: String,
    title: String,
    created_at: String,
    updated_at: String,
    latest_user_at: Option<String>,
    messages: Vec<ParsedMessage>,
}

fn parse_transcript(path: &Path, project_names: &[String]) -> Option<ParsedTranscript> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut project_hits: HashMap<&str, usize> = HashMap::new();
    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut first_user_text: Option<String> = None;
    let mut latest_user_at: Option<String> = None;

    for (line_idx, line_res) in reader.lines().enumerate() {
        let Ok(line) = line_res else {
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }

        let lower = line.to_lowercase();
        for pname in project_names {
            let p1 = format!("scratch\\{pname}");
            let p2 = format!("scratch\\\\{pname}");
            let p3 = format!("scratch/{pname}");
            let count = lower.matches(&p1).count()
                + lower.matches(&p2).count()
                + lower.matches(&p3).count();
            if count > 0 {
                *project_hits.entry(pname.as_str()).or_insert(0) += count;
            }
        }

        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let source = val.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let kind = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let step_index = val
            .get("step_index")
            .and_then(|v| v.as_u64())
            .unwrap_or(line_idx as u64);
        let created_at = val
            .get("created_at")
            .and_then(|v| v.as_str())
            .map(normalize_iso_timestamp)
            .unwrap_or_else(|| Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));

        let (role, raw_content) = if source == "USER_EXPLICIT" && kind == "USER_INPUT" {
            ("user", val.get("content").and_then(|v| v.as_str()).unwrap_or(""))
        } else if source == "MODEL" && kind == "PLANNER_RESPONSE" {
            (
                "assistant",
                val.get("content").and_then(|v| v.as_str()).unwrap_or(""),
            )
        } else {
            continue;
        };

        let cleaned = clean_message_text(raw_content);
        if cleaned.is_empty() {
            continue;
        }

        if role == "user" {
            if first_user_text.is_none() {
                first_user_text = Some(cleaned.clone());
            }
            latest_user_at = Some(created_at.clone());
        }

        messages.push(ParsedMessage {
            step_index,
            role,
            text: cleaned,
            created_at,
        });
    }

    if messages.is_empty() {
        return None;
    }

    let matched_project = project_hits
        .into_iter()
        .max_by_key(|(_, count)| *count)?
        .0
        .to_string();

    let created_at = messages.first()?.created_at.clone();
    let updated_at = messages.last()?.created_at.clone();
    let title = derive_title(first_user_text.as_deref().unwrap_or(&messages[0].text));

    Some(ParsedTranscript {
        matched_project,
        title,
        created_at,
        updated_at,
        latest_user_at,
        messages,
    })
}

fn clean_message_text(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("<USER_REQUEST>") {
        s = rest.trim_start();
    }
    if let Some(idx) = s.find("</USER_REQUEST>") {
        s = &s[..idx];
    }
    s.trim().to_string()
}

fn derive_title(text: &str) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Imported Antigravity chat");
    let mut out = String::new();
    for ch in first_line.chars().take(72) {
        out.push(ch);
    }
    if first_line.chars().count() > 72 {
        out.push('…');
    }
    if out.is_empty() {
        "Imported Antigravity chat".to_string()
    } else {
        out
    }
}

fn normalize_iso_timestamp(ts: &str) -> String {
    // Convert "2026-11-27T16:19:46Z" -> "2026-11-27T16:19:46.000Z" if millis are absent
    if ts.ends_with('Z') && !ts.contains('.') {
        format!("{}.000Z", &ts[..ts.len() - 1])
    } else {
        ts.to_string()
    }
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
            CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                title TEXT NOT NULL,
                branch TEXT,
                worktree_path TEXT,
                latest_turn_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                deleted_at TEXT,
                runtime_mode TEXT NOT NULL,
                interaction_mode TEXT NOT NULL,
                model_selection_json TEXT,
                archived_at TEXT,
                latest_user_message_at TEXT,
                pending_approval_count INTEGER NOT NULL DEFAULT 0,
                pending_user_input_count INTEGER NOT NULL DEFAULT 0,
                has_actionable_proposed_plan INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE projection_thread_messages (
                message_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                turn_id TEXT,
                role TEXT NOT NULL,
                text TEXT NOT NULL,
                is_streaming INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                attachments_json TEXT,
                context_json TEXT
            );
            CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                title TEXT NOT NULL
            );
            ",
        )
        .unwrap();
    }

    #[test]
    fn imports_projects_and_chats_non_destructively_across_repeated_runs() {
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

        let brain = tmp.join("brain");
        let conv_logs = brain
            .join("11111111-2222-3333-4444-555555555555")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&conv_logs).unwrap();
        let transcript = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-01T10:00:00Z","content":"<USER_REQUEST>\nFix build in C:\\Users\\Test\\.gemini\\antigravity\\scratch\\beta-tool\n</USER_REQUEST>"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-01T10:00:05Z","content":"Done fixing beta-tool."}"#,
        ]
        .join("\n");
        fs::write(conv_logs.join("transcript.jsonl"), transcript).unwrap();

        let db_path = tmp.join("statev2.sqlite");
        create_test_t3_db(&db_path);

        // Pre-populate alpha-app with alt slash style & custom title
        {
            let conn = Connection::open(&db_path).unwrap();
            let alpha_alt = format!("{}/", alpha_dir.to_string_lossy().replace('\\', "/"));
            conn.execute(
                "INSERT INTO projection_projects (
                    project_id, title, workspace_root, scripts_json,
                    created_at, updated_at, deleted_at,
                    auto_pull, has_custom_title, tracked_folders_json
                ) VALUES ('existing_1', 'My Custom Alpha', ?1, '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL, 1, 1, '[]')",
                params![alpha_alt],
            )
            .unwrap();
        }

        let first = import_all_to_t3(&scratch, Some(&brain), &db_path).unwrap();
        assert_eq!(
            first,
            T3ImportSummary {
                projects_imported: 1,
                projects_skipped: 1,
                threads_imported: 1,
                threads_skipped: 0,
            }
        );

        // Repeated runs must be 100% idempotent
        let second = import_all_to_t3(&scratch, Some(&brain), &db_path).unwrap();
        assert_eq!(
            second,
            T3ImportSummary {
                projects_imported: 0,
                projects_skipped: 2,
                threads_imported: 0,
                threads_skipped: 1,
            }
        );

        let conn = Connection::open(&db_path).unwrap();
        let msg_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM projection_thread_messages", [], |r| {
                r.get(0)
            })
            .unwrap();
        let custom_title: String = conn
            .query_row(
                "SELECT title FROM projection_projects WHERE project_id = 'existing_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(msg_count, 2);
        assert_eq!(custom_title, "My Custom Alpha");

        let _ = fs::remove_dir_all(&tmp);
    }
}
