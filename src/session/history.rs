//! Session I/O: appending to the event log, atomically rewriting the meta sidecar, and
//! replaying a stored conversation.
//!
//! This is the **only** module that reads or writes session files. It upholds two postures:
//!
//! - **Writes warn and continue.** [`append_event`] and [`write_meta`] return `()` and log a
//!   warning on failure; persistence must never abort a turn (`AGENTS.md`). A dropped event
//!   costs durability, not correctness (the in-memory conversation is unaffected).
//! - **Reads tolerate corruption.** [`load_conversation`] skips an unparseable line (an
//!   unknown event `type`, a corrupt interior line, or a truncated final line from a crash
//!   mid-append) with a warning, and rebuilds the conversation from what remains.
//!
//! The atomic meta rewrite is a temp-file-then-rename in the same directory: `meta.json`
//! only ever appears via a rename, so a crash between the write and the rename leaves the
//! temp file rather than a half-written sidecar.

use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use super::dir::SessionDir;
use super::{Event, SessionId, now_unix};
use crate::api::types::{Content, ContentBlock, KnownBlock, MessageParam, Role};

/// The `meta.json` sidecar: small, derived metadata about a session.
///
/// It is not the source of truth; the conversation is reconstructed from `history.jsonl`
/// ([`load_conversation`]) regardless of the sidecar. But it is what `sessions list` and the
/// TUI picker display without replaying the whole log. Rewritten atomically after each turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// The session's id (matches its directory name).
    pub id: SessionId,
    /// Unix seconds when the session was created.
    pub created_at: u64,
    /// Unix seconds of the most recent turn.
    pub updated_at: u64,
    /// The model the session ran against.
    pub model: String,
    /// A short human-facing title, derived from the first user prompt. `None` until a turn
    /// has run.
    #[serde(default)]
    pub title: Option<String>,
    /// How many turns (prompts carried to completion) the session has had.
    pub turns: u64,
    /// Links to subagents this session spawned. Populated in piece 08; empty until then.
    #[serde(default)]
    pub subagents: Vec<SubagentLink>,
}

impl SessionMeta {
    /// A fresh session's metadata: created and updated now, no title, zero turns.
    fn new(id: SessionId, model: &str) -> Self {
        let now = now_unix();
        Self {
            id,
            created_at: now,
            updated_at: now,
            model: model.to_string(),
            title: None,
            turns: 0,
            subagents: Vec::new(),
        }
    }

    /// The title, or a placeholder when none has been derived yet.
    pub fn title_or_placeholder(&self) -> &str {
        self.title.as_deref().unwrap_or("(untitled)")
    }
}

/// A parent→child subagent link recorded in a session's [`SessionMeta`].
///
/// Defined now so the meta format is stable; the fields are populated by the subagent tool in
/// piece 08 (this piece never writes one).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentLink {
    /// The child session's id.
    pub session_id: SessionId,
    /// The task the child was given.
    pub task: String,
    /// A short summary of the child's result.
    pub result_summary: String,
}

/// Append `event` to the session's `history.jsonl` as one JSON object followed by `\n`.
///
/// Opens the log with `O_APPEND` (creating it if absent) per call, so concurrent single
/// writers never interleave a partial line. **Non-fatal:** a serialization or I/O failure is
/// logged and swallowed; the caller's turn proceeds regardless.
pub fn append_event(dir: &SessionDir, event: &Event) {
    if let Err(err) = try_append(dir, event) {
        tracing::warn!(
            error = %err,
            path = %dir.history_path().display(),
            "failed to append session event; continuing",
        );
    }
}

/// The fallible core of [`append_event`], separated so the warn-and-continue wrapper stays
/// trivial and the error paths are exercised by tests through the public API.
fn try_append(dir: &SessionDir, event: &Event) -> Result<()> {
    let line = serde_json::to_string(event).context("serializing a session event")?;
    let path = dir.history_path();
    // Heal a truncated tail: if a prior append crashed after its bytes but before its `\n`, the
    // log ends mid-line. Without a leading `\n` here, this event would be written onto that
    // partial line, and on load the merged line fails to parse, dropping *this* new event
    // along with the partial. So when the log ends without a newline, start with one, so the
    // corruption stays confined to the single truncated line the loader already tolerates.
    let heal = ends_without_newline(&path);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .with_context(|| format!("opening {} for append", path.display()))?;
    // One object per line; the trailing newline is what makes the file line-delimited and a
    // truncated final line detectable on load.
    let payload = if heal { format!("\n{line}") } else { line };
    writeln!(file, "{payload}").with_context(|| format!("appending to {}", path.display()))?;
    Ok(())
}

/// Whether the file at `path` exists, is non-empty, and does **not** end in a newline (a
/// crash-truncated tail). Reads only the last byte, so it stays O(1) regardless of log size.
/// Any I/O uncertainty (missing file, unreadable) answers `false`; heal only when sure.
fn ends_without_newline(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(len) = file.seek(SeekFrom::End(0)) else {
        return false;
    };
    if len == 0 || file.seek(SeekFrom::End(-1)).is_err() {
        return false;
    }
    let mut last = [0u8; 1];
    matches!(file.read_exact(&mut last), Ok(())) && last[0] != b'\n'
}

/// Rewrite the session's `meta.json` atomically (temp-file-then-rename in the same directory).
///
/// **Non-fatal:** a failure is logged and swallowed, like [`append_event`]. The rename is the
/// atomic commit point; readers see either the old sidecar or the new one, never a partial.
pub fn write_meta(dir: &SessionDir, meta: &SessionMeta) {
    if let Err(err) = try_write_meta(dir, meta) {
        tracing::warn!(
            error = %err,
            path = %dir.meta_path().display(),
            "failed to write session meta; continuing",
        );
    }
}

/// The fallible core of [`write_meta`]: write the temp file, then rename it over `meta.json`.
fn try_write_meta(dir: &SessionDir, meta: &SessionMeta) -> Result<()> {
    let json = serde_json::to_string_pretty(meta).context("serializing session meta")?;
    let tmp = dir.meta_tmp_path();
    std::fs::write(&tmp, json.as_bytes())
        .with_context(|| format!("writing temp meta {}", tmp.display()))?;
    let final_path = dir.meta_path();
    std::fs::rename(&tmp, &final_path)
        .with_context(|| format!("renaming {} onto {}", tmp.display(), final_path.display()))?;
    Ok(())
}

/// Load a session's `meta.json`. Fails only if the file is missing or malformed.
pub fn load_meta(dir: &SessionDir) -> Result<SessionMeta> {
    let path = dir.meta_path();
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Read `history.jsonl` and rebuild the exact conversation: the `Vec<MessageParam>` of every
/// [`Event::Message`], in log order.
///
/// Tolerant of corruption: any line that does not parse as an [`Event`] (an unknown `type`,
/// garbage bytes, or a truncated final line from a crash mid-append) is skipped with a
/// warning, and the remaining messages are returned. A missing log (a freshly created session
/// with no events yet) or an empty/entirely-corrupt log both yield an empty conversation
/// rather than an error; distinguishing an *unknown* session from an empty one is the
/// caller's job via [`SessionDir::exists`]. Fails only on a real read error (e.g. a permission
/// problem).
pub fn load_conversation(dir: &SessionDir) -> Result<Vec<MessageParam>> {
    let path = dir.history_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("reading session history {}", path.display()));
        }
    };
    let (messages, skipped) = replay_events(&text);
    if skipped > 0 {
        tracing::warn!(
            skipped,
            path = %path.display(),
            "skipped unparseable history lines while loading the conversation",
        );
    }
    Ok(messages)
}

/// Read `history.jsonl` and return **every** parseable [`Event`] in log order, not just the
/// [`Event::Message`]s [`load_conversation`] keeps.
///
/// This is the server's replay snapshot (piece 10): the exact event sequence a newly-attached
/// SSE client renders before live events begin. Tolerant of corruption like
/// [`load_conversation`] (an unparseable line is skipped with a warning), and a missing log
/// (a session with no events yet) yields an empty vector rather than an error, since the
/// snapshot side is best-effort.
pub fn load_events(dir: &SessionDir) -> Vec<Event> {
    let path = dir.history_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::warn!(error = %err, path = %path.display(), "reading session history for snapshot failed");
            return Vec::new();
        }
    };
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Event>(line) {
            Ok(event) => events.push(event),
            Err(err) => {
                tracing::warn!(line = index + 1, error = %err, "skipping unparseable history line while snapshotting events");
            }
        }
    }
    events
}

/// Parse `history.jsonl` text into the replayed conversation and a count of skipped lines.
///
/// Pure over its input (no filesystem, so it is directly unit-testable), but it *does* emit
/// a `tracing::warn!` per skipped line (naming the line number and error) so a corrupt or
/// truncated log leaves a diagnostic trail. Blank lines are ignored silently; any other line
/// that fails to parse as an [`Event`] is counted as skipped.
fn replay_events(text: &str) -> (Vec<MessageParam>, usize) {
    let mut messages = Vec::new();
    let mut skipped = 0usize;
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Event>(line) {
            Ok(Event::Message { message, .. }) => messages.push(message),
            // Other event kinds are observational, not part of the replayed conversation.
            Ok(_) => {}
            Err(err) => {
                skipped += 1;
                tracing::warn!(line = index + 1, error = %err, "skipping unparseable history line");
            }
        }
    }
    (messages, skipped)
}

/// A live tee of a session's event log: every persisted [`Event`] is *also* published on a
/// broadcast channel, so an observer (the piece-10 server) can fan the exact on-disk events
/// out over SSE without a parallel event type.
///
/// # The atomicity it provides
///
/// The `gate` mutex is the whole point. A [`SessionRecorder`] with a tee holds the gate across
/// **both** the disk append and the broadcast publish (`EventTee::publish`); the server
/// takes its history snapshot and its broadcast subscription under the **same** gate
/// ([`EventTee::snapshot_and_subscribe`]). Because those two critical sections are mutually
/// exclusive, an event a client sees during replay was appended *before* the client attached,
/// and an event it sees live was appended *after*, never both, never neither. Without this,
/// snapshot-then-subscribe would drop events emitted in the gap and subscribe-then-snapshot
/// would duplicate them (and [`Event`] has no sequence number to dedupe with).
///
/// A tee is optional and off by default: [`SessionRecorder::create`] / [`SessionRecorder::resume`]
/// install none, so a local run is byte-for-byte unchanged (it simply calls [`append_event`]).
/// Only the server calls [`SessionRecorder::with_tee`].
#[derive(Clone)]
pub struct EventTee {
    /// Guards the append+publish and snapshot+subscribe critical sections against each other.
    gate: Arc<Mutex<()>>,
    /// The broadcast fan-out to all attached SSE streams.
    sender: broadcast::Sender<Event>,
}

impl EventTee {
    /// Create a tee whose broadcast buffer holds up to `capacity` events per subscriber. A
    /// subscriber that falls further behind than `capacity` sees a `Lagged` error, which the
    /// server turns into a stream-closing error event (the client re-attaches and replays).
    pub fn new(capacity: usize) -> Self {
        let (sender, _rx) = broadcast::channel(capacity);
        Self {
            gate: Arc::new(Mutex::new(())),
            sender,
        }
    }

    /// Persist `event` to `dir`'s log and publish it to live subscribers, atomically under the
    /// gate. Called by [`SessionRecorder`] for every appended event when a tee is installed.
    ///
    /// A poisoned gate (a panic mid-critical-section) is recovered rather than propagated;
    /// losing atomicity for one event is not worth crashing a turn (the fail-safe posture).
    fn publish(&self, dir: &SessionDir, event: &Event) {
        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        append_event(dir, event);
        // A send with no live receivers returns Err; that is normal (nobody is attached).
        let _ = self.sender.send(event.clone());
    }

    /// Publish a **live-only** `event` (not written to disk) under the gate; used for the
    /// transient [`Event::TurnFinished`] turn-end signal, which is a stream marker, not part
    /// of the durable conversation.
    fn publish_live(&self, event: Event) {
        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.sender.send(event);
    }

    /// Broadcast a live-only [`Event::TurnFinished`] to attached SSE clients.
    ///
    /// [`SessionRecorder::finish_turn`] already emits one when a turn completes normally; the
    /// server calls this for a turn that ended in an *error* (the loop's error is not a session
    /// [`Event`], so it never reached the tee), so a remote TUI still un-busies.
    pub fn broadcast_turn_finished(&self) {
        self.publish_live(Event::TurnFinished { ts: now_unix() });
    }

    /// Atomically snapshot `dir`'s full event log ([`load_events`]) and subscribe to future
    /// events, under the gate. This is the operation whose atomicity the tee exists to
    /// provide; see the type docs.
    pub fn snapshot_and_subscribe(
        &self,
        dir: &SessionDir,
    ) -> (Vec<Event>, broadcast::Receiver<Event>) {
        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        let snapshot = load_events(dir);
        let rx = self.sender.subscribe();
        (snapshot, rx)
    }
}

/// Records a session's activity as the loop runs: a thin, observational layer over a
/// [`SessionDir`] plus the in-memory [`SessionMeta`] it keeps current.
///
/// Recording is *observational*: the [`crate::agent::Agent`] holds an
/// `Option<SessionRecorder>`, and every method here only writes to disk; removing the
/// recorder cannot change loop behavior. Every message the loop appends to its conversation is
/// mirrored as an [`Event::Message`]; each finished tool call becomes an [`Event::ToolRun`];
/// the meta sidecar is rewritten after each completed turn.
pub struct SessionRecorder {
    dir: SessionDir,
    meta: SessionMeta,
    /// An optional live tee (piece 10's server). When present, every appended event is also
    /// broadcast to attached SSE clients, atomically with the disk write (see [`EventTee`]).
    /// `None` for every non-server caller, which then behaves exactly as before.
    tee: Option<EventTee>,
}

impl SessionRecorder {
    /// Create a brand-new session: make its directory, initialize and persist its meta, and
    /// return a recorder ready to append events.
    ///
    /// Directory creation is the one hard prerequisite (a session with nowhere to write is not
    /// a session), so it is fallible; the initial meta write is best-effort like every other.
    pub fn create(state_dir: &Path, id: SessionId, model: &str) -> Result<Self> {
        let dir = SessionDir::new(state_dir, &id);
        dir.create()
            .with_context(|| format!("creating session directory {}", dir.root().display()))?;
        let meta = SessionMeta::new(id, model);
        write_meta(&dir, &meta);
        Ok(Self {
            dir,
            meta,
            tee: None,
        })
    }

    /// Resume an existing session: load its meta (synthesizing a minimal one if the sidecar is
    /// missing) so subsequent turns keep updating it. The caller loads the conversation
    /// separately via [`load_conversation`] and seeds the agent with it.
    pub fn resume(state_dir: &Path, id: SessionId, model: &str) -> Result<Self> {
        let dir = SessionDir::new(state_dir, &id);
        // The sidecar is a convenience; if it is gone we can still record against the log, so
        // fall back to a fresh meta rather than failing the resume.
        let meta = load_meta(&dir).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "meta.json missing or unreadable on resume; synthesizing");
            SessionMeta::new(id, model)
        });
        Ok(Self {
            dir,
            meta,
            tee: None,
        })
    }

    /// Install a live [`EventTee`] on this recorder (consuming-builder style), so every event
    /// it appends is also broadcast for SSE streaming. Used only by the piece-10 server; every
    /// other caller leaves the tee absent and is unaffected.
    pub fn with_tee(mut self, tee: EventTee) -> Self {
        self.tee = Some(tee);
        self
    }

    /// The session's id.
    pub fn session_id(&self) -> &SessionId {
        self.dir.id()
    }

    /// The recorder's current in-memory [`SessionMeta`] (counters, title, model). This is the
    /// authoritative view the recorder maintains; the on-disk `meta.json` is a derived,
    /// best-effort mirror, so a caller that needs the meta right after `create` should read it
    /// here rather than re-loading the file (which could fail even though the session exists).
    pub fn meta(&self) -> &SessionMeta {
        &self.meta
    }

    /// Append `event` to the log, and (when a tee is installed) publish it live too,
    /// atomically. The single write path for every recorded event, so teeing cannot miss one.
    fn emit(&self, event: Event) {
        match &self.tee {
            Some(tee) => tee.publish(&self.dir, &event),
            None => append_event(&self.dir, &event),
        }
    }

    /// Record a message appended to the conversation as an [`Event::Message`].
    pub fn record_message(&self, message: &MessageParam) {
        self.emit(Event::Message {
            message: message.clone(),
            ts: now_unix(),
        });
    }

    /// Record a finished tool call as an [`Event::ToolRun`].
    pub fn record_tool_run(
        &self,
        tool_use_id: &str,
        name: &str,
        duration: std::time::Duration,
        is_error: bool,
    ) {
        self.emit(Event::ToolRun {
            tool_use_id: tool_use_id.to_string(),
            name: name.to_string(),
            duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            is_error,
            ts: now_unix(),
        });
    }

    /// Record an approval-gate resolution as an [`Event::Approval`]: which tool, the effect
    /// applied (`allow`/`deny`), and an optional reason (a denial explanation).
    pub fn record_approval(
        &self,
        tool_use_id: &str,
        name: &str,
        effect: &str,
        reason: Option<String>,
    ) {
        self.emit(Event::Approval {
            tool_use_id: tool_use_id.to_string(),
            name: name.to_string(),
            effect: effect.to_string(),
            reason,
            ts: now_unix(),
        });
    }

    /// Record a completed subagent as a flat parent→child link in the session's meta.
    ///
    /// The link is appended to the in-memory [`SessionMeta::subagents`] and the sidecar is
    /// rewritten atomically right away (rather than waiting for [`SessionRecorder::finish_turn`])
    /// so the link survives even if the parent turn later stops abnormally. Because the link
    /// lives in the recorder's own in-memory meta, the next `finish_turn` rewrite preserves it
    /// rather than clobbering it.
    pub fn record_subagent(&mut self, link: SubagentLink) {
        self.meta.subagents.push(link);
        write_meta(&self.dir, &self.meta);
    }

    /// Mark a completed turn: bump the turn counter and `updated_at`, derive a title from the
    /// first user prompt if none exists yet, and rewrite the meta sidecar atomically.
    pub fn finish_turn(&mut self, conversation: &[MessageParam]) {
        self.meta.turns += 1;
        self.meta.updated_at = now_unix();
        if self.meta.title.is_none() {
            self.meta.title = derive_title(conversation);
        }
        write_meta(&self.dir, &self.meta);
        // Signal turn completion to any live SSE subscribers (piece 10). Live-only and
        // transient: with no tee installed (every non-server run) this does nothing, so the
        // on-disk history is unchanged.
        if let Some(tee) = &self.tee {
            tee.publish_live(Event::TurnFinished { ts: now_unix() });
        }
    }
}

/// The maximum length of a derived session title.
const TITLE_MAX_CHARS: usize = 60;

/// Derive a short title from the first user text message in a conversation.
///
/// Whitespace is collapsed and the result is truncated (on a char boundary) to
/// [`TITLE_MAX_CHARS`] with an ellipsis. Returns `None` if the conversation has no user text
/// (e.g. only tool-result messages), so a title is only claimed when there is something
/// meaningful to show.
fn derive_title(conversation: &[MessageParam]) -> Option<String> {
    let first = conversation.iter().find_map(|message| match message {
        MessageParam {
            role: Role::User,
            content: Content::Text(text),
        } => Some(text.as_str()),
        // A user message whose content is blocks with a leading text block also counts.
        MessageParam {
            role: Role::User,
            content: Content::Blocks(blocks),
        } => blocks.iter().find_map(|block| match block {
            ContentBlock::Known(KnownBlock::Text { text, .. }) => Some(text.as_str()),
            _ => None,
        }),
        _ => None,
    })?;

    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_chars(&collapsed, TITLE_MAX_CHARS))
}

/// Truncate `s` to at most `max` characters, appending `…` when anything was cut.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max).collect();
    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::{Map, json};

    use super::*;
    use crate::api::types::{KnownBlock, ToolResultContent};

    /// A created session directory under a fresh temp state dir, plus the temp dir keeping it
    /// alive.
    fn session() -> (tempfile::TempDir, SessionDir) {
        let tmp = tempfile::tempdir().unwrap();
        let id = SessionId::generate();
        let dir = SessionDir::new(tmp.path(), &id);
        dir.create().unwrap();
        (tmp, dir)
    }

    fn user(text: &str) -> MessageParam {
        MessageParam::user_text(text)
    }

    fn assistant_tool_use(id: &str, name: &str) -> MessageParam {
        MessageParam::assistant(vec![ContentBlock::Known(KnownBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input: json!({ "path": "." }),
            extra: Map::new(),
        })])
    }

    fn user_tool_result(id: &str, body: &str) -> MessageParam {
        MessageParam {
            role: Role::User,
            content: Content::Blocks(vec![ContentBlock::Known(KnownBlock::tool_result(
                id,
                ToolResultContent::Text(body.into()),
                false,
            ))]),
        }
    }

    #[test]
    fn round_trip_rebuilds_the_exact_conversation() {
        let (_tmp, dir) = session();

        // A realistic exchange: prompt → assistant calls a tool → tool result → answer, with
        // a couple of non-message events interleaved (which must not appear in the replay).
        let conversation = vec![
            user("list the files and read Cargo.toml"),
            assistant_tool_use("toolu_1", "list_files"),
            user_tool_result("toolu_1", "Cargo.toml\nsrc"),
            MessageParam::assistant("It is a Rust project."),
        ];

        append_event(
            &dir,
            &Event::Note {
                text: "session start".into(),
                ts: 1,
            },
        );
        append_event(
            &dir,
            &Event::Message {
                message: conversation[0].clone(),
                ts: 2,
            },
        );
        append_event(
            &dir,
            &Event::Message {
                message: conversation[1].clone(),
                ts: 3,
            },
        );
        append_event(
            &dir,
            &Event::ToolRun {
                tool_use_id: "toolu_1".into(),
                name: "list_files".into(),
                duration_ms: 4,
                is_error: false,
                ts: 4,
            },
        );
        append_event(
            &dir,
            &Event::Message {
                message: conversation[2].clone(),
                ts: 5,
            },
        );
        append_event(
            &dir,
            &Event::Message {
                message: conversation[3].clone(),
                ts: 6,
            },
        );

        let loaded = load_conversation(&dir).unwrap();
        assert_eq!(loaded, conversation);
    }

    #[test]
    fn truncated_final_line_is_skipped() {
        let (_tmp, dir) = session();
        append_event(
            &dir,
            &Event::Message {
                message: user("hello"),
                ts: 1,
            },
        );
        // Simulate a crash mid-append: a partial JSON object with no trailing newline.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.history_path())
            .unwrap();
        write!(
            file,
            "{{\"type\":\"message\",\"message\":{{\"role\":\"user\""
        )
        .unwrap();
        drop(file);

        let (messages, skipped) =
            replay_events(&std::fs::read_to_string(dir.history_path()).unwrap());
        assert_eq!(messages, vec![user("hello")]);
        assert_eq!(skipped, 1, "the truncated final line should be skipped");
        // And the public loader still succeeds, returning the intact prefix.
        assert_eq!(load_conversation(&dir).unwrap(), vec![user("hello")]);
    }

    #[test]
    fn corrupt_interior_line_is_skipped_and_load_keeps_going() {
        let (_tmp, dir) = session();
        // Hand-write a log with a garbage interior line and an unknown-type line between two
        // good messages.
        let log = format!(
            "{}\n{}\n{}\n{}\n",
            serde_json::to_string(&Event::Message {
                message: user("first"),
                ts: 1
            })
            .unwrap(),
            "{ this is not valid json",
            r#"{"type":"from_the_future","payload":42,"ts":2}"#,
            serde_json::to_string(&Event::Message {
                message: user("second"),
                ts: 3
            })
            .unwrap(),
        );
        std::fs::write(dir.history_path(), log).unwrap();

        let (messages, skipped) =
            replay_events(&std::fs::read_to_string(dir.history_path()).unwrap());
        assert_eq!(messages, vec![user("first"), user("second")]);
        assert_eq!(
            skipped, 2,
            "the garbage line and the unknown-type line are both skipped"
        );
    }

    #[test]
    fn append_after_a_truncated_tail_heals_and_keeps_the_new_event() {
        let (_tmp, dir) = session();
        append_event(
            &dir,
            &Event::Message {
                message: user("first"),
                ts: 1,
            },
        );
        // Simulate a crash mid-append: a partial line with no trailing newline.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.history_path())
            .unwrap();
        write!(
            file,
            "{{\"type\":\"message\",\"message\":{{\"role\":\"user\""
        )
        .unwrap();
        drop(file);

        // Resuming appends a new event; the heal keeps it from merging with (and being lost
        // alongside) the truncated partial. Without the heal this loads as only [first].
        append_event(
            &dir,
            &Event::Message {
                message: user("resumed"),
                ts: 2,
            },
        );
        assert_eq!(
            load_conversation(&dir).unwrap(),
            vec![user("first"), user("resumed")]
        );
    }

    #[test]
    fn append_and_meta_write_failures_warn_and_continue_without_panicking() {
        // A SessionDir that was never created: its parent directory is missing, so the
        // append's OpenOptions.create and the meta write both fail. Both must return normally
        // (warn-and-continue, the fail-safe posture): writing nothing, never panicking.
        let tmp = tempfile::tempdir().unwrap();
        let id = SessionId::generate();
        let dir = SessionDir::new(tmp.path(), &id); // deliberately NOT created
        append_event(
            &dir,
            &Event::Message {
                message: user("x"),
                ts: 1,
            },
        );
        write_meta(&dir, &SessionMeta::new(id, "claude-test"));
        assert!(
            !dir.history_path().exists(),
            "a failed append writes nothing"
        );
        assert!(
            !dir.meta_path().exists(),
            "a failed meta write writes nothing"
        );
    }

    #[test]
    fn a_skipped_line_emits_a_warning() {
        // Prove the skip is *warned*, not silent: install a capturing subscriber (no new
        // dependency: `tracing_subscriber` is already a runtime dep) and assert it fired.
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct VecWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for VecWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for VecWriter {
            type Writer = VecWriter;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buffer = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(VecWriter(buffer.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let (messages, skipped) = replay_events("{ not json\n");
            assert!(messages.is_empty());
            assert_eq!(skipped, 1);
        });
        let logged = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("skipping unparseable history line"),
            "expected a warning, got: {logged}"
        );
    }

    #[test]
    fn meta_rewrite_is_atomic_via_temp_then_rename() {
        let (_tmp, dir) = session();
        let meta = SessionMeta::new(dir.id().clone(), "claude-test");

        // Simulate a crash *after* the temp write but *before* the rename: the temp file
        // exists, but `meta.json` does not: a reader never sees a partial sidecar.
        std::fs::write(dir.meta_tmp_path(), b"partial-and-unfinished").unwrap();
        assert!(dir.meta_tmp_path().exists());
        assert!(
            !dir.meta_path().exists(),
            "meta.json must not exist until the atomic rename completes"
        );

        // A real write commits via rename: `meta.json` now exists and the temp is gone.
        write_meta(&dir, &meta);
        assert!(dir.meta_path().exists());
        assert!(
            !dir.meta_tmp_path().exists(),
            "the temp file is renamed away, never left behind"
        );
        assert_eq!(load_meta(&dir).unwrap(), meta);
    }

    #[test]
    fn a_created_recorder_session_is_immediately_resumable() {
        // A session created but never prompted (e.g. `POST /sessions {}` or a TUI picker
        // create) has a meta.json and no history log. It shows up in `sessions list`, so it
        // must also resume, as an empty conversation, rather than being rejected as unknown.
        let tmp = tempfile::tempdir().unwrap();
        let recorder =
            SessionRecorder::create(tmp.path(), SessionId::generate(), "claude-test").unwrap();
        let dir = SessionDir::new(tmp.path(), recorder.session_id());
        assert!(dir.exists(), "a freshly created session must be resumable");
        assert!(load_conversation(&dir).unwrap().is_empty());
    }

    #[test]
    fn empty_and_missing_logs_yield_empty_conversations() {
        let (_tmp, dir) = session();
        // A missing log (a session with no events yet) is not an error; the caller detects an
        // *unknown* session via `SessionDir::exists`, not by a load failure.
        assert!(!dir.exists());
        assert!(load_conversation(&dir).unwrap().is_empty());
        // An empty file is likewise an empty conversation.
        std::fs::write(dir.history_path(), b"").unwrap();
        assert!(load_conversation(&dir).unwrap().is_empty());
    }

    #[test]
    fn derive_title_uses_the_first_user_prompt_collapsed_and_truncated() {
        let convo = vec![
            user("  read   Cargo.toml   and  summarize  "),
            MessageParam::assistant("ok"),
        ];
        assert_eq!(
            derive_title(&convo).as_deref(),
            Some("read Cargo.toml and summarize")
        );

        let long = "x ".repeat(100);
        let title = derive_title(&[user(&long)]).unwrap();
        assert!(title.chars().count() <= TITLE_MAX_CHARS + 1);
        assert!(title.ends_with('…'));

        // No user text at all → no title.
        assert!(derive_title(&[user_tool_result("t", "output")]).is_none());
    }

    #[test]
    fn recorder_records_messages_and_updates_meta() {
        let tmp = tempfile::tempdir().unwrap();
        let id = SessionId::generate();
        let mut recorder = SessionRecorder::create(tmp.path(), id.clone(), "claude-test").unwrap();
        assert_eq!(recorder.session_id(), &id);

        let convo = vec![user("hello there"), MessageParam::assistant("hi")];
        recorder.record_message(&convo[0]);
        recorder.record_message(&convo[1]);
        recorder.record_tool_run(
            "toolu_x",
            "list_files",
            std::time::Duration::from_millis(3),
            false,
        );
        recorder.finish_turn(&convo);

        let dir = SessionDir::new(tmp.path(), &id);
        assert_eq!(load_conversation(&dir).unwrap(), convo);
        let meta = load_meta(&dir).unwrap();
        assert_eq!(meta.turns, 1);
        assert_eq!(meta.title.as_deref(), Some("hello there"));
        assert_eq!(meta.model, "claude-test");
    }

    #[test]
    fn event_jsonl_line_per_variant_snapshot() {
        // The serialized `history.jsonl` line for each `Event` variant is a compatibility
        // contract (piece 10 re-streams these over SSE). Pin one line per variant. Timestamps
        // are fixed so the snapshot is deterministic.
        let events = [
            Event::Message {
                message: MessageParam::user_text("read Cargo.toml"),
                ts: 1_700_000_000,
            },
            Event::Message {
                message: assistant_tool_use("toolu_01", "read_file"),
                ts: 1_700_000_001,
            },
            Event::ToolRun {
                tool_use_id: "toolu_01".into(),
                name: "read_file".into(),
                duration_ms: 7,
                is_error: false,
                ts: 1_700_000_002,
            },
            Event::Approval {
                tool_use_id: "toolu_02".into(),
                name: "shell".into(),
                effect: "deny".into(),
                reason: Some("no approver in headless mode".into()),
                ts: 1_700_000_003,
            },
            Event::Note {
                text: "session resumed".into(),
                ts: 1_700_000_004,
            },
            // Wire-only (piece 10): never written to disk, but part of the SSE `Event`
            // vocabulary, so its serialized form is pinned here alongside the persisted ones.
            Event::TurnFinished { ts: 1_700_000_005 },
        ];
        let jsonl = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        insta::assert_snapshot!("history_event_lines", jsonl);
    }

    #[tokio::test]
    async fn event_tee_delivers_each_event_exactly_once_across_snapshot_and_subscribe() {
        // The atomicity contract: an event appended *before* an attach is in the replay
        // snapshot and NOT the live stream; one appended *after* is in the live stream and NOT
        // the snapshot. Neither is dropped, neither is duplicated.
        let tmp = tempfile::tempdir().unwrap();
        let id = SessionId::generate();
        let tee = EventTee::new(16);
        let mut recorder = SessionRecorder::create(tmp.path(), id.clone(), "claude-test")
            .unwrap()
            .with_tee(tee.clone());
        let dir = SessionDir::new(tmp.path(), &id);

        recorder.record_message(&user("before attach"));

        let (snapshot, mut rx) = tee.snapshot_and_subscribe(&dir);
        assert!(
            snapshot.iter().any(
                |e| matches!(e, Event::Message { message, .. } if *message == user("before attach"))
            ),
            "the pre-attach event must be in the replay snapshot"
        );

        recorder.record_message(&user("after attach"));
        let live = rx.recv().await.unwrap();
        assert!(
            matches!(&live, Event::Message { message, .. } if *message == user("after attach")),
            "the post-attach event must arrive live, got {live:?}"
        );
        // The pre-attach event must NOT also arrive live (no duplication): the only remaining
        // live event is the turn marker below, never a second "before attach".
        recorder.finish_turn(&[user("before attach"), user("after attach")]);
        let marker = rx.recv().await.unwrap();
        assert!(
            matches!(marker, Event::TurnFinished { .. }),
            "finish_turn broadcasts a live TurnFinished, got {marker:?}"
        );

        // TurnFinished is live-only: it never lands on disk, so a fresh snapshot omits it.
        assert!(
            !load_events(&dir)
                .iter()
                .any(|e| matches!(e, Event::TurnFinished { .. })),
            "TurnFinished must not be persisted to history.jsonl"
        );
    }

    #[test]
    fn load_events_returns_all_variants_in_order_and_tolerates_corruption() {
        let (_tmp, dir) = session();
        append_event(
            &dir,
            &Event::Message {
                message: user("hi"),
                ts: 1,
            },
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.history_path())
            .unwrap()
            .write_all(b"{ not json\n")
            .unwrap();
        append_event(
            &dir,
            &Event::ToolRun {
                tool_use_id: "t".into(),
                name: "read_file".into(),
                duration_ms: 1,
                is_error: false,
                ts: 2,
            },
        );
        let events = load_events(&dir);
        // The corrupt interior line is skipped; the Message and the ToolRun both survive, in
        // order (load_events keeps every variant, unlike load_conversation).
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], Event::Message { .. }));
        assert!(matches!(events[1], Event::ToolRun { .. }));
    }

    // Property: append→load preserves the Message subsequence, in order.

    fn arb_message() -> impl Strategy<Value = MessageParam> {
        let text = "[a-z ]{0,40}";
        prop_oneof![
            text.prop_map(MessageParam::user_text),
            text.prop_map(MessageParam::assistant),
            ("[a-z_]{1,8}", "[a-z_]{1,12}").prop_map(|(id, name)| assistant_tool_use(&id, &name)),
        ]
    }

    fn arb_event() -> impl Strategy<Value = Event> {
        prop_oneof![
            arb_message().prop_map(|message| Event::Message { message, ts: 1 }),
            ("[a-z_]{1,8}", "[a-z_]{1,12}", any::<bool>()).prop_map(|(id, name, is_error)| {
                Event::ToolRun {
                    tool_use_id: id,
                    name,
                    duration_ms: 1,
                    is_error,
                    ts: 1,
                }
            }),
            "[a-z ]{0,20}".prop_map(|text| Event::Note { text, ts: 1 }),
        ]
    }

    proptest! {
        #[test]
        fn append_then_load_preserves_message_subsequence(events in prop::collection::vec(arb_event(), 0..24)) {
            let tmp = tempfile::tempdir().unwrap();
            let id = SessionId::generate();
            let dir = SessionDir::new(tmp.path(), &id);
            dir.create().unwrap();

            for event in &events {
                append_event(&dir, event);
            }

            let expected: Vec<MessageParam> = events
                .iter()
                .filter_map(|event| match event {
                    Event::Message { message, .. } => Some(message.clone()),
                    _ => None,
                })
                .collect();

            let loaded = load_conversation(&dir).unwrap();
            prop_assert_eq!(loaded, expected);
        }
    }
}
