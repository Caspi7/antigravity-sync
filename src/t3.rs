use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OpenFlags};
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
    let ag_projects_dir = home.join(".gemini").join("config").join("projects");
    let conversations_dir = home.join(".gemini").join("antigravity").join("conversations");
    let summary = import_all_to_t3_with_config(
        &scratch_dir,
        Some(&brain_dir),
        Some(&ag_projects_dir),
        Some(&conversations_dir),
        &db_path,
    )?;
    let ag_skills_dir = home.join(".gemini").join("config").join("skills");
    let t3_skills_dir = home.join(".agents").join("skills");
    let (skills_linked, _) = sync_antigravity_skills_to_t3(&ag_skills_dir, &t3_skills_dir);
    Ok(format!(
        "T3 Sync: {} new project(s) ({} present), {} new chat(s) ({} present), {} skill(s) linked. Restart T3 Code if open.",
        summary.projects_imported,
        summary.projects_skipped,
        summary.threads_imported,
        summary.threads_skipped,
        skills_linked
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
    let ag_projects_dir = home.join(".gemini").join("config").join("projects");
    let conversations_dir = home.join(".gemini").join("antigravity").join("conversations");
    let ag_skills_dir = home.join(".gemini").join("config").join("skills");
    let t3_skills_dir = home.join(".agents").join("skills");
    let (skills_linked, _) = sync_antigravity_skills_to_t3(&ag_skills_dir, &t3_skills_dir);
    match import_all_to_t3_with_config(
        &scratch_dir,
        Some(&brain_dir),
        Some(&ag_projects_dir),
        Some(&conversations_dir),
        &db_path,
    ) {
        Ok(s) if s.projects_imported > 0 || s.threads_imported > 0 || skills_linked > 0 => Some(format!(
            "T3 Sync (auto): {} new project(s), {} new chat(s), {} skill(s) linked.",
            s.projects_imported, s.threads_imported, skills_linked
        )),
        Ok(_) => None,
        Err(err) => Some(format!("T3 Sync (auto) warning: {err}")),
    }
}

/// Core event-sourced importer for projects and Antigravity chat histories.
/// Convenience wrapper without Antigravity project grouping config (used in basic tests).
#[cfg(test)]
pub fn import_all_to_t3(
    scratch_dir: &Path,
    brain_dir: Option<&Path>,
    db_path: &Path,
) -> Result<T3ImportSummary, String> {
    import_all_to_t3_with_config(scratch_dir, brain_dir, None, None, db_path)
}

/// Core event-sourced importer for projects and Antigravity chat histories.
/// - Groups `scratch_dir` folders using Antigravity's `~/.gemini/config/projects/*.json`
///   definitions (e.g. combining `flightline-*` under `Flightline` via `tracked_folders_json`).
/// - Consolidates previously split auto-imported sub-projects non-destructively.
/// - Matches chats via `conversations/*.db` project IDs first, falling back to transcript paths.
pub fn import_all_to_t3_with_config(
    scratch_dir: &Path,
    brain_dir: Option<&Path>,
    ag_projects_dir: Option<&Path>,
    conversations_dir: Option<&Path>,
    db_path: &Path,
) -> Result<T3ImportSummary, String> {
    let mut conn =
        Connection::open(db_path).map_err(|e| format!("Failed to open T3 Code DB: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Failed to set SQLite busy timeout: {e}"))?;

    // 1. Load existing projects (normalized workspace_root -> ExistingProject) and all known IDs.
    let mut existing_roots: HashMap<String, ExistingProject> = HashMap::new();
    let mut existing_ids: HashSet<String> = HashSet::new();
    let mut folder_name_to_id: HashMap<String, String> = HashMap::new();
    let mut ag_project_id_to_t3_id: HashMap<String, String> = HashMap::new();

    {
        let mut stmt = conn
            .prepare(
                "SELECT project_id, title, workspace_root, deleted_at, has_custom_title, pinned_at, tracked_folders_json
                 FROM projection_projects",
            )
            .map_err(|e| format!("Failed to query projection_projects: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4).unwrap_or(0),
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6).unwrap_or_else(|_| "[]".to_string()),
                ))
            })
            .map_err(|e| format!("Failed to read projection_projects: {e}"))?;
        for r in rows.flatten() {
            let (project_id, title, root, deleted_at, has_custom_title, pinned_at, tracked_folders_json) = r;
            existing_ids.insert(project_id.clone());
            if deleted_at.is_none() {
                let info = ExistingProject {
                    project_id: project_id.clone(),
                    title: title.clone(),
                    has_custom_title: has_custom_title != 0,
                    is_pinned: pinned_at.is_some(),
                    tracked_folders_json,
                };
                existing_roots.insert(normalize_path_key(&root), info.clone());
                if let Ok(canon) = fs::canonicalize(&root) {
                    existing_roots.insert(
                        normalize_path_key(&canon.to_string_lossy()),
                        info,
                    );
                }
                if let Some(folder) = Path::new(&root).file_name().and_then(|n| n.to_str()) {
                    folder_name_to_id.insert(folder.to_lowercase(), project_id.clone());
                }
                folder_name_to_id.insert(title.to_lowercase(), project_id);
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

    // 3. Scan scratch directories and group them using Antigravity project definitions.
    let scratch_dirs = scan_scratch_dirs(scratch_dir)?;
    let ag_projects = ag_projects_dir
        .map(load_antigravity_projects)
        .unwrap_or_default();
    let active_ag_ids = collect_active_ag_project_ids(conversations_dir, &ag_projects);
    let groups = build_project_groups(scratch_dirs, &ag_projects, scratch_dir, &active_ag_ids);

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

    for (idx, group) in groups.into_iter().enumerate() {
        let Some(primary) = group.folders.first() else {
            continue;
        };
        let extra_folders = &group.folders[1..];

        // Collect all existing non-deleted T3 projects matching any folder in this group.
        let mut matched_existing: Vec<ExistingProject> = Vec::new();
        let mut seen_pids: HashSet<String> = HashSet::new();
        for f in &group.folders {
            let raw_key = normalize_path_key(&f.workspace_root);
            if let Some(info) = existing_roots
                .get(&raw_key)
                .or_else(|| existing_roots.get(&f.canon_key))
            {
                if seen_pids.insert(info.project_id.clone()) {
                    matched_existing.push(info.clone());
                }
            }
        }

        let canonical_pid = if !matched_existing.is_empty() {
            // Prefer the existing project whose workspace_root matches `primary`.
            let primary_raw = normalize_path_key(&primary.workspace_root);
            let primary_match_id = existing_roots
                .get(&primary_raw)
                .or_else(|| existing_roots.get(&primary.canon_key))
                .map(|p| p.project_id.clone());

            let canonical = matched_existing
                .iter()
                .find(|p| Some(&p.project_id) == primary_match_id.as_ref())
                .unwrap_or(&matched_existing[0])
                .clone();

            // Merge extra folders into tracked_folders_json (preserving any user-added folders).
            let merged_tracked = merge_tracked_folders(&canonical.tracked_folders_json, extra_folders);
            let tracked_changed = merged_tracked != canonical.tracked_folders_json;
            if tracked_changed {
                tx.execute(
                    "UPDATE projection_projects SET tracked_folders_json = ?1, updated_at = ?2 WHERE project_id = ?3",
                    params![merged_tracked, now_iso, canonical.project_id],
                )
                .map_err(|e| format!("Failed to update tracked_folders_json: {e}"))?;
            }

            // Update title to Antigravity project name only if user didn't customize it.
            let title_changed = group.from_antigravity && !canonical.has_custom_title && canonical.title != group.title;
            let effective_title = if title_changed {
                tx.execute(
                    "UPDATE projection_projects SET title = ?1, updated_at = ?2 WHERE project_id = ?3",
                    params![group.title, now_iso, canonical.project_id],
                )
                .map_err(|e| format!("Failed to update project title: {e}"))?;
                &group.title
            } else {
                &canonical.title
            };

            if tracked_changed || title_changed {
                let tracked_val: Value =
                    serde_json::from_str(&merged_tracked).unwrap_or_else(|_| json!([]));
                let meta_payload = json!({
                    "projectId": canonical.project_id,
                    "title": effective_title,
                    "trackedFolders": tracked_val,
                    "updatedAt": now_iso,
                });
                append_project_event(
                    &tx,
                    &canonical.project_id,
                    "project.meta-updated",
                    &meta_payload,
                    &now_iso,
                    now_nanos,
                    idx,
                )?;
            }

            // Consolidate any secondary auto-created sub-projects in the same group.
            for (sub_idx, other) in matched_existing.iter().enumerate() {
                if other.project_id == canonical.project_id || other.has_custom_title || other.is_pinned {
                    continue;
                }
                tx.execute(
                    "UPDATE projection_threads SET project_id = ?1 WHERE project_id = ?2",
                    params![canonical.project_id, other.project_id],
                )
                .map_err(|e| format!("Failed to migrate threads to consolidated project: {e}"))?;
                let _ = tx.execute(
                    "UPDATE orchestration_v2_projection_threads SET project_id = ?1 WHERE project_id = ?2",
                    params![canonical.project_id, other.project_id],
                );
                tx.execute(
                    "UPDATE projection_projects SET deleted_at = ?1, updated_at = ?1 WHERE project_id = ?2",
                    params![now_iso, other.project_id],
                )
                .map_err(|e| format!("Failed to soft-delete consolidated sub-project: {e}"))?;
                let del_payload = json!({
                    "projectId": other.project_id,
                    "deletedAt": now_iso,
                });
                append_project_event(
                    &tx,
                    &other.project_id,
                    "project.deleted",
                    &del_payload,
                    &now_iso,
                    now_nanos,
                    idx * 100 + sub_idx + 1,
                )?;
            }

            projects_skipped += 1;
            canonical.project_id
        } else {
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
            let tracked_val = tracked_folders_value(extra_folders);
            let tracked_json = serde_json::to_string(&tracked_val).unwrap_or_else(|_| "[]".to_string());

            let payload = json!({
                "projectId": project_id,
                "title": group.title,
                "workspaceRoot": primary.workspace_root,
                "defaultModelSelection": null,
                "faviconPath": null,
                "projectIcon": null,
                "scripts": [],
                "trackedFolders": tracked_val,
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
            .map_err(|e| format!("Failed to insert orchestration_events for '{}': {e}", group.title))?;

            tx.execute(
                "INSERT INTO projection_projects (
                    project_id, title, workspace_root, scripts_json,
                    created_at, updated_at, deleted_at,
                    auto_pull, has_custom_title, tracked_folders_json
                ) VALUES (?1, ?2, ?3, '[]', ?4, ?4, NULL, 0, 0, ?5)",
                params![project_id, group.title, primary.workspace_root, now_iso, tracked_json],
            )
            .map_err(|e| format!("Failed to insert projection_projects for '{}': {e}", group.title))?;

            existing_ids.insert(project_id.clone());
            projects_imported += 1;
            project_id
        };

        for f in &group.folders {
            folder_name_to_id.insert(f.name.to_lowercase(), canonical_pid.clone());
        }
        folder_name_to_id.insert(group.title.to_lowercase(), canonical_pid.clone());
        for ag_id in group.ag_project_ids {
            ag_project_id_to_t3_id.insert(ag_id, canonical_pid.clone());
        }
    }

    // 4. Import Antigravity chat transcripts matched to our projects into projection_threads + projection_thread_messages.
    let mut threads_imported = 0usize;
    let mut threads_skipped = 0usize;

    if let Some(brain) = brain_dir {
        if brain.is_dir() && (!folder_name_to_id.is_empty() || !ag_project_id_to_t3_id.is_empty()) {
            let mut folder_names: Vec<String> = folder_name_to_id.keys().cloned().collect();
            folder_names.sort_by(|a, b| b.len().cmp(&a.len())); // longest name first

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

                    // Prefer authoritative project_id from conversations/<conv_id>.db
                    let conv_project_id = conversations_dir
                        .and_then(|dir| resolve_conversation_project_id(dir, conv_id, &ag_project_id_to_t3_id));

                    let Some(parsed) = parse_transcript(&transcript_path, &folder_names) else {
                        continue;
                    };
                    let Some(project_id) = conv_project_id.or_else(|| {
                        parsed
                            .matched_project
                            .as_ref()
                            .and_then(|m| folder_name_to_id.get(m).cloned())
                    }) else {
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

    reconcile_missing_project_events(&tx, &now_iso, now_nanos)?;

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
    matched_project: Option<String>,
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
        .max_by_key(|(_, count)| *count)
        .map(|(name, _)| name.to_string());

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

#[derive(Clone)]
struct ExistingProject {
    project_id: String,
    title: String,
    has_custom_title: bool,
    is_pinned: bool,
    tracked_folders_json: String,
}

#[derive(Clone)]
struct ScratchDir {
    name: String,
    workspace_root: String,
    canon_key: String,
}

struct AntigravityProject {
    ids: Vec<String>,
    name: String,
    slug: String,
    resource_keys: HashSet<String>,
}

struct ProjectGroup {
    title: String,
    from_antigravity: bool,
    ag_project_ids: Vec<String>,
    folders: Vec<ScratchDir>,
}

fn scan_scratch_dirs(scratch_dir: &Path) -> Result<Vec<ScratchDir>, String> {
    let entries = fs::read_dir(scratch_dir)
        .map_err(|e| format!("Failed to read {}: {e}", scratch_dir.display()))?;
    let mut dirs = Vec::new();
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
        dirs.push(ScratchDir {
            name: name.to_string(),
            workspace_root,
            canon_key,
        });
    }
    dirs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(dirs)
}

fn load_antigravity_projects(ag_projects_dir: &Path) -> Vec<AntigravityProject> {
    let Ok(entries) = fs::read_dir(ag_projects_dir) else {
        return Vec::new();
    };
    let mut projects = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if val.get("sidecar").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let Some(id) = val.get("id").and_then(|v| v.as_str()).map(str::trim) else {
            continue;
        };
        let Some(name) = val.get("name").and_then(|v| v.as_str()).map(str::trim) else {
            continue;
        };
        if id.is_empty() || name.is_empty() {
            continue;
        }

        let mut resource_keys = HashSet::new();
        if let Some(resources) = val
            .get("projectResources")
            .and_then(|pr| pr.get("resources"))
            .and_then(|r| r.as_array())
        {
            for res in resources {
                let uri = res
                    .get("folderUri")
                    .or_else(|| res.get("gitFolder").and_then(|g| g.get("folderUri")))
                    .and_then(|u| u.as_str());
                if let Some(u) = uri {
                    if let Some(decoded) = decode_file_uri(u) {
                        resource_keys.insert(normalize_path_key(&decoded));
                        if let Ok(canon) = fs::canonicalize(&decoded) {
                            resource_keys.insert(normalize_path_key(&canon.to_string_lossy()));
                        }
                    }
                }
            }
        }

        if let Some(existing) = projects
            .iter_mut()
            .find(|p: &&mut AntigravityProject| p.name.eq_ignore_ascii_case(name))
        {
            if !existing.ids.iter().any(|x| x == id) {
                existing.ids.push(id.to_string());
            }
            existing.resource_keys.extend(resource_keys);
        } else {
            projects.push(AntigravityProject {
                ids: vec![id.to_string()],
                name: name.to_string(),
                slug: slugify(name),
                resource_keys,
            });
        }
    }
    projects
}

fn collect_active_ag_project_ids(
    conversations_dir: Option<&Path>,
    ag_projects: &[AntigravityProject],
) -> HashSet<String> {
    let mut active = HashSet::new();
    let Some(dir) = conversations_dir else {
        return active;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return active;
    };
    let all_ids: Vec<&str> = ag_projects
        .iter()
        .flat_map(|p| p.ids.iter().map(String::as_str))
        .collect();
    if all_ids.is_empty() {
        return active;
    }

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("db") {
            continue;
        }
        let Ok(conn) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            continue;
        };
        let _ = conn.busy_timeout(Duration::from_millis(100));
        let Ok(mut stmt) = conn.prepare("SELECT data FROM trajectory_metadata_blob LIMIT 1") else {
            continue;
        };
        let Ok(blob) = stmt.query_row([], |row| row.get::<_, Vec<u8>>(0)) else {
            continue;
        };
        for &id in &all_ids {
            let mut needle = Vec::with_capacity(1 + id.len());
            needle.push(0x24);
            needle.extend_from_slice(id.as_bytes());
            if blob.windows(needle.len()).any(|w| w == needle.as_slice()) {
                active.insert(id.to_string());
            }
        }
    }
    active
}

fn build_project_groups(
    scratch_dirs: Vec<ScratchDir>,
    ag_projects: &[AntigravityProject],
    scratch_dir: &Path,
    active_ag_ids: &HashSet<String>,
) -> Vec<ProjectGroup> {
    let mut grouped_by_ag: HashMap<usize, Vec<(ScratchDir, bool)>> = HashMap::new();
    let mut standalone: Vec<ProjectGroup> = Vec::new();

    for dir in scratch_dirs {
        let raw_key = normalize_path_key(&dir.workspace_root);
        // 1. Exact folderUri match from projectResources
        let resource_match = ag_projects.iter().position(|p| {
            p.resource_keys.contains(&raw_key) || p.resource_keys.contains(&dir.canon_key)
        });
        if let Some(idx) = resource_match {
            grouped_by_ag.entry(idx).or_default().push((dir, true));
            continue;
        }

        // 2. Slug, `<slug>-*` prefix, or `*-<slug>` suffix match (e.g. `antigravity-sync` -> `Sync`)
        let dir_lower = dir.name.to_lowercase();
        let slug_match = ag_projects
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                !p.slug.is_empty()
                    && (dir_lower == p.slug
                        || dir_lower.starts_with(&format!("{}-", p.slug))
                        || dir_lower.ends_with(&format!("-{}", p.slug)))
            })
            .max_by_key(|(_, p)| p.slug.len())
            .map(|(idx, _)| idx);

        if let Some(idx) = slug_match {
            grouped_by_ag.entry(idx).or_default().push((dir, false));
        } else {
            standalone.push(ProjectGroup {
                title: dir.name.clone(),
                from_antigravity: false,
                ag_project_ids: Vec::new(),
                folders: vec![dir],
            });
        }
    }

    let mut groups = Vec::new();
    let mut matched_ag_indices = HashSet::new();
    for (idx, mut dirs) in grouped_by_ag {
        matched_ag_indices.insert(idx);
        // Put explicitly referenced resource folders first so they become primary workspace_root.
        dirs.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.name.to_lowercase().cmp(&b.0.name.to_lowercase()))
        });
        let ag = &ag_projects[idx];
        groups.push(ProjectGroup {
            title: ag.name.clone(),
            from_antigravity: true,
            ag_project_ids: ag.ids.clone(),
            folders: dirs.into_iter().map(|(d, _)| d).collect(),
        });
    }

    // 3. Also import Antigravity projects that have no `scratch/` folder (e.g. ML Leads, Tools, Plauncher, Skills, KLM)
    //    as long as they have at least one active conversation (or a known config folder like `skills`).
    let gemini_root = scratch_dir.parent().and_then(|p| p.parent());
    let workspaces_root = scratch_dir
        .parent()
        .unwrap_or(scratch_dir)
        .join("workspaces");

    for (idx, ag) in ag_projects.iter().enumerate() {
        if matched_ag_indices.contains(&idx) || ag.slug.is_empty() {
            continue;
        }
        let has_convs = ag.ids.iter().any(|id| active_ag_ids.contains(id));
        if !has_convs {
            continue;
        }

        let target_dir = if ag.slug == "skills" {
            gemini_root
                .map(|g| g.join("config").join("skills"))
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| workspaces_root.join(&ag.slug))
        } else {
            workspaces_root.join(&ag.slug)
        };
        let _ = fs::create_dir_all(&target_dir);
        let workspace_root = strip_extended_prefix(&target_dir.to_string_lossy()).replace('/', "\\");
        let canon_key = fs::canonicalize(&target_dir)
            .map(|p| normalize_path_key(&p.to_string_lossy()))
            .unwrap_or_else(|_| normalize_path_key(&workspace_root));

        groups.push(ProjectGroup {
            title: ag.name.clone(),
            from_antigravity: true,
            ag_project_ids: ag.ids.clone(),
            folders: vec![ScratchDir {
                name: ag.name.clone(),
                workspace_root,
                canon_key,
            }],
        });
    }

    groups.extend(standalone);
    groups.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    groups
}

fn tracked_folders_value(extra_folders: &[ScratchDir]) -> Vec<Value> {
    extra_folders
        .iter()
        .map(|f| {
            json!({
                "path": f.workspace_root,
                "name": f.name,
            })
        })
        .collect()
}

fn merge_tracked_folders(existing_json: &str, extra_folders: &[ScratchDir]) -> String {
    let mut existing: Vec<Value> = serde_json::from_str(existing_json).unwrap_or_default();
    let mut seen_paths: HashSet<String> = existing
        .iter()
        .filter_map(|v| v.get("path").and_then(|p| p.as_str()).map(normalize_path_key))
        .collect();

    for f in extra_folders {
        let key = normalize_path_key(&f.workspace_root);
        if seen_paths.insert(key) {
            existing.push(json!({
                "path": f.workspace_root,
                "name": f.name,
            }));
        }
    }
    serde_json::to_string(&existing).unwrap_or_else(|_| "[]".to_string())
}

fn append_project_event(
    tx: &rusqlite::Transaction,
    project_id: &str,
    event_type: &str,
    payload: &Value,
    occurred_at: &str,
    now_nanos: u128,
    seq_hint: usize,
) -> Result<(), String> {
    let next_version: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(stream_version), 0) + 1 FROM orchestration_events WHERE aggregate_kind = 'project' AND stream_id = ?1",
            params![project_id],
            |r| r.get(0),
        )
        .unwrap_or(1);
    let event_id = format!("evt_{now_nanos:x}_{seq_hint}_{next_version}");
    let command_id = format!("cmd_{now_nanos:x}_{seq_hint}_{next_version}");
    let payload_json = payload.to_string();

    tx.execute(
        "INSERT INTO orchestration_events (
            event_id, aggregate_kind, stream_id, stream_version,
            event_type, occurred_at, command_id, causation_event_id,
            correlation_id, actor_kind, payload_json, metadata_json,
            application_event_version
        ) VALUES (
            ?1, 'project', ?2, ?3,
            ?4, ?5, ?6, NULL,
            ?6, 'client', ?7, '{}',
            1
        )",
        params![
            event_id,
            project_id,
            next_version,
            event_type,
            occurred_at,
            command_id,
            payload_json
        ],
    )
    .map_err(|e| format!("Failed to insert {event_type} event for '{project_id}': {e}"))?;
    Ok(())
}

/// Ensures any prior projection_projects updates/soft-deletes (e.g. from v2.9.0) have matching
/// orchestration_events so T3 Code's IndexedDB client cache advances past stale sequences.
fn reconcile_missing_project_events(
    tx: &rusqlite::Transaction,
    now_iso: &str,
    now_nanos: u128,
) -> Result<(), String> {
    let rows: Vec<(String, String, String, Option<String>, i64)> = {
        let mut stmt = tx
            .prepare(
                "SELECT project_id, title, tracked_folders_json, deleted_at, has_custom_title
                 FROM projection_projects",
            )
            .map_err(|e| format!("Failed to query projection_projects for reconciliation: {e}"))?;
        let collected: Vec<_> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2).unwrap_or_else(|_| "[]".to_string()),
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4).unwrap_or(0),
                ))
            })
            .map_err(|e| format!("Failed to read projection_projects for reconciliation: {e}"))?
            .flatten()
            .collect();
        collected
    };

    for (idx, (project_id, title, tracked_json, deleted_at, has_custom_title)) in
        rows.into_iter().enumerate()
    {
        let latest_event: Option<(String, String)> = tx
            .query_row(
                "SELECT event_type, payload_json FROM orchestration_events
                 WHERE aggregate_kind = 'project' AND stream_id = ?1
                 ORDER BY stream_version DESC LIMIT 1",
                params![project_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();

        let Some((evt_type, evt_payload)) = latest_event else {
            continue;
        };

        if let Some(del_at) = deleted_at {
            if evt_type != "project.deleted" {
                append_project_event(
                    tx,
                    &project_id,
                    "project.deleted",
                    &json!({ "projectId": project_id, "deletedAt": del_at }),
                    now_iso,
                    now_nanos,
                    1000 + idx,
                )?;
            }
            continue;
        }

        if has_custom_title == 0 && evt_type == "project.created" {
            let evt_val: Value = serde_json::from_str(&evt_payload).unwrap_or(Value::Null);
            let evt_title = evt_val.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let evt_tracked = evt_val
                .get("trackedFolders")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let cur_tracked: Value =
                serde_json::from_str(&tracked_json).unwrap_or_else(|_| json!([]));

            if evt_title != title || evt_tracked != cur_tracked {
                append_project_event(
                    tx,
                    &project_id,
                    "project.meta-updated",
                    &json!({
                        "projectId": project_id,
                        "title": title,
                        "trackedFolders": cur_tracked,
                        "updatedAt": now_iso,
                    }),
                    now_iso,
                    now_nanos,
                    2000 + idx,
                )?;
            }
        }
    }
    Ok(())
}

fn resolve_conversation_project_id(
    conversations_dir: &Path,
    conv_id: &str,
    ag_project_id_to_t3_id: &HashMap<String, String>,
) -> Option<String> {
    if ag_project_id_to_t3_id.is_empty() {
        return None;
    }
    let db_path = conversations_dir.join(format!("{conv_id}.db"));
    if !db_path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(200));
    let mut stmt = conn
        .prepare("SELECT data FROM trajectory_metadata_blob LIMIT 1")
        .ok()?;
    let blob: Vec<u8> = stmt.query_row([], |row| row.get(0)).ok()?;

    for (ag_id, t3_id) in ag_project_id_to_t3_id {
        let mut needle = Vec::with_capacity(1 + ag_id.len());
        needle.push(0x24); // protobuf length-delimited string tag length = 36 (UUID)
        needle.extend_from_slice(ag_id.as_bytes());
        if blob.windows(needle.len()).any(|w| w == needle.as_slice()) {
            return Some(t3_id.clone());
        }
    }
    None
}

fn decode_file_uri(uri: &str) -> Option<String> {
    let raw = uri.strip_prefix("file:///").or_else(|| uri.strip_prefix("file://"))?;
    let mut bytes = Vec::with_capacity(raw.len());
    let raw_bytes = raw.as_bytes();
    let mut i = 0;
    while i < raw_bytes.len() {
        if raw_bytes[i] == b'%' && i + 2 < raw_bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&raw_bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    bytes.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        bytes.push(raw_bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(bytes).ok()?;
    Some(decoded.replace('/', "\\"))
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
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

    #[test]
    fn groups_antigravity_subfolders_and_consolidates_split_projects() {
        let tmp = std::env::temp_dir().join(format!(
            "ag_t3_group_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let scratch = tmp.join("scratch");
        let fleet_dir = scratch.join("flightline-extended-fleet");
        let ages_dir = scratch.join("flightline-ages-of-aviation");
        let mkt_dir = scratch.join("flightline-extended-marketing");
        fs::create_dir_all(&fleet_dir).unwrap();
        fs::create_dir_all(&ages_dir).unwrap();
        fs::create_dir_all(&mkt_dir).unwrap();

        let ag_projects_dir = tmp.join("projects");
        fs::create_dir_all(&ag_projects_dir).unwrap();
        let fleet_uri = format!(
            "file:///{}",
            fleet_dir.to_string_lossy().replace('\\', "/").replace(':', "%3A")
        );
        let ag_uuid = "d6eb1d38-28ea-4a45-a958-bc9e56941066";
        fs::write(
            ag_projects_dir.join(format!("{ag_uuid}.json")),
            json!({
                "id": ag_uuid,
                "name": "Flightline",
                "projectResources": {
                    "resources": [{ "gitFolder": { "folderUri": fleet_uri } }]
                }
            })
            .to_string(),
        )
        .unwrap();

        // Create a conversation DB tagged with the Flightline project UUID (without mentioning scratch path in transcript)
        let conv_dir = tmp.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let conv_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        {
            let conv_db = Connection::open(conv_dir.join(format!("{conv_id}.db"))).unwrap();
            conv_db
                .execute("CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB)", [])
                .unwrap();
            let mut blob = vec![0x0A, 0x24];
            blob.extend_from_slice(ag_uuid.as_bytes());
            conv_db
                .execute("INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)", params![blob])
                .unwrap();
        }

        let brain = tmp.join("brain");
        let conv_logs = brain.join(conv_id).join(".system_generated").join("logs");
        fs::create_dir_all(&conv_logs).unwrap();
        fs::write(
            conv_logs.join("transcript.jsonl"),
            [
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-12T10:00:00Z","content":"<USER_REQUEST>\nBatch 7 Fleet 3D Asset Generation\n</USER_REQUEST>"}"#,
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-12T10:00:05Z","content":"Generated 3D fleet assets."}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let db_path = tmp.join("statev2.sqlite");
        create_test_t3_db(&db_path);

        // Pre-seed two split auto-created projects (simulating v2.8.0 state) + one thread on the secondary one
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at, deleted_at, auto_pull, has_custom_title, tracked_folders_json)
                 VALUES ('p_fleet', 'flightline-extended-fleet', ?1, '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL, 0, 0, '[]')",
                params![fleet_dir.to_string_lossy().to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at, deleted_at, auto_pull, has_custom_title, tracked_folders_json)
                 VALUES ('p_ages', 'flightline-ages-of-aviation', ?1, '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL, 0, 0, '[]')",
                params![ages_dir.to_string_lossy().to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at, deleted_at, runtime_mode, interaction_mode, pending_approval_count, pending_user_input_count, has_actionable_proposed_plan)
                 VALUES ('ag_old_ages', 'p_ages', 'Ages of aviation', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL, 'full-access', 'default', 0, 0, 0)",
                [],
            )
            .unwrap();
        }

        let summary = import_all_to_t3_with_config(
            &scratch,
            Some(&brain),
            Some(&ag_projects_dir),
            Some(&conv_dir),
            &db_path,
        )
        .unwrap();

        assert_eq!(summary.threads_imported, 1);

        let conn = Connection::open(&db_path).unwrap();
        let active_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM projection_projects WHERE deleted_at IS NULL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(active_count, 1);

        let (title, tracked): (String, String) = conn
            .query_row(
                "SELECT title, tracked_folders_json FROM projection_projects WHERE project_id = 'p_fleet'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "Flightline");
        assert!(tracked.contains("flightline-ages-of-aviation"));
        assert!(tracked.contains("flightline-extended-marketing"));

        let thread_projects: Vec<String> = {
            let mut s = conn
                .prepare("SELECT project_id FROM projection_threads")
                .unwrap();
            s.query_map([], |r| r.get(0))
                .unwrap()
                .flatten()
                .collect()
        };
        assert_eq!(thread_projects, vec!["p_fleet".to_string(), "p_fleet".to_string()]);

        let meta_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_events WHERE stream_id = 'p_fleet' AND event_type = 'project.meta-updated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let del_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_events WHERE stream_id = 'p_ages' AND event_type = 'project.deleted'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(meta_events, 1);
        assert_eq!(del_events, 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn links_antigravity_skills_non_destructively_to_agents_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "ag_t3_skills_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ag_skills = tmp.join("ag_skills");
        let t3_skills = tmp.join("agents_skills");
        fs::create_dir_all(ag_skills.join("my-skill")).unwrap();
        fs::write(ag_skills.join("my-skill").join("SKILL.md"), "# My Skill").unwrap();
        fs::create_dir_all(ag_skills.join("not-a-skill")).unwrap();

        // Pre-existing user skill in ~/.agents/skills must not be overwritten
        fs::create_dir_all(t3_skills.join("existing-skill")).unwrap();
        fs::write(t3_skills.join("existing-skill").join("SKILL.md"), "# Custom").unwrap();

        let (linked1, skipped1) = sync_antigravity_skills_to_t3(&ag_skills, &t3_skills);
        assert_eq!(linked1, 1);
        assert_eq!(skipped1, 0);
        assert!(t3_skills.join("my-skill").join("SKILL.md").is_file());
        assert!(!t3_skills.join("not-a-skill").exists());

        // Second run must be idempotent
        let (linked2, skipped2) = sync_antigravity_skills_to_t3(&ag_skills, &t3_skills);
        assert_eq!(linked2, 0);
        assert_eq!(skipped2, 1);

        let _ = fs::remove_dir_all(&tmp);
    }
}

/// Non-destructively links Antigravity skill folders (containing `SKILL.md`) from
/// `~/.gemini/config/skills` into `~/.agents/skills` using directory junctions (with
/// recursive copy fallback) so T3 Code discovers them automatically.
pub fn sync_antigravity_skills_to_t3(ag_skills_dir: &Path, t3_skills_dir: &Path) -> (usize, usize) {
    if !ag_skills_dir.is_dir() {
        return (0, 0);
    }
    if fs::create_dir_all(t3_skills_dir).is_err() {
        return (0, 0);
    }
    let Ok(entries) = fs::read_dir(ag_skills_dir) else {
        return (0, 0);
    };

    let mut linked = 0usize;
    let mut skipped = 0usize;

    for entry in entries.flatten() {
        let src = entry.path();
        if !src.is_dir() || !src.join("SKILL.md").is_file() {
            continue;
        }
        let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let dest = t3_skills_dir.join(name);
        if dest.exists() || fs::symlink_metadata(&dest).is_ok() {
            skipped += 1;
            continue;
        }
        if create_dir_link_or_copy(&src, &dest) {
            linked += 1;
        }
    }
    (linked, skipped)
}

fn create_dir_link_or_copy(src: &Path, dest: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(dest)
            .arg(src)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .is_ok_and(|o| o.status.success());
        if ok {
            return true;
        }
    }
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(src, dest).is_ok() {
            return true;
        }
    }
    copy_dir_recursive(src, dest).is_ok()
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dest.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
