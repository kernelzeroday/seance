//! Reducing a conversation before opening it elsewhere: reuse an existing sparkle compaction
//! summary when there is one, or apply local mechanical compaction without a model call.

use anyhow::{Context, Result, bail};

use crate::model::{Compaction, Role, Turn};

/// Minimum size (in bytes) of a fenced code block before `shake` elides it.
const SHAKE_FENCE_MIN_BYTES: usize = 320;
/// Maximum size (in bytes) of an older message body before `shake` trims its middle.
const SHAKE_MESSAGE_MAX_BYTES: usize = 1200;
const DEFAULT_KEEP: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compact {
    /// Leave the conversation as it is.
    #[default]
    Off,
    /// Use the latest compaction summary if the conversation has one; otherwise `shake`.
    Auto,
    /// Elide large code blocks and long older messages, keeping the last N messages intact.
    Shake(usize),
    /// Keep only the last N messages, with a note about what was dropped.
    Trim(usize),
}

impl Compact {
    pub fn parse(spec: &str) -> Result<Self> {
        let parts: Vec<&str> = spec.split_whitespace().collect();
        let first = parts.first().copied().unwrap_or("");
        let (name, inline) = match first.split_once([':', '=']) {
            Some((name, value)) => (name, Some(value)),
            None => (first, None),
        };
        if parts.len() > 2 || (parts.len() > 1 && inline.is_some()) {
            bail!("expected one of auto, shake[:N], trim[:N] or off");
        }
        let trailing = if inline.is_some() {
            None
        } else {
            parts.get(1).copied()
        };
        let count = |what: &str| -> Result<usize> {
            let Some(raw) = inline.or(trailing) else {
                return Ok(DEFAULT_KEEP);
            };
            let n: usize = raw
                .parse()
                .with_context(|| format!("{what} needs a positive number, not {raw:?}"))?;
            if n == 0 {
                bail!("{what} needs a number of at least 1");
            }
            Ok(n)
        };
        match name.to_ascii_lowercase().as_str() {
            "" | "auto" | "smart" => Ok(Compact::Auto),
            "off" | "full" | "none" => Ok(Compact::Off),
            "shake" => Ok(Compact::Shake(count("shake")?)),
            "trim" => Ok(Compact::Trim(count("trim")?)),
            other => bail!("unknown compaction {other:?} (try auto, shake[:N], trim[:N] or off)"),
        }
    }

    pub fn on(self) -> bool {
        !matches!(self, Compact::Off)
    }

    /// The next choice when cycling through modes in the picker.
    pub fn next(self) -> Self {
        match self {
            Compact::Off => Compact::Auto,
            Compact::Auto => Compact::Shake(DEFAULT_KEEP),
            Compact::Shake(_) => Compact::Trim(DEFAULT_KEEP),
            Compact::Trim(_) => Compact::Off,
        }
    }

    pub fn label(self) -> String {
        match self {
            Compact::Off => "full".into(),
            Compact::Auto => "compacted (auto)".into(),
            Compact::Shake(n) if n == DEFAULT_KEEP => "compacted (shake)".into(),
            Compact::Shake(n) => format!("compacted (shake {n})"),
            Compact::Trim(n) if n == DEFAULT_KEEP => "compacted (trim)".into(),
            Compact::Trim(n) => format!("compacted (trim {n})"),
        }
    }

    pub fn apply(self, turns: &[Turn]) -> Vec<Turn> {
        apply(self, turns)
    }
}

/// The compacted turns of a conversation, ready to write into another agent's session.
///
/// Only the active context (from the latest compaction entry onward, if any) is considered.
pub fn apply(mode: Compact, turns: &[Turn]) -> Vec<Turn> {
    if !mode.on() {
        return turns.to_vec();
    }
    let start = turns
        .iter()
        .rposition(|t| t.role == Role::Compaction)
        .unwrap_or(0);
    let active = &turns[start..];
    match mode {
        Compact::Off => turns.to_vec(),
        Compact::Auto => {
            if active.first().is_some_and(|t| t.role == Role::Compaction) {
                active.to_vec()
            } else {
                shake(active, DEFAULT_KEEP)
            }
        }
        Compact::Shake(n) => shake(active, n),
        Compact::Trim(n) => trim(active, n),
    }
}

/// Elides large fenced blocks and long older messages, protecting the last `keep` messages.
fn shake(turns: &[Turn], keep: usize) -> Vec<Turn> {
    let keep = keep.max(1);
    let body_start = usize::from(turns.first().is_some_and(|t| t.role == Role::Compaction));
    let messages: Vec<usize> = (body_start..turns.len())
        .filter(|&i| matches!(turns[i].role, Role::User | Role::Assistant))
        .collect();
    if messages.len() <= keep {
        return turns.to_vec();
    }
    let cutoff = messages[messages.len() - keep];
    let mut out = turns.to_vec();
    for turn in &mut out[body_start..cutoff] {
        if matches!(turn.role, Role::User | Role::Assistant | Role::Tool) {
            let elided = elide_fenced_blocks(&turn.text);
            turn.text = truncate_middle(&elided, SHAKE_MESSAGE_MAX_BYTES);
        }
    }
    out
}

/// Keeps the last `keep` messages, with a note about the dropped ones.
fn trim(turns: &[Turn], keep: usize) -> Vec<Turn> {
    let keep = keep.max(1);
    let has_compaction = turns.first().is_some_and(|t| t.role == Role::Compaction);
    let body_start = usize::from(has_compaction);
    let body = &turns[body_start..];
    let messages: Vec<usize> = (0..body.len())
        .filter(|&i| matches!(body[i].role, Role::User | Role::Assistant))
        .collect();
    if messages.len() <= keep {
        return turns.to_vec();
    }
    let dropped = messages.len() - keep;
    let keep_from = messages[dropped];
    let note = format!(
        "Dropped {dropped} earlier message{} to free context; keeping the latest {keep} below.",
        if dropped == 1 { "" } else { "s" }
    );
    let mut out = Vec::with_capacity(1 + body.len() - keep_from);
    if has_compaction {
        let mut summary = turns[0].clone();
        if !summary.text.trim().is_empty() {
            summary.text.push_str("\n\n");
        }
        summary.text.push_str(&format!("_{note}_"));
        out.push(summary);
    } else {
        out.push(Turn::summary(
            note,
            Compaction {
                method: Some("trim".into()),
                tokens_before: 0,
                tokens_after: 0,
            },
        ));
    }
    out.extend(body[keep_from..].iter().cloned());
    out
}

fn tokens(bytes: usize) -> usize {
    bytes.div_ceil(4).max(1)
}

/// Replaces large fenced code blocks with short placeholders.
fn elide_fenced_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence: Option<(char, usize, String)> = None;
    let mut block_buf = String::new();

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some((marker, size, lang)) = &in_fence {
            block_buf.push_str(line);
            let count = trimmed.chars().take_while(|c| *c == *marker).count();
            if count >= *size && trimmed[count..].trim().is_empty() {
                if block_buf.len() >= SHAKE_FENCE_MIN_BYTES {
                    let label = if lang.is_empty() {
                        "code"
                    } else {
                        lang.as_str()
                    };
                    out.push_str(&format!(
                        "[Elided ~{} tokens of {label}]\n",
                        tokens(block_buf.len())
                    ));
                } else {
                    out.push_str(&block_buf);
                }
                block_buf.clear();
                in_fence = None;
            }
            continue;
        }

        let marker = trimmed.chars().next().filter(|c| *c == '`' || *c == '~');
        if let Some(marker) = marker {
            let count = trimmed.chars().take_while(|c| *c == marker).count();
            if count >= 3 {
                let lang = trimmed[count..]
                    .trim()
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string();
                in_fence = Some((marker, count, lang));
                block_buf.clear();
                block_buf.push_str(line);
                continue;
            }
        }
        out.push_str(line);
    }

    if !block_buf.is_empty() {
        out.push_str(&block_buf);
    }
    out
}

/// Truncates a long message by keeping its head and tail around an elision marker.
fn truncate_middle(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let head_budget = (max_bytes * 6) / 10;
    let tail_budget = max_bytes - head_budget;
    let head_end = text.floor_char_boundary(head_budget);
    let tail_start = text.ceil_char_boundary(text.len().saturating_sub(tail_budget));
    if tail_start <= head_end {
        return text.to_string();
    }
    let dropped = tokens(tail_start - head_end);
    format!(
        "{}\n[... elided ~{dropped} tokens ...]\n{}",
        text[..head_end].trim_end(),
        text[tail_start..].trim_start()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(text: &str, method: &str, before: u64, after: u64) -> Turn {
        Turn::summary(
            text,
            Compaction {
                method: Some(method.into()),
                tokens_before: before,
                tokens_after: after,
            },
        )
    }

    #[test]
    fn parsing_methods() {
        assert_eq!(Compact::parse("auto").unwrap(), Compact::Auto);
        assert_eq!(Compact::parse("shake").unwrap(), Compact::Shake(2));
        assert_eq!(Compact::parse("shake:4").unwrap(), Compact::Shake(4));
        assert_eq!(Compact::parse("shake 3").unwrap(), Compact::Shake(3));
        assert_eq!(Compact::parse("trim").unwrap(), Compact::Trim(2));
        assert_eq!(Compact::parse("trim:5").unwrap(), Compact::Trim(5));
        assert_eq!(Compact::parse("off").unwrap(), Compact::Off);
        assert!(Compact::parse("trim:0").is_err());
        assert!(Compact::parse("summary").is_err());
    }

    #[test]
    fn cycling_modes() {
        assert_eq!(Compact::Off.next(), Compact::Auto);
        assert_eq!(Compact::Auto.next(), Compact::Shake(2));
        assert_eq!(Compact::Shake(4).next(), Compact::Trim(2));
        assert_eq!(Compact::Trim(2).next(), Compact::Off);
    }

    #[test]
    fn auto_reuses_the_latest_summary_and_drops_what_it_replaced() {
        let turns = vec![
            Turn::new(Role::User, "old question"),
            Turn::new(Role::Assistant, "old answer"),
            summary("what happened", "handoff", 400, 50),
            Turn::new(Role::User, "after"),
            Turn::new(Role::Assistant, "reply"),
        ];
        let out = apply(Compact::Auto, &turns);
        let roles: Vec<Role> = out.iter().map(|t| t.role).collect();
        assert_eq!(roles, [Role::Compaction, Role::User, Role::Assistant]);
        assert_eq!(out[0].text, "what happened");
        assert_eq!(
            out[0].compaction.as_ref().unwrap().method.as_deref(),
            Some("handoff")
        );
        assert_eq!(out[0].compaction.as_ref().unwrap().tokens_before, 400);
    }

    #[test]
    fn auto_without_a_summary_shakes_older_turns() {
        let big_code = format!(
            "Here is code:\n```rust\n{}\n```\nDone.",
            "let x = 1;\n".repeat(60)
        );
        let turns = vec![
            Turn::new(Role::User, "write rust"),
            Turn::new(Role::Assistant, big_code),
            Turn::new(Role::User, "latest question"),
            Turn::new(Role::Assistant, "latest answer"),
        ];
        let out = apply(Compact::Auto, &turns);
        assert!(out[1].text.contains("[Elided ~"), "{}", out[1].text);
        assert!(out[1].text.contains("of rust]"));
        assert_eq!(out[2].text, "latest question");
        assert_eq!(out[3].text, "latest answer");
    }

    #[test]
    fn shake_truncates_long_old_messages_but_protects_recent_ones() {
        let long = "word ".repeat(500);
        let turns = vec![
            Turn::new(Role::User, long.clone()),
            Turn::new(Role::Assistant, "recent reply"),
        ];
        let out = apply(Compact::Shake(1), &turns);
        assert!(out[0].text.contains("[... elided ~"));
        assert!(out[0].text.len() < 1400);
        assert_eq!(out[1].text, "recent reply");
    }

    #[test]
    fn trim_keeps_the_latest_messages_and_notes_the_dropped_ones() {
        let turns = vec![
            Turn::new(Role::User, "old 1"),
            Turn::new(Role::Assistant, "old 2"),
            Turn::new(Role::User, "recent 1"),
            Turn::new(Role::Assistant, "recent 2"),
        ];
        let out = apply(Compact::Trim(2), &turns);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].role, Role::Compaction);
        assert!(out[0].text.contains("Dropped 2 earlier messages"));
        assert_eq!(out[1].text, "recent 1");
        assert_eq!(out[2].text, "recent 2");
        assert!(!out.iter().any(|t| t.text.contains("old 1")));
    }

    #[test]
    fn trim_merges_its_note_into_an_existing_summary() {
        let turns = vec![
            summary("earlier summary", "summary", 100, 10),
            Turn::new(Role::User, "u1"),
            Turn::new(Role::Assistant, "a1"),
            Turn::new(Role::User, "u2"),
            Turn::new(Role::Assistant, "a2"),
        ];
        let out = apply(Compact::Trim(2), &turns);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].role, Role::Compaction);
        assert!(out[0].text.contains("earlier summary"));
        assert!(out[0].text.contains("Dropped 2 earlier messages"));
        assert_eq!(out[1].text, "u2");
        assert_eq!(out[2].text, "a2");
    }

    #[test]
    fn off_and_noop_leave_the_conversation_unchanged() {
        let turns = vec![
            Turn::new(Role::User, "one"),
            Turn::new(Role::Assistant, "two"),
        ];
        assert_eq!(apply(Compact::Off, &turns).len(), 2);
        assert_eq!(apply(Compact::Trim(4), &turns).len(), 2);
        assert_eq!(apply(Compact::Shake(4), &turns)[0].text, "one");
    }
}
