//! sparkle: `conversations` and `messages` in `$SPARKLE_HOME/sparkle.db`
//! (`~/.local/share/sparkle/sparkle.db` by default). Resumed with `sparkle chat --cid <id>`.
//! sparkle conversations have no working directory.
//!
//! Messages form a tree through `parent_id`; `conversations.tip_id` names the active branch.
//! Compaction entries are stored inline as user messages with a summary header and optional
//! method/token metadata; earlier turns stay on the branch for display, but only the latest
//! compaction boundary onwards reaches the model.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::Result;

use super::{open_db, titleize};
use crate::model::{Agent, Compaction, Role, Session, Turn};

pub const SUMMARY_HEADER: &str =
    "[Summary of the earlier conversation, which was compacted to save context]";

fn config_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("SPARKLE_HOME") {
        return PathBuf::from(home);
    }
    directories::BaseDirs::new()
        .map(|d| d.config_dir().join("sparkle"))
        .unwrap_or_else(|| super::home().join(".config/sparkle"))
}

fn data_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("SPARKLE_HOME") {
        return PathBuf::from(home);
    }
    directories::BaseDirs::new()
        .map(|d| d.data_dir().join("sparkle"))
        .unwrap_or_else(|| super::home().join(".local/share/sparkle"))
}

pub fn db() -> PathBuf {
    data_dir().join("sparkle.db")
}

/// The model sparkle opens its next conversation with: `config.toml`, then Python llm's
/// default, then sparkle's own fallback. Mirrors `Registry::default_model` in sparkle.
pub fn default_model() -> String {
    let config = config_dir().join("config.toml");
    if let Ok(text) = std::fs::read_to_string(&config)
        && let Ok(value) = text.parse::<toml::Value>()
        && let Some(model) = value.get("default_model").and_then(toml::Value::as_str)
    {
        return model.to_string();
    }
    let llm_dir = std::env::var_os("LLM_USER_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            directories::BaseDirs::new()
                .map(|d| d.config_dir().join("io.datasette.llm"))
                .unwrap_or_else(|| super::home().join(".config/io.datasette.llm"))
        });
    if let Ok(text) = std::fs::read_to_string(llm_dir.join("default_model.txt")) {
        let model = text.trim();
        if !model.is_empty() {
            return model.to_string();
        }
    }
    "gpt-4o-mini".to_string()
}

struct Row {
    id: String,
    role: String,
    content: String,
    compacted_from: Option<String>,
    compaction_method: Option<String>,
    tokens_before: i64,
    tokens_after: i64,
    created_ms: i64,
}

impl Row {
    fn is_compaction(&self) -> bool {
        self.compacted_from.is_some() || self.compaction_method.is_some()
    }
}

fn has_column(conn: &rusqlite::Connection, table: &str, column: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    stmt.query_map([], |r| r.get::<_, String>(1))
        .map(|rows| rows.flatten().any(|name| name == column))
        .unwrap_or(false)
}

/// The active branch of a conversation, oldest first. Tolerates older databases that have not
/// been migrated with the compaction columns yet.
fn thread(conn: &rusqlite::Connection, conversation_id: &str) -> Result<Vec<Row>> {
    let from = if has_column(conn, "messages", "compacted_from") {
        "m.compacted_from"
    } else {
        "NULL"
    };
    let method = if has_column(conn, "messages", "compaction_method") {
        "m.compaction_method"
    } else {
        "NULL"
    };
    let before = if has_column(conn, "messages", "compaction_tokens_before") {
        "coalesce(m.compaction_tokens_before, 0)"
    } else {
        "0"
    };
    let after = if has_column(conn, "messages", "compaction_tokens_after") {
        "coalesce(m.compaction_tokens_after, 0)"
    } else {
        "0"
    };
    let sql = format!(
        "WITH RECURSIVE branch(
             id, parent_id, role, content, compacted_from, compaction_method,
             tokens_before, tokens_after, created_ms, depth
         ) AS (
             SELECT m.id, m.parent_id, m.role, m.content, {from}, {method}, {before}, {after},
                    m.created_ms, 0
             FROM messages m JOIN conversations c ON c.tip_id = m.id
             WHERE c.id = ?1
             UNION ALL
             SELECT m.id, m.parent_id, m.role, m.content, {from}, {method}, {before}, {after},
                    m.created_ms, b.depth + 1
             FROM messages m JOIN branch b ON m.id = b.parent_id
         )
         SELECT id, role, content, compacted_from, compaction_method, tokens_before, tokens_after,
                created_ms
         FROM branch ORDER BY depth DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([conversation_id], |r| {
        Ok(Row {
            id: r.get(0)?,
            role: r.get(1)?,
            content: r.get(2)?,
            compacted_from: r.get(3)?,
            compaction_method: r.get(4)?,
            tokens_before: r.get(5)?,
            tokens_after: r.get(6)?,
            created_ms: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn attachments_for(
    conn: &rusqlite::Connection,
    conversation_id: &str,
) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT a.message_id, a.kind, a.mime,
                CASE a.kind WHEN 'url' THEN a.data ELSE '' END
         FROM message_attachments a
         JOIN messages m ON m.id = a.message_id
         WHERE m.conversation_id = ?1 ORDER BY a.ord",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([conversation_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
        ))
    }) else {
        return out;
    };
    for (mid, kind, mime, data) in rows.flatten() {
        let label = if kind == "url" {
            data
        } else {
            mime.unwrap_or_else(|| "file".into())
        };
        out.entry(mid)
            .or_default()
            .push(format!("[attached: {label}]"));
    }
    out
}

fn summary_body(content: &str) -> &str {
    content
        .strip_prefix(SUMMARY_HEADER)
        .map_or(content, |rest| rest.trim_start_matches('\n'))
}

pub fn scan() -> Result<Vec<Session>> {
    scan_path(&db())
}

pub(crate) fn scan_path(path: &Path) -> Result<Vec<Session>> {
    if !path.exists() {
        return Ok(vec![]);
    }
    let conn = open_db(path)?;
    let mut stmt =
        conn.prepare("SELECT id, title, model, created_ms, tip_id FROM conversations")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows.flatten() {
        let (id, title, model, created, tip) = row;
        if tip.as_deref().is_none_or(str::is_empty) {
            continue;
        }
        let branch = match thread(&conn, &id) {
            Ok(branch) => branch,
            Err(e) => {
                crate::syslog::warning(&format!("sparkle {id}: {e:#}"));
                continue;
            }
        };
        let visible: Vec<&Row> = branch
            .iter()
            .filter(|r| matches!(r.role.as_str(), "user" | "assistant"))
            .collect();
        if visible.is_empty() {
            continue;
        }
        let prompt = visible
            .iter()
            .find(|r| r.role == "user" && !r.is_compaction())
            .or_else(|| visible.iter().find(|r| r.role == "user"))
            .map(|r| titleize(&r.content))
            .unwrap_or_default();
        let last = branch.iter().map(|r| r.created_ms).max().unwrap_or(created);
        out.push(Session {
            agent: Agent::Sparkle,
            id,
            prompt,
            title: titleize(&title),
            cwd: None,
            updated: last / 1000,
            messages: visible.len(),
            model: Some(model),
            branch: None,
            path: Some(path.to_path_buf()),
            ghost: false,
        });
    }
    Ok(out)
}

pub fn transcript(s: &Session) -> Result<Vec<Turn>> {
    transcript_path(&db(), s)
}

pub(crate) fn transcript_path(path: &Path, s: &Session) -> Result<Vec<Turn>> {
    let conn = open_db(path)?;
    let rows = thread(&conn, &s.id)?;
    let attachments = attachments_for(&conn, &s.id);
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Row {
            id,
            role,
            content,
            compacted_from,
            compaction_method,
            tokens_before,
            tokens_after,
            ..
        } = row;
        if !matches!(role.as_str(), "user" | "assistant") {
            continue;
        }
        let is_compaction = compacted_from.is_some() || compaction_method.is_some();
        let mut text = content;
        if let Some(notes) = attachments.get(&id) {
            if !text.trim().is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&notes.join("\n"));
        }
        if is_compaction {
            let method = compaction_method.filter(|m| !m.trim().is_empty());
            let info = Compaction {
                method,
                tokens_before: tokens_before.max(0) as u64,
                tokens_after: tokens_after.max(0) as u64,
            };
            out.push(Turn::summary(summary_body(&text), info));
        } else if role == "user" {
            out.push(Turn::new(Role::User, text));
        } else {
            out.push(Turn::new(Role::Assistant, text));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    const SCHEMA: &str = "
        CREATE TABLE conversations (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            model TEXT NOT NULL,
            created_ms INTEGER NOT NULL,
            tip_id TEXT
        );
        CREATE TABLE messages (
            id TEXT PRIMARY KEY,
            conversation_id TEXT NOT NULL,
            parent_id TEXT,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            reasoning TEXT,
            model TEXT,
            input_tokens INTEGER,
            output_tokens INTEGER,
            duration_ms INTEGER,
            created_ms INTEGER NOT NULL,
            compacted_from TEXT,
            compaction_method TEXT,
            compaction_tokens_before INTEGER,
            compaction_tokens_after INTEGER
        );
        CREATE TABLE message_attachments (
            id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL,
            ord INTEGER NOT NULL,
            kind TEXT NOT NULL,
            mime TEXT,
            data TEXT NOT NULL
        );
    ";

    fn temp_db(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("seance-sparkle-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn reads_the_active_branch_and_compaction_entries() {
        let path = temp_db("branch");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO conversations VALUES ('c1', 'Chat', 'm', 1000, 'a2');
             INSERT INTO messages (id, conversation_id, parent_id, role, content, created_ms)
               VALUES ('sys', 'c1', NULL, 'system', 'system prompt', 1000),
                      ('u1', 'c1', 'sys', 'user', 'hello', 2000),
                      ('a1', 'c1', 'u1', 'assistant', 'hi', 3000),
                      ('side', 'c1', 'u1', 'assistant', 'abandoned branch', 4000);
             INSERT INTO messages (id, conversation_id, parent_id, role, content, created_ms,
                                   compacted_from, compaction_method,
                                   compaction_tokens_before, compaction_tokens_after)
               VALUES ('comp', 'c1', 'a1', 'user',
                       '{}\n\nEarlier summary', 5000,
                       'a1', 'handoff', 100, 20);
             INSERT INTO messages (id, conversation_id, parent_id, role, content, created_ms)
               VALUES ('u2', 'c1', 'comp', 'user', 'next', 6000),
                      ('a2', 'c1', 'u2', 'assistant', 'final', 7000);
             INSERT INTO message_attachments VALUES
               ('att1', 'u2', 0, 'url', NULL, 'https://example.com/a.png');",
            SUMMARY_HEADER
        ))
        .unwrap();
        drop(conn);

        let sessions = scan_path(&path).unwrap();
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.title, "Chat");
        assert_eq!(s.prompt, "hello");
        assert_eq!(s.updated, 7);
        assert_eq!(s.messages, 5, "system and the side branch are not counted");

        let turns = transcript_path(&path, s).unwrap();
        let roles: Vec<Role> = turns.iter().map(|t| t.role).collect();
        assert_eq!(
            roles,
            [
                Role::User,
                Role::Assistant,
                Role::Compaction,
                Role::User,
                Role::Assistant
            ]
        );
        assert_eq!(turns[0].text, "hello");
        assert_eq!(turns[1].text, "hi");
        assert_eq!(turns[2].text, "Earlier summary");
        let info = turns[2].compaction.as_ref().unwrap();
        assert_eq!(info.method.as_deref(), Some("handoff"));
        assert_eq!((info.tokens_before, info.tokens_after), (100, 20));
        assert!(
            turns[3]
                .text
                .contains("[attached: https://example.com/a.png]")
        );
        assert!(!turns.iter().any(|t| t.text.contains("abandoned branch")));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn reads_databases_from_before_compaction_columns() {
        let path = temp_db("old");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversations (
                 id TEXT PRIMARY KEY, title TEXT NOT NULL, model TEXT NOT NULL,
                 created_ms INTEGER NOT NULL, tip_id TEXT);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, parent_id TEXT,
                 role TEXT NOT NULL, content TEXT NOT NULL, reasoning TEXT, model TEXT,
                 input_tokens INTEGER, output_tokens INTEGER, duration_ms INTEGER,
                 created_ms INTEGER NOT NULL);
             INSERT INTO conversations VALUES ('c1', 'Old chat', 'm', 1000, 'a1');
             INSERT INTO messages (id, conversation_id, parent_id, role, content, created_ms)
               VALUES ('u1', 'c1', NULL, 'user', 'old question', 2000),
                      ('a1', 'c1', 'u1', 'assistant', 'old answer', 3000);",
        )
        .unwrap();
        drop(conn);

        let sessions = scan_path(&path).unwrap();
        assert_eq!(sessions.len(), 1);
        let turns = transcript_path(&path, &sessions[0]).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].text, "old question");
        assert_eq!(turns[1].text, "old answer");
        std::fs::remove_file(&path).unwrap();
    }
}
