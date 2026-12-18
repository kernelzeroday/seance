//! seance's own copy of every session it has seen, so a conversation outlives the agent's
//! logs. `~/.local/share/seance/archive.db` (an SQLite file, private to the user) keeps, per
//! session:
//!
//! - its details (the [`Session`] as JSON),
//! - its conversation in seance's portable form (the turns `seance show` prints), which any
//!   agent can be handed again (see `crate::redeploy`),
//! - for agents that keep one file per session, that file byte for byte, so the agent can get
//!   its own session back exactly as it was.
//!
//! Blobs are zstd-compressed. A session is re-archived only when it changed (its last activity,
//! message count or file size), and never replaced by an empty copy. Sessions the agent no
//! longer lists stay in the archive as ghosts: they are listed, previewed, searched and resumed
//! like any other (resuming restores them first).

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    model::{Agent, Session, Turn},
    sources,
};

/// zstd level: well into the flat part of the size curve while still fast.
const LEVEL: i32 = 9;
/// Session files larger than this are kept only in portable form.
const MAX_RAW: u64 = 512 * 1024 * 1024;

pub fn path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SEANCE_ARCHIVE") {
        return Some(PathBuf::from(p));
    }
    directories::BaseDirs::new().map(|d| d.data_dir().join("seance").join("archive.db"))
}

/// Whether the agent keeps each session in a file of its own, which can be restored as is.
fn file_per_session(a: Agent) -> bool {
    matches!(
        a,
        Agent::Claude | Agent::Codex | Agent::Pi | Agent::Omp | Agent::Tengu | Agent::Sd
    )
}

/// The session's own file, when it has one.
fn own_file(s: &Session) -> Option<&Path> {
    s.path.as_deref().filter(|_| file_per_session(s.agent))
}

/// What identifies a version of a session: last activity, message count and file size.
fn stamp(s: &Session) -> String {
    let size = own_file(s)
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    format!("{}:{}:{size}", s.updated, s.messages)
}

fn pack(bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(zstd::bulk::compress(bytes, LEVEL)?)
}

fn unpack(blob: &[u8]) -> Result<Vec<u8>> {
    Ok(zstd::stream::decode_all(blob)?)
}

pub struct Archive {
    db: Connection,
}

/// What a sync did.
#[derive(Debug, Default)]
pub struct Synced {
    /// Sessions archived (new or changed) this time.
    pub saved: usize,
    /// Sessions found missing from their agent this time.
    pub lost: usize,
}

#[derive(Debug, Default)]
pub struct Stats {
    pub sessions: usize,
    pub ghosts: usize,
    pub with_file: usize,
    /// Uncompressed and stored bytes of conversations and files.
    pub plain: u64,
    pub packed: u64,
    pub db_size: u64,
}

#[derive(Debug, Default)]
pub struct Imported {
    pub added: usize,
    pub skipped: usize,
    pub by_agent: HashMap<Agent, usize>,
}

impl Archive {
    pub fn open() -> Result<Archive> {
        let path = path().context("no data directory")?;
        Self::open_at(&path)
    }

    pub fn open_at(path: &Path) -> Result<Archive> {
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        if !path.exists() {
            // Conversations hold whatever passed through them: keep the file to the user.
            use std::os::unix::fs::OpenOptionsExt;
            let _ = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path);
        }
        let db = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                agent    TEXT NOT NULL,
                id       TEXT NOT NULL,
                meta     TEXT NOT NULL,      -- the Session as JSON
                stamp    TEXT NOT NULL,      -- what it was archived at (see stamp())
                turns    BLOB NOT NULL,      -- zstd(JSON [Turn]), the portable conversation
                nturns   INTEGER NOT NULL,
                raw      BLOB,               -- zstd(the agent's own session file)
                plain    INTEGER NOT NULL,   -- uncompressed bytes of turns + raw
                first    INTEGER NOT NULL,   -- unix seconds first archived
                saved    INTEGER NOT NULL,   -- unix seconds last archived
                gone     INTEGER,            -- unix seconds the agent stopped listing it
                PRIMARY KEY (agent, id)
            ) WITHOUT ROWID;
            PRAGMA user_version = 1;",
        )?;
        Ok(Archive { db })
    }

    /// Archives the sessions that are new or changed, and records which sessions of the
    /// `scanned` agents (those whose scan succeeded) have disappeared or come back.
    /// `live` must hold every session of those agents.
    pub fn sync(&mut self, live: &[Session], scanned: &[Agent]) -> Result<Synced> {
        let mut known: HashMap<(String, String), (String, usize, bool)> = HashMap::new();
        {
            let mut q = self
                .db
                .prepare("SELECT agent, id, stamp, nturns, gone IS NOT NULL FROM sessions")?;
            let rows = q.query_map([], |r| {
                Ok((
                    (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                    (r.get(2)?, r.get::<_, i64>(3)? as usize, r.get(4)?),
                ))
            })?;
            for row in rows {
                let (k, v) = row?;
                known.insert(k, v);
            }
        }
        let live: Vec<&Session> = live.iter().filter(|s| !s.ghost).collect();
        let stale: Vec<(&Session, String)> = live
            .iter()
            .map(|s| (*s, stamp(s)))
            .filter(|(s, st)| {
                known
                    .get(&(s.agent.key().to_string(), s.id.clone()))
                    .is_none_or(|(old, _, _)| old != st)
            })
            .collect();
        let packed = pack_all(&stale);
        let now = crate::text::now();
        let tx = self.db.transaction()?;
        let mut saved = 0;
        for p in packed {
            let k = (p.session.agent.key().to_string(), p.session.id.clone());
            // A reader that suddenly finds nothing must not wipe a good copy.
            if p.nturns == 0 && known.get(&k).is_some_and(|(_, n, _)| *n > 0) {
                continue;
            }
            tx.execute(
                "INSERT INTO sessions (agent, id, meta, stamp, turns, nturns, raw, plain, first, saved, gone)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, NULL)
                 ON CONFLICT (agent, id) DO UPDATE SET
                    meta = ?3, stamp = ?4, turns = ?5, nturns = ?6,
                    raw = coalesce(?7, raw), plain = ?8, saved = ?9, gone = NULL",
                params![
                    k.0,
                    k.1,
                    serde_json::to_string(p.session)?,
                    p.stamp,
                    p.turns,
                    p.nturns as i64,
                    p.raw,
                    p.plain as i64,
                    now
                ],
            )?;
            saved += 1;
        }
        // Which sessions the scanned agents no longer list, and which came back.
        let here: HashSet<(String, String)> = live
            .iter()
            .map(|s| (s.agent.key().to_string(), s.id.clone()))
            .collect();
        let scanned: HashSet<&str> = scanned.iter().map(|a| a.key()).collect();
        let mut lost = 0;
        for ((agent, id), (_, _, gone)) in &known {
            let k = (agent.clone(), id.clone());
            if here.contains(&k) {
                if *gone {
                    tx.execute(
                        "UPDATE sessions SET gone = NULL WHERE agent = ?1 AND id = ?2",
                        params![agent, id],
                    )?;
                }
            } else if !gone && scanned.contains(agent.as_str()) {
                tx.execute(
                    "UPDATE sessions SET gone = ?3 WHERE agent = ?1 AND id = ?2",
                    params![agent, id, now],
                )?;
                lost += 1;
            }
        }
        tx.commit()?;
        Ok(Synced { saved, lost })
    }

    /// Imports sessions read from another machine's logs as archive-only ghosts. Sessions
    /// already in the archive (same agent and id) and sessions with no readable turns are
    /// skipped. Imported metadata keeps no local file path, so `seance open ... --with AGENT`
    /// writes a fresh local session instead of trying to restore the old machine's path.
    pub fn import(&mut self, sessions: &[Session]) -> Result<Imported> {
        let mut known: HashSet<(String, String)> = HashSet::new();
        {
            let mut q = self.db.prepare("SELECT agent, id FROM sessions")?;
            let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                known.insert(row?);
            }
        }
        let mut fresh: Vec<&Session> = Vec::new();
        let mut skipped = 0usize;
        for s in sessions {
            let k = (s.agent.key().to_string(), s.id.clone());
            if known.contains(&k) {
                skipped += 1;
                continue;
            }
            known.insert(k);
            fresh.push(s);
        }
        let stamps: Vec<(&Session, String)> = fresh.iter().map(|s| (*s, stamp(s))).collect();
        let packed = pack_all(&stamps);
        skipped += fresh.len().saturating_sub(packed.len());
        let now = crate::text::now();
        let tx = self.db.transaction()?;
        let mut out = Imported {
            added: 0,
            skipped,
            by_agent: HashMap::new(),
        };
        for p in packed {
            if p.nturns == 0 {
                out.skipped += 1;
                continue;
            }
            let mut meta = p.session.clone();
            meta.path = None;
            meta.ghost = false;
            let meta_stamp = stamp(&meta);
            tx.execute(
                "INSERT INTO sessions (agent, id, meta, stamp, turns, nturns, raw, plain, first, saved, gone)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?9)",
                params![
                    meta.agent.key(),
                    meta.id,
                    serde_json::to_string(&meta)?,
                    meta_stamp,
                    p.turns,
                    p.nturns as i64,
                    p.raw,
                    p.plain as i64,
                    now
                ],
            )?;
            out.added += 1;
            *out.by_agent.entry(meta.agent).or_default() += 1;
        }
        tx.commit()?;
        Ok(out)
    }

    /// Every archived session's details, `ghost` unset.
    pub fn sessions(&self) -> Result<Vec<Session>> {
        let mut q = self.db.prepare("SELECT meta FROM sessions")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for meta in rows {
            if let Ok(mut s) = serde_json::from_str::<Session>(&meta?) {
                s.ghost = false;
                out.push(s);
            }
        }
        Ok(out)
    }

    /// The portable conversation of an archived session.
    pub fn turns(&self, agent: Agent, id: &str) -> Result<Vec<Turn>> {
        let blob: Vec<u8> = self
            .db
            .query_row(
                "SELECT turns FROM sessions WHERE agent = ?1 AND id = ?2",
                params![agent.key(), id],
                |r| r.get(0),
            )
            .optional()?
            .with_context(|| format!("{} {id} is not in seance's archive", agent.key()))?;
        Ok(serde_json::from_slice(&unpack(&blob)?)?)
    }

    /// The agent's own session file as archived, if it was.
    pub fn raw(&self, agent: Agent, id: &str) -> Result<Option<Vec<u8>>> {
        let blob: Option<Vec<u8>> = self
            .db
            .query_row(
                "SELECT raw FROM sessions WHERE agent = ?1 AND id = ?2",
                params![agent.key(), id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        blob.map(|b| unpack(&b)).transpose()
    }

    pub fn stats(&self) -> Result<Stats> {
        let mut st = self.db.query_row(
            "SELECT count(*), count(gone), count(raw),
                    coalesce(sum(plain), 0),
                    coalesce(sum(length(turns) + coalesce(length(raw), 0)), 0)
             FROM sessions",
            [],
            |r| {
                Ok(Stats {
                    sessions: r.get::<_, i64>(0)? as usize,
                    ghosts: r.get::<_, i64>(1)? as usize,
                    with_file: r.get::<_, i64>(2)? as usize,
                    plain: r.get::<_, i64>(3)? as u64,
                    packed: r.get::<_, i64>(4)? as u64,
                    db_size: 0,
                })
            },
        )?;
        st.db_size = path()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        Ok(st)
    }
}

pub fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("create {}", dir.display()))?;
    }
    Ok(())
}

struct Packed<'a> {
    session: &'a Session,
    stamp: String,
    turns: Vec<u8>,
    nturns: usize,
    raw: Option<Vec<u8>>,
    plain: usize,
}

/// Reads and compresses sessions in parallel.
fn pack_all<'a>(stale: &[(&'a Session, String)]) -> Vec<Packed<'a>> {
    let next = AtomicUsize::new(0);
    let out = Mutex::new(Vec::with_capacity(stale.len()));
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(stale.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((s, st)) = stale.get(i) else { break };
                    match pack_one(s, st) {
                        Ok(p) => {
                            if let Ok(mut o) = out.lock() {
                                o.push(p);
                            }
                        }
                        Err(e) => crate::syslog::warning(&format!(
                            "archive {} {}: {e:#}",
                            s.agent.key(),
                            s.id
                        )),
                    }
                }
            });
        }
    });
    out.into_inner().unwrap_or_default()
}

fn pack_one<'a>(s: &'a Session, stamp: &str) -> Result<Packed<'a>> {
    let turns = sources::raw_transcript(s)?;
    let json = serde_json::to_vec(&turns)?;
    let raw = match own_file(s) {
        Some(p) if fs::metadata(p).is_ok_and(|m| m.len() <= MAX_RAW) => fs::read(p).ok(),
        _ => None,
    };
    Ok(Packed {
        session: s,
        stamp: stamp.to_string(),
        nturns: turns.len(),
        plain: json.len() + raw.as_ref().map_or(0, Vec::len),
        turns: pack(&json)?,
        raw: raw.as_deref().map(pack).transpose()?,
    })
}

/// Archived sessions of the `scanned` agents that are not among `live`, marked as ghosts.
pub fn ghosts(archived: Vec<Session>, live: &[Session], scanned: &[Agent]) -> Vec<Session> {
    let here: HashSet<(Agent, &str)> = live.iter().map(|s| (s.agent, s.id.as_str())).collect();
    archived
        .into_iter()
        .filter(|s| scanned.contains(&s.agent) && !here.contains(&(s.agent, s.id.as_str())))
        .map(|mut s| {
            s.ghost = true;
            s
        })
        .collect()
}

/// Archives `live` and returns the ghosts to list next to it. Problems are logged, not fatal:
/// listing sessions must work without the archive.
pub fn sync_and_haunt(live: &[Session], scanned: &[Agent]) -> Vec<Session> {
    let r = (|| -> Result<Vec<Session>> {
        let mut a = Archive::open()?;
        let r = a.sync(live, scanned)?;
        if r.saved + r.lost > 0 {
            crate::syslog::info(&format!(
                "archive: {} sessions saved, {} gone from their agent",
                r.saved, r.lost
            ));
        }
        Ok(ghosts(a.sessions()?, live, scanned))
    })();
    r.unwrap_or_else(|e| {
        crate::syslog::warning(&format!("archive: {e:#}"));
        vec![]
    })
}

/// The conversation of a ghost, from the archive.
pub fn ghost_turns(s: &Session) -> Result<Vec<Turn>> {
    Archive::open()?.turns(s.agent, &s.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Role;

    fn session(dir: &Path, id: &str, body: &str) -> Session {
        let p = dir.join(format!("{id}.jsonl"));
        fs::write(&p, body).unwrap();
        Session {
            agent: Agent::Claude,
            id: id.into(),
            title: "t".into(),
            prompt: String::new(),
            cwd: Some(dir.to_path_buf()),
            updated: 100,
            messages: 2,
            model: None,
            branch: None,
            path: Some(p),
            ghost: false,
        }
    }

    const BODY: &str = r#"{"type":"user","message":{"role":"user","content":"hello there"},"cwd":"/tmp","timestamp":"2026-11-26T00:00:01Z"}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"hi!"}]},"timestamp":"2026-11-26T00:00:02Z"}
"#;

    #[test]
    fn keeps_sessions_after_the_agent_deletes_them() {
        let dir = std::env::temp_dir().join(format!("seance-archive-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut a = Archive::open_at(&dir.join("a.db")).unwrap();
        let s = session(&dir, "s1", BODY);

        let r = a.sync(std::slice::from_ref(&s), &[Agent::Claude]).unwrap();
        assert_eq!(r.saved, 1);
        // Unchanged: nothing to do.
        assert_eq!(
            a.sync(std::slice::from_ref(&s), &[Agent::Claude])
                .unwrap()
                .saved,
            0
        );

        // The agent deletes it: still in the archive, as a ghost.
        fs::remove_file(s.path.as_ref().unwrap()).unwrap();
        let r = a.sync(&[], &[Agent::Claude]).unwrap();
        assert_eq!(r.lost, 1);
        let g = ghosts(a.sessions().unwrap(), &[], &[Agent::Claude]);
        assert_eq!(g.len(), 1);
        assert!(g[0].ghost);
        // An agent that wasn't scanned doesn't make ghosts.
        assert!(ghosts(a.sessions().unwrap(), &[], &[Agent::Codex]).is_empty());

        let turns = a.turns(Agent::Claude, "s1").unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].role, Role::User);
        assert_eq!(turns[1].text, "hi!");
        assert_eq!(
            a.raw(Agent::Claude, "s1").unwrap().unwrap(),
            BODY.as_bytes()
        );
        let st = a.stats().unwrap();
        assert_eq!((st.sessions, st.ghosts, st.with_file), (1, 1, 1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imports_sessions_as_archive_only_ghosts() {
        let dir =
            std::env::temp_dir().join(format!("seance-import-archive-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut a = Archive::open_at(&dir.join("a.db")).unwrap();
        let s = session(&dir, "outside", BODY);

        let r = a.import(std::slice::from_ref(&s)).unwrap();
        assert_eq!((r.added, r.skipped), (1, 0));
        assert_eq!(r.by_agent.get(&Agent::Claude), Some(&1));
        // Importing the same session again is a no-op.
        let r = a.import(std::slice::from_ref(&s)).unwrap();
        assert_eq!((r.added, r.skipped), (0, 1));

        let archived = a.sessions().unwrap();
        assert_eq!(archived.len(), 1);
        assert!(archived[0].path.is_none());
        let g = ghosts(archived, &[], &[Agent::Claude]);
        assert_eq!(g.len(), 1);
        assert!(g[0].ghost);
        assert_eq!(a.turns(Agent::Claude, "outside").unwrap().len(), 2);
        assert_eq!(
            a.raw(Agent::Claude, "outside").unwrap().unwrap(),
            BODY.as_bytes()
        );
        let st = a.stats().unwrap();
        assert_eq!((st.sessions, st.ghosts, st.with_file), (1, 1, 1));
        let _ = fs::remove_dir_all(&dir);
    }
}
