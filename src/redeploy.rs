//! Opening a session with an agent, including one it didn't come from, or one its agent has
//! since deleted (a ghost, kept by `crate::archive`). Four ways, best first:
//!
//! - **resume**: the session's own agent still has it.
//! - **restore**: a ghost whose agent kept it in a file of its own: the archived file goes back
//!   where it was, then the agent resumes it as usual.
//! - **native**: the conversation is written as a new session in the target agent's own format
//!   (Claude Code, pi, oh-my-pi, sparkle), which then resumes it with the whole history in
//!   context.
//! - **handoff**: for agents whose sessions seance can't write, the conversation goes to a
//!   Markdown file and the agent starts a new session with it (sparkle gets it attached with
//!   `-f`, since it has no tools to read a path).
//!
//! A `Compact` mode can reduce the conversation locally (reusing a sparkle summary, or applying
//! `shake`/`trim`) before writing it. seance never changes another program's existing files: it
//! only adds new session files, or new conversation rows in sparkle's database.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::{
    compact::Compact,
    config::Config,
    launch::{self, Plan},
    model::{Agent, Role, Session, Turn},
    sources,
    text::{iso_ms, tilde},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Resume,
    Restore,
    Native,
    Handoff,
}

impl How {
    pub fn label(self) -> &'static str {
        match self {
            How::Resume => "resume",
            How::Restore => "restore",
            How::Native => "full history",
            How::Handoff => "handoff file",
        }
    }
}

/// Agents seance can write sessions for.
fn native(a: Agent) -> bool {
    matches!(a, Agent::Claude | Agent::Pi | Agent::Omp | Agent::Sparkle)
}

/// The arguments that start `a` interactively with `prompt` as the first message, for agents
/// that take one.
fn prompt_args(a: Agent, prompt: String) -> Option<Vec<String>> {
    Some(match a {
        Agent::Claude | Agent::Codex | Agent::Fx | Agent::Pi | Agent::Omp => vec![prompt],
        Agent::Opencode => vec!["--prompt".into(), prompt],
        Agent::Hermes => vec!["chat".into(), "--query".into(), prompt],
        Agent::Agy => vec!["-i".into(), prompt],
        _ => return None,
    })
}

/// How `s` would be opened with `target`, or None if it can't be.
pub fn how(s: &Session, target: Agent, has_raw: bool) -> Option<How> {
    if target == s.agent {
        if !s.ghost {
            return Some(How::Resume);
        }
        if has_raw && s.path.as_ref().is_some_and(|p| !p.exists()) {
            return Some(How::Restore);
        }
    }
    if native(target) {
        Some(How::Native)
    } else if prompt_args(target, String::new()).is_some() {
        Some(How::Handoff)
    } else {
        None
    }
}

/// Agents that can open `s`, with how.
pub fn targets(s: &Session) -> Vec<(Agent, How)> {
    let has_raw = s.ghost && has_raw(s);
    Agent::ALL
        .into_iter()
        .filter_map(|a| how(s, a, has_raw).map(|h| (a, h)))
        .collect()
}

fn has_raw(s: &Session) -> bool {
    crate::archive::Archive::open()
        .and_then(|a| a.raw(s.agent, &s.id))
        .is_ok_and(|r| r.is_some())
}

/// Prepares `s` to be opened with `target` (writing whatever files that takes) and returns
/// the command to run and how it was done.
pub fn open(
    cfg: &Config,
    s: &Session,
    target: Agent,
    fallback: &Path,
    compact: Compact,
) -> Result<(Plan, How)> {
    let raw = if s.ghost && target == s.agent {
        crate::archive::Archive::open()?.raw(s.agent, &s.id)?
    } else {
        None
    };
    let Some(how) = how(s, target, raw.is_some()) else {
        bail!(
            "seance can't hand a conversation to {} (it neither resumes files seance can \
             write nor takes a first prompt)",
            target.key()
        );
    };
    let dir = launch::session_dir(s, fallback);
    let plan = match how {
        How::Resume => launch::resume(cfg, s, fallback),
        How::Restore => {
            let path = s.path.as_ref().context("no path to restore to")?;
            let bytes = raw.context("no archived file")?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            write_new(path, &bytes)?;
            crate::syslog::info(&format!("restored {}", path.display()));
            let mut back = s.clone();
            back.ghost = false;
            launch::resume(cfg, &back, fallback)
        }
        How::Native => {
            let turns = compact.apply(&sources::raw_transcript(s)?);
            if target == Agent::Sparkle {
                match write_sparkle(s, &turns, &dir) {
                    Ok(new) => {
                        crate::syslog::info(&format!(
                            "wrote sparkle session {} from {} {}",
                            new.id,
                            s.agent.key(),
                            s.id
                        ));
                        launch::resume(cfg, &new, &dir)
                    }
                    Err(e) => {
                        // No usable sparkle database: fall back to a transcript attached with -f.
                        crate::syslog::info(&format!(
                            "could not write a sparkle session ({e:#}); handing off"
                        ));
                        return handoff(cfg, s, target, &turns, &dir);
                    }
                }
            } else {
                let new = match target {
                    Agent::Claude => write_claude(s, &turns, &dir)?,
                    Agent::Pi | Agent::Omp => write_pilike(target, s, &turns, &dir)?,
                    _ => unreachable!(),
                };
                crate::syslog::info(&format!(
                    "wrote {} session {} from {} {}",
                    target.key(),
                    new.id,
                    s.agent.key(),
                    s.id
                ));
                launch::resume(cfg, &new, &dir)
            }
        }
        How::Handoff => {
            let turns = compact.apply(&sources::raw_transcript(s)?);
            return handoff(cfg, s, target, &turns, &dir);
        }
    };
    Ok((plan, how))
}

/// Starts `target` on a handoff transcript. Sparkle has no tools to read a file, so its
/// transcript is attached to the first message with `-f`.
fn handoff(
    cfg: &Config,
    s: &Session,
    target: Agent,
    turns: &[Turn],
    dir: &Path,
) -> Result<(Plan, How)> {
    let file = write_handoff(s, turns)?;
    let mut plan = launch::new(cfg, target, dir);
    if target == Agent::Sparkle {
        let prompt = format!(
            "This continues an earlier conversation I had with {} (session {}). Its \
             transcript is attached. Tell me in a few lines where we left off and wait \
             for what I say next.",
            s.agent.describe(),
            s.id
        );
        plan.args
            .extend(["-f".to_string(), file.display().to_string(), prompt]);
    } else {
        let prompt = format!(
            "This continues an earlier conversation I had with {} (session {}). Its \
             transcript is in {}. Read it, then tell me in a few lines where we left off \
             and wait for what I say next.",
            s.agent.describe(),
            s.id,
            file.display()
        );
        plan.args
            .extend(prompt_args(target, prompt).unwrap_or_default());
    }
    Ok((plan, How::Handoff))
}

/// Creates `path` with `bytes`; never replaces an existing file.
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    f.write_all(bytes)?;
    Ok(())
}

fn uuid4() -> String {
    let mut b = [0u8; 16];
    if fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .is_err()
    {
        // Not random, but unique enough for one machine.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            ^ ((std::process::id() as u128) << 64);
        b = t.to_le_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

pub const NOTE: &str = "[seance: this conversation was moved here from";

fn note(s: &Session) -> String {
    format!(
        "{NOTE} {} (session {}). Tool calls from there are shown as [tool: …] notes: \
         a record of what was run, not a format to use.]",
        s.agent.describe(),
        s.id
    )
}

/// The conversation as alternating user / assistant messages, starting with the user: tool
/// calls become bracketed notes in the assistant's message, and a first note says where the
/// conversation came from (so the model reads the notes as a record, not a format to copy).
fn chat(s: &Session, turns: &[Turn]) -> Vec<(Role, String)> {
    let mut out: Vec<(Role, String)> = vec![(Role::User, note(s))];
    for t in turns {
        let (role, text) = match t.role {
            // Moved before: the new note replaces the old one.
            Role::User if t.text.starts_with(NOTE) => (
                Role::User,
                t.text
                    .split_once("]\n\n")
                    .map(|(_, rest)| rest.to_string())
                    .unwrap_or_default(),
            ),
            Role::User => (Role::User, t.text.clone()),
            Role::Assistant => (Role::Assistant, t.text.clone()),
            Role::Tool => (
                Role::Assistant,
                t.text
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| format!("[tool: {}]", l.trim()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            Role::Compaction => (
                Role::User,
                format!("{}\n\n{}", sources::sparkle::SUMMARY_HEADER, t.text),
            ),
            Role::Info => continue,
        };
        match out.last_mut() {
            Some((r, prev)) if *r == role => {
                prev.push_str("\n\n");
                prev.push_str(&text);
            }
            _ => out.push((role, text)),
        }
    }
    out
}

/// Like [`chat`], but keeps compaction entries as sparkle's own summary rows.
fn sparkle_chat(s: &Session, turns: &[Turn]) -> Vec<Turn> {
    let mut out: Vec<Turn> = vec![Turn::new(Role::User, note(s))];
    for t in turns {
        let next = match t.role {
            Role::User if t.text.starts_with(NOTE) => Turn::new(
                Role::User,
                t.text
                    .split_once("]\n\n")
                    .map(|(_, rest)| rest.to_string())
                    .unwrap_or_default(),
            ),
            Role::User | Role::Assistant => t.clone(),
            Role::Tool => Turn::new(
                Role::Assistant,
                t.text
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| format!("[tool: {}]", l.trim()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            Role::Compaction => {
                out.push(t.clone());
                continue;
            }
            Role::Info => continue,
        };
        match out.last_mut() {
            Some(prev)
                if prev.role == next.role && matches!(next.role, Role::User | Role::Assistant) =>
            {
                prev.text.push_str("\n\n");
                prev.text.push_str(&next.text);
            }
            _ => out.push(next),
        }
    }
    out
}

/// Claude Code's folder for sessions run in `cwd`.
fn claude_project(cwd: &Path) -> String {
    cwd.display()
        .to_string()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn session_for(agent: Agent, id: String, s: &Session, dir: &Path, path: PathBuf) -> Session {
    Session {
        agent,
        id,
        title: s.title.clone(),
        prompt: String::new(),
        cwd: Some(dir.to_path_buf()),
        updated: crate::text::now(),
        messages: 0,
        model: None,
        branch: None,
        path: Some(path),
        ghost: false,
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Message timestamps: one second apart, ending now.
fn clock(n: usize) -> impl FnMut() -> (String, i64) {
    let mut t = now_ms() - n as i64 * 1000;
    move || {
        t += 1000;
        (iso_ms(t), t)
    }
}

fn jsonl(lines: &[Value]) -> String {
    let mut out = String::new();
    for l in lines {
        out.push_str(&l.to_string());
        out.push('\n');
    }
    out
}

fn write_claude(s: &Session, turns: &[Turn], dir: &Path) -> Result<Session> {
    let id = uuid4();
    let cwd = dir.display().to_string();
    let msgs = chat(s, turns);
    let mut tick = clock(msgs.len());
    let mut lines = Vec::with_capacity(msgs.len() + 1);
    let mut parent = Value::Null;
    for (i, (role, text)) in msgs.iter().enumerate() {
        let uuid = uuid4();
        let (ts, _) = tick();
        let (kind, message) = match role {
            Role::User => ("user", json!({ "role": "user", "content": text })),
            _ => (
                "assistant",
                json!({
                    "id": format!("msg_seance_{i:05}"),
                    "type": "message",
                    "role": "assistant",
                    "model": s.model.clone().unwrap_or_else(|| s.agent.key().to_string()),
                    "content": [{ "type": "text", "text": text }],
                    "stop_reason": "end_turn",
                    "stop_sequence": null,
                    "usage": { "input_tokens": 0, "output_tokens": 0 },
                }),
            ),
        };
        lines.push(json!({
            "parentUuid": parent,
            "isSidechain": false,
            "userType": "external",
            "cwd": cwd,
            "sessionId": id,
            "type": kind,
            "message": message,
            "uuid": uuid,
            "timestamp": ts,
        }));
        parent = Value::String(uuid);
    }
    lines.push(json!({
        "type": "custom-title",
        "customTitle": s.title,
        "sessionId": id,
    }));
    let folder = crate::sources::claude_root().join(claude_project(dir));
    fs::create_dir_all(&folder)?;
    let path = folder.join(format!("{id}.jsonl"));
    write_new(&path, jsonl(&lines).as_bytes())?;
    Ok(session_for(Agent::Claude, id, s, dir, path))
}

fn write_pilike(agent: Agent, s: &Session, turns: &[Turn], dir: &Path) -> Result<Session> {
    let id = uuid4();
    let msgs = chat(s, turns);
    let mut tick = clock(msgs.len() + 2);
    let (start, _) = tick();
    let mut lines = Vec::with_capacity(msgs.len() + 2);
    if agent == Agent::Omp {
        // omp rewrites this line in place, so it is padded like omp's own.
        let mut title =
            json!({ "type": "title", "v": 1, "title": s.title, "updatedAt": start, "pad": "" });
        let pad = 256usize.saturating_sub(title.to_string().len());
        title["pad"] = json!(" ".repeat(pad));
        lines.push(title);
    }
    lines.push(json!({
        "type": "session", "version": 3, "id": id, "timestamp": start, "cwd": dir.display().to_string(),
    }));
    // The model the agent would pick itself: pi and omp restore a session's model on resume,
    // and omp refuses one it doesn't know.
    let (provider, model) = default_model(agent).unwrap_or_else(|| {
        let m = s.model.clone().unwrap_or_else(|| s.agent.key().to_string());
        ("seance".to_string(), m)
    });
    let mut parent = Value::Null;
    for (role, text) in &msgs {
        let mid = uuid4()[..8].to_string();
        let (ts, ms) = tick();
        let content = json!([{ "type": "text", "text": text }]);
        let message = match role {
            Role::User => json!({ "role": "user", "content": content, "timestamp": ms }),
            _ => json!({
                "role": "assistant",
                "content": content,
                "api": "openai-completions",
                "provider": provider,
                "model": model,
                "usage": {
                    "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 },
                },
                "stopReason": "stop",
                "timestamp": ms,
            }),
        };
        lines.push(json!({
            "type": "message", "id": mid, "parentId": parent, "timestamp": ts, "message": message,
        }));
        parent = Value::String(mid);
    }
    if agent == Agent::Pi {
        // pi's session name (as `/name` sets it), shown instead of the first message.
        let (ts, _) = tick();
        lines.push(json!({
            "type": "session_info", "id": uuid4()[..8].to_string(), "parentId": parent,
            "timestamp": ts, "name": s.title,
        }));
    }
    let folder = crate::sources::pilike_root(agent).join(pilike_folder(agent, dir));
    fs::create_dir_all(&folder)?;
    let path = folder.join(format!("{}_{id}.jsonl", start.replace([':', '.'], "-")));
    write_new(&path, jsonl(&lines).as_bytes())?;
    Ok(session_for(agent, id, s, dir, path))
}

/// Writes the conversation into sparkle's database as a new conversation.
fn write_sparkle(s: &Session, turns: &[Turn], dir: &Path) -> Result<Session> {
    write_sparkle_at(
        &sources::sparkle::db(),
        s,
        turns,
        dir,
        &sources::sparkle::default_model(),
    )
}

fn write_sparkle_at(
    db: &Path,
    s: &Session,
    turns: &[Turn],
    dir: &Path,
    model: &str,
) -> Result<Session> {
    use rusqlite::{Connection, OpenFlags};
    if !db.is_file() {
        bail!("sparkle's database is not at {} yet", db.display());
    }
    let mut conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open {}", db.display()))?;
    conn.busy_timeout(std::time::Duration::from_millis(500))?;
    let schema_ok = {
        let check = || -> rusqlite::Result<()> {
            conn.prepare("SELECT id, title, model, created_ms, tip_id FROM conversations LIMIT 0")?;
            conn.prepare(
                "SELECT id, conversation_id, parent_id, role, content, model, created_ms,
                        compacted_from, compaction_method, compaction_tokens_before,
                        compaction_tokens_after
                 FROM messages LIMIT 0",
            )?;
            Ok(())
        };
        check().is_ok()
    };
    if !schema_ok {
        bail!("sparkle's database schema is older than seance expects");
    }
    let msgs = sparkle_chat(s, turns);
    let id = ulid();
    let created_ms = now_ms();
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO conversations (id, title, model, created_ms, tip_id)
         VALUES (?1, ?2, ?3, ?4, NULL)",
        rusqlite::params![&id, &s.title, model, created_ms],
    )?;
    let mut parent: Option<String> = None;
    let mut tick = clock(msgs.len());
    for turn in &msgs {
        let mid = ulid();
        let (_, ms) = tick();
        match turn.role {
            Role::Compaction => {
                let meta = turn.compaction.as_ref();
                let method = meta
                    .and_then(|c| c.method.as_deref())
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .unwrap_or("summary");
                let body = format!("{}\n\n{}", sources::sparkle::SUMMARY_HEADER, turn.text);
                let (before, after) =
                    meta.map_or((0, 0), |c| (c.tokens_before as i64, c.tokens_after as i64));
                tx.execute(
                    "INSERT INTO messages (id, conversation_id, parent_id, role, content, model,
                                           created_ms, compacted_from, compaction_method,
                                           compaction_tokens_before, compaction_tokens_after)
                     VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8, ?9, ?10)",
                    rusqlite::params![
                        &mid,
                        &id,
                        parent.as_deref(),
                        "user",
                        &body,
                        ms,
                        parent.as_deref(),
                        method,
                        before,
                        after
                    ],
                )?;
            }
            _ => {
                let role = if turn.role == Role::User {
                    "user"
                } else {
                    "assistant"
                };
                let msg_model = (role == "assistant").then_some(model);
                tx.execute(
                    "INSERT INTO messages (id, conversation_id, parent_id, role, content, model,
                                           created_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        &mid,
                        &id,
                        parent.as_deref(),
                        role,
                        &turn.text,
                        msg_model,
                        ms
                    ],
                )?;
            }
        }
        parent = Some(mid);
    }
    let tip = parent.as_deref().context("nothing to write")?;
    tx.execute(
        "UPDATE conversations SET tip_id = ?2 WHERE id = ?1",
        rusqlite::params![&id, tip],
    )?;
    tx.commit()?;
    Ok(Session {
        agent: Agent::Sparkle,
        id,
        title: s.title.clone(),
        prompt: String::new(),
        cwd: Some(dir.to_path_buf()),
        updated: crate::text::now(),
        messages: msgs.len(),
        model: Some(model.to_string()),
        branch: None,
        path: Some(db.to_path_buf()),
        ghost: false,
    })
}

/// A lowercase ULID-like id: millisecond timestamp then 80 random bits, base32. Sparkle orders
/// conversations by id, so newer conversations sort after older ones.
fn ulid() -> String {
    const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
        & 0xffff_ffff_ffff;
    let mut random = [0u8; 10];
    if fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut random))
        .is_err()
    {
        let mut x = (ms << 16) ^ (std::process::id() as u64);
        for byte in &mut random {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *byte = x as u8;
        }
    }
    let mut low: u128 = 0;
    for byte in random {
        low = (low << 8) | u128::from(byte);
    }
    let value = (u128::from(ms) << 80) | low;
    let mut out = String::with_capacity(26);
    out.push(ALPHABET[((value >> 125) & 0x1f) as usize] as char);
    for i in (0..25).rev() {
        out.push(ALPHABET[((value >> (i * 5)) & 0x1f) as usize] as char);
    }
    out
}

/// The (provider, model) pi or omp starts new sessions with, from its settings.
fn default_model(agent: Agent) -> Option<(String, String)> {
    let home = crate::text::home()?;
    match agent {
        Agent::Pi => {
            let dir = std::env::var_os("PI_CODING_AGENT_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".pi/agent"));
            let v: Value =
                serde_json::from_slice(&fs::read(dir.join("settings.json")).ok()?).ok()?;
            Some((
                v.get("defaultProvider")?.as_str()?.to_string(),
                v.get("defaultModel")?.as_str()?.to_string(),
            ))
        }
        Agent::Omp => {
            // config.yml: `modelRoles:` then an indented `default: provider/model`.
            let text = fs::read_to_string(home.join(".omp/agent/config.yml")).ok()?;
            let mut in_roles = false;
            for line in text.lines() {
                if !line.starts_with([' ', '\t']) {
                    in_roles = line.trim_end() == "modelRoles:";
                } else if in_roles && let Some(v) = line.trim().strip_prefix("default:") {
                    let v = v.trim().trim_matches(['"', '\'']);
                    let (p, m) = v.split_once('/')?;
                    return Some((p.to_string(), m.to_string()));
                }
            }
            None
        }
        _ => None,
    }
}

/// pi names a session folder `--home-me-src--`; omp names it home-relative, `-src`.
fn pilike_folder(agent: Agent, dir: &Path) -> String {
    if agent == Agent::Omp {
        let home = crate::text::home().unwrap_or_default();
        let rel = dir.strip_prefix(&home).unwrap_or(dir);
        let rel = rel.display().to_string();
        format!("-{}", rel.trim_matches('/').replace('/', "-"))
    } else {
        let abs = dir.display().to_string();
        format!("--{}--", abs.trim_matches('/').replace('/', "-"))
    }
}

/// Where handoff transcripts go: `~/.local/share/seance/handoff/`.
fn handoff_dir() -> Result<PathBuf> {
    let base = crate::archive::path()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .context("no data directory")?;
    Ok(base.join("handoff"))
}

/// The conversation as Markdown for an agent to read, under [`handoff_dir`].
fn write_handoff(s: &Session, turns: &[Turn]) -> Result<PathBuf> {
    let mut md = format!("# {}\n\n", s.title);
    md.push_str(&format!(
        "An earlier session with {} (`{}` session `{}`), kept by seance.\n\n",
        s.agent.describe(),
        s.agent.key(),
        s.id
    ));
    if let Some(c) = &s.cwd {
        md.push_str(&format!("- Folder: `{}`\n", c.display()));
    }
    if let Some(m) = &s.model {
        md.push_str(&format!("- Model: {m}\n"));
    }
    md.push_str(&format!("- Last active: {}\n\n", iso_ms(s.updated * 1000)));
    md.push_str("Tool calls are listed as one-line summaries; their output was not kept.\n");
    for t in turns {
        let who = match t.role {
            Role::User => "User".to_string(),
            Role::Assistant => s.agent.describe().to_string(),
            Role::Tool => "Tool calls".to_string(),
            Role::Info => "Note".to_string(),
            Role::Compaction => match t
                .compaction
                .as_ref()
                .and_then(|c| c.method.as_deref())
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                Some(m) => format!("Compacted ({m})"),
                None => "Compacted".to_string(),
            },
        };
        md.push_str(&format!("\n## {who}\n\n"));
        if t.role == Role::Tool {
            for l in t.text.lines().filter(|l| !l.trim().is_empty()) {
                md.push_str(&format!("- `{}`\n", l.trim().replace('`', "'")));
            }
        } else {
            md.push_str(t.text.trim());
            md.push('\n');
        }
    }
    let dir = handoff_dir()?;
    crate::archive::create_private_dir(&dir)?;
    let safe: String =
        s.id.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
    let path = dir.join(format!("{}-{safe}.md", s.agent.key()));
    {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("create {}", path.display()))?;
        f.write_all(md.as_bytes())?;
    }
    Ok(path)
}

/// A one-line account of what [`open`] did, for the footer or the terminal.
pub fn describe(s: &Session, target: Agent, how: How, plan: &Plan, compact: Compact) -> String {
    let note = if compact.on() && matches!(how, How::Native | How::Handoff) {
        format!(" · {}", compact.label())
    } else {
        String::new()
    };
    match how {
        How::Resume => format!("resuming {} {}", s.agent.key(), s.id),
        How::Restore => format!(
            "restored {} from seance's archive",
            s.path.as_deref().map(tilde).unwrap_or_default()
        ),
        How::Native => format!(
            "wrote {} as a new {} session{}",
            s.agent.key(),
            target.key(),
            note
        ),
        How::Handoff => {
            format!(
                "{} starts with the transcript of {} {} in {}",
                target.key(),
                s.agent.key(),
                s.id,
                tilde(&plan.cwd)
            ) + &note
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Compaction;

    fn s() -> Session {
        Session {
            agent: Agent::Codex,
            id: "abc".into(),
            title: "t".into(),
            prompt: String::new(),
            cwd: None,
            updated: 0,
            messages: 0,
            model: None,
            branch: None,
            path: None,
            ghost: false,
        }
    }

    #[test]
    fn chat_alternates_and_folds_tools() {
        let turns = vec![
            Turn::new(Role::Assistant, "hello"),
            Turn::new(Role::User, "do it"),
            Turn::new(Role::Assistant, "ok"),
            Turn::new(Role::Tool, "bash  ls\nread  x.rs"),
            Turn::new(Role::Info, "model → y"),
            Turn::new(Role::Assistant, "done"),
        ];
        let c = chat(&s(), &turns);
        let roles: Vec<Role> = c.iter().map(|m| m.0).collect();
        assert_eq!(
            roles,
            [Role::User, Role::Assistant, Role::User, Role::Assistant]
        );
        assert!(c[0].1.starts_with(NOTE));
        // Moving it again keeps one note.
        let again: Vec<Turn> = c.iter().map(|(r, t)| Turn::new(*r, t.clone())).collect();
        let c2 = chat(&s(), &again);
        assert_eq!(c2.len(), c.len());
        assert_eq!(c2[0].1.matches(NOTE).count(), 1);
        assert_eq!(c[3].1, "ok\n\n[tool: bash  ls]\n[tool: read  x.rs]\n\ndone");
    }

    #[test]
    fn compaction_turns_survive_moves() {
        let turns = vec![
            Turn::new(Role::User, "hello"),
            Turn::new(Role::Assistant, "hi"),
            Turn::summary(
                "Earlier summary",
                Compaction {
                    method: Some("handoff".into()),
                    tokens_before: 200,
                    tokens_after: 30,
                },
            ),
            Turn::new(Role::User, "next"),
        ];
        let c = chat(&s(), &turns);
        let summary = c
            .iter()
            .find(|(role, text)| {
                *role == Role::User && text.contains("Summary of the earlier conversation")
            })
            .expect("summary travels as a user note");
        assert!(summary.1.contains("Earlier summary"));

        let sparkle = sparkle_chat(&s(), &turns);
        let info = sparkle
            .iter()
            .find(|t| t.role == Role::Compaction)
            .and_then(|t| t.compaction.as_ref())
            .expect("sparkle keeps the compaction row");
        assert_eq!(info.method.as_deref(), Some("handoff"));
        assert_eq!((info.tokens_before, info.tokens_after), (200, 30));
    }

    #[test]
    fn folder_names_match_the_agents() {
        assert_eq!(
            claude_project(Path::new("/home/me/Documents/code/seance")),
            "-home-me-Documents-code-seance"
        );
        assert_eq!(
            pilike_folder(Agent::Pi, Path::new("/home/kelsey")),
            "--home-kelsey--"
        );
        assert_eq!(pilike_folder(Agent::Omp, Path::new("/tmp")), "-tmp");
        assert_eq!(uuid4().len(), 36);
    }

    #[test]
    fn who_can_open_what() {
        let mut g = s();
        assert_eq!(how(&g, Agent::Codex, false), Some(How::Resume));
        assert_eq!(how(&g, Agent::Claude, false), Some(How::Native));
        assert_eq!(how(&g, Agent::Sparkle, false), Some(How::Native));
        assert_eq!(how(&g, Agent::Opencode, false), Some(How::Handoff));
        assert_eq!(how(&g, Agent::Hermes, false), Some(How::Handoff));
        g.agent = Agent::Sparkle;
        assert_eq!(how(&g, Agent::Sparkle, false), Some(How::Resume));
        g.agent = Agent::Hermes;
        assert_eq!(how(&g, Agent::Hermes, false), Some(How::Resume));
        g.ghost = true;
        assert_eq!(how(&g, Agent::Hermes, false), Some(How::Handoff));
        g.agent = Agent::Codex;
        assert_eq!(how(&g, Agent::Goose, false), None);
        g.path = Some("/nonexistent/seance/x.jsonl".into());
        assert_eq!(how(&g, Agent::Codex, true), Some(How::Restore));
        // A ghost codex session without its file: codex gets the transcript instead.
        assert_eq!(how(&g, Agent::Codex, false), Some(How::Handoff));
        // A deleted sparkle conversation is written back as a new one.
        g.agent = Agent::Sparkle;
        g.ghost = true;
        assert_eq!(how(&g, Agent::Sparkle, false), Some(How::Native));
    }

    #[test]
    fn sparkle_ids_are_lowercase_ulids() {
        let a = ulid();
        let b = ulid();
        assert_eq!(a.len(), 26);
        assert!(
            a.chars()
                .all(|c| "0123456789abcdefghjkmnpqrstvwxyz".contains(c))
        );
        assert_ne!(a, b);
    }

    #[test]
    fn native_sparkle_write_round_trips_the_branch_and_compaction() {
        let path =
            std::env::temp_dir().join(format!("seance-redeploy-sparkle-{}.db", std::process::id()));
        let _ = fs::remove_file(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversations (
                 id TEXT PRIMARY KEY, title TEXT NOT NULL, model TEXT NOT NULL,
                 created_ms INTEGER NOT NULL, tip_id TEXT);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, parent_id TEXT,
                 role TEXT NOT NULL, content TEXT NOT NULL, reasoning TEXT, model TEXT,
                 input_tokens INTEGER, output_tokens INTEGER, duration_ms INTEGER,
                 created_ms INTEGER NOT NULL, compacted_from TEXT, compaction_method TEXT,
                 compaction_tokens_before INTEGER, compaction_tokens_after INTEGER);
             CREATE TABLE message_attachments (
                 id TEXT PRIMARY KEY, message_id TEXT NOT NULL, ord INTEGER NOT NULL,
                 kind TEXT NOT NULL, mime TEXT, data TEXT NOT NULL);",
        )
        .unwrap();
        drop(conn);
        let source = Session {
            agent: Agent::Claude,
            id: "src".into(),
            title: "Moved chat".into(),
            ..s()
        };
        let turns = vec![
            Turn::new(Role::User, "hello"),
            Turn::new(Role::Assistant, "hi"),
            Turn::summary(
                "Earlier summary",
                Compaction {
                    method: Some("handoff".into()),
                    tokens_before: 100,
                    tokens_after: 20,
                },
            ),
            Turn::new(Role::User, "next"),
        ];
        let dir = Path::new("/tmp");
        let new = write_sparkle_at(&path, &source, &turns, dir, "test-model").unwrap();
        assert_eq!(new.agent, Agent::Sparkle);
        assert_eq!(new.title, "Moved chat");
        assert_eq!(new.model.as_deref(), Some("test-model"));

        let sessions = sources::sparkle::scan_path(&path).unwrap();
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.id, new.id);
        assert_eq!(s.title, "Moved chat");
        assert_eq!(s.prompt, "hello");
        assert_eq!(s.model.as_deref(), Some("test-model"));
        let read = sources::sparkle::transcript_path(&path, s).unwrap();
        let roles: Vec<Role> = read.iter().map(|t| t.role).collect();
        assert!(roles.contains(&Role::Compaction));
        let info = read
            .iter()
            .find(|t| t.role == Role::Compaction)
            .and_then(|t| t.compaction.as_ref())
            .unwrap();
        assert_eq!(info.method.as_deref(), Some("handoff"));
        assert_eq!((info.tokens_before, info.tokens_after), (100, 20));
        assert_eq!(read.last().unwrap().text, "next");
        std::fs::remove_file(&path).unwrap();
    }
}
