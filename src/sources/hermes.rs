//! Hermes agent: the `sessions` and `messages` tables of `~/.hermes/state.db`.
//! Resumed with `hermes --resume <id>` (hermes restores the working directory itself).

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use anyhow::Result;
use rusqlite::Connection;

use super::{open_db, titleize, tool_line};
use crate::model::{Agent, Role, Session, Turn};

pub(super) fn db() -> PathBuf {
    std::env::var_os("HERMES_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| super::home().join(".hermes"))
        .join("state.db")
}

pub fn scan() -> Result<Vec<Session>> {
    let path = db();
    if !path.exists() {
        return Ok(vec![]);
    }
    let conn = open_db(&path)?;
    scan_db(&conn, &path)
}

fn scan_db(conn: &Connection, path: &Path) -> Result<Vec<Session>> {
    // Older Hermes versions omit some of the session metadata.
    let mut schema = conn.prepare("SELECT name FROM pragma_table_info('sessions')")?;
    let columns: HashSet<String> = schema
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let column = |name: &'static str| if columns.contains(name) { name } else { "NULL" };
    let title = column("title");
    let display = column("display_name");
    let cwd = column("cwd");
    let branch = column("git_branch");
    let activity = column("last_activity_at");
    let hidden = column("hidden");
    let mut stmt = conn.prepare(&format!(
        "SELECT s.id, {title}, {display}, {cwd}, {branch}, s.model, s.message_count,
                COALESCE({activity}, s.ended_at, s.started_at),
                (SELECT content FROM messages m WHERE m.session_id = s.id AND m.role = 'user'
                   ORDER BY m.id LIMIT 1)
           FROM sessions s
          WHERE COALESCE({hidden}, 0) = 0 AND COALESCE(s.message_count, 0) > 0",
    ))?;
    let rows = stmt.query_map([], |r| {
        let title: Option<String> = r.get(1)?;
        let display: Option<String> = r.get(2)?;
        let first: Option<String> = r.get(8)?;
        let first = first.map(|f| titleize(&f)).unwrap_or_default();
        let title = title
            .filter(|t| !t.trim().is_empty())
            .or_else(|| display.filter(|t| !t.trim().is_empty()))
            .map(|t| titleize(&t));
        Ok(Session {
            agent: Agent::Hermes,
            id: r.get(0)?,
            prompt: if title.is_some() {
                first.clone()
            } else {
                String::new()
            },
            title: title.unwrap_or(first),
            cwd: r.get::<_, Option<String>>(3)?.map(PathBuf::from),
            branch: r.get(4)?,
            model: r.get(5)?,
            messages: r.get::<_, Option<i64>>(6)?.unwrap_or(0) as usize,
            updated: r.get::<_, Option<f64>>(7)?.unwrap_or(0.0) as i64,
            path: Some(path.to_path_buf()),
            ghost: false,
        })
    })?;
    Ok(rows.flatten().collect())
}

pub fn transcript(s: &Session) -> Result<Vec<Turn>> {
    let path = s.path.clone().unwrap_or_else(db);
    let conn = open_db(&path)?;
    let mut stmt = conn.prepare(
        "SELECT role, content, tool_name, tool_calls FROM messages WHERE session_id = ?1
          ORDER BY timestamp, id",
    )?;
    let rows = stmt.query_map([&s.id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut turns = Vec::new();
    for (role, content, _tool, calls) in rows.flatten() {
        match role.as_str() {
            "user" => turns.push(Turn::new(Role::User, content)),
            "assistant" => {
                turns.push(Turn::new(Role::Assistant, content));
                if let Some(calls) = calls
                    && let Ok(serde_json::Value::Array(calls)) = serde_json::from_str(&calls)
                {
                    for c in calls {
                        let f = c.get("function").unwrap_or(&c);
                        let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                        turns.push(Turn::new(Role::Tool, tool_line(name, f.get("arguments"))));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(turns)
}
