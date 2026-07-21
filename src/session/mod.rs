//! Durable, resumable sessions: an append-only event log as the source of truth.
//!
//! A session is a directory (see [`dir`]) holding an append-only `history.jsonl` and a
//! small derived `meta.json` sidecar. The loop records each message and tool run as a log
//! line; resuming replays that log back into the exact conversation
//! ([`history::load_conversation`]). Because messages are stored *as their wire value* and
//! the wire types round-trip losslessly, a resumed conversation is byte-faithful to the
//! original; the sidecar (counters, title, model) is rebuilt from the log if lost.
//!
//! Persistence is fail-safe (`AGENTS.md`): appends and meta rewrites warn and continue on
//! failure, and a load skips an unparseable line (unknown `type`, corruption, a truncated
//! final line from a crash) rather than failing outright.
//!
//! [`dir`] owns the on-disk layout, [`history`] owns all session I/O, and this module owns
//! the shared value types [`SessionId`] and [`Event`].

pub mod dir;
pub mod history;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::api::types::MessageParam;

pub use dir::{SessionDir, list_sessions};
pub use history::{
    EventTee, SessionMeta, SessionRecorder, SubagentLink, append_event, load_conversation,
    load_events, write_meta,
};

/// A process-local, monotonically increasing sequence number for [`SessionId::generate`].
///
/// It disambiguates two sessions created in the same second by the same process; combined
/// with the unix seconds and the pid it makes a generated id unique without a UUID/ULID
/// dependency.
static SEQ: AtomicU64 = AtomicU64::new(0);

/// A validated session identifier: non-empty and drawn only from `[a-z0-9-]`.
///
/// The charset is deliberately filesystem-safe and free of `.`/`/` so an id can never be a
/// path-traversal vector when it is joined onto the state directory ([`SessionDir`]).
/// Generated ids follow the scheme `s<unix-secs>-<pid>-<seq>` ([`SessionId::generate`]),
/// which is sortable (older sessions sort first) and dependency-free.
///
/// The newtype validates on the way in from JSON via `#[serde(try_from = "String")]`, so a
/// hand-edited `meta.json` with a malformed id fails to deserialize rather than smuggling an
/// invalid id into the rest of the program; it serializes back to the bare string via
/// `into = "String"`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl SessionId {
    /// Generate a fresh, sortable id of the form `s<unix-secs>-<pid>-<seq>`.
    ///
    /// The `<seq>` is a zero-padded process-local counter so ids minted within the same
    /// second by one process still sort in creation order (`…-000009` before `…-000010`,
    /// which a bare `9`/`10` would invert). The result is always valid by construction (the
    /// scheme uses only `s`, digits, and `-`), so it is a dependency-free fallback that is
    /// always available even if a clock reads zero.
    pub fn generate() -> Self {
        let secs = now_unix();
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        // Construct the validated string directly: the format is known-good, so this never
        // fails and needs no fallible parse.
        Self(format!("s{secs}-{pid}-{seq:06}"))
    }

    /// Borrow the id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `raw` is a valid id: non-empty and only `[a-z0-9-]`.
    fn is_valid(raw: &str) -> bool {
        !raw.is_empty()
            && raw
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for SessionId {
    type Error = SessionError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        if Self::is_valid(&raw) {
            Ok(Self(raw))
        } else {
            Err(SessionError::InvalidId { id: raw })
        }
    }
}

impl std::str::FromStr for SessionId {
    type Err = SessionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(s.to_owned())
    }
}

impl From<SessionId> for String {
    fn from(id: SessionId) -> Self {
        id.0
    }
}

/// One line of `history.jsonl`: an event in the session's append-only log.
///
/// Internally tagged on `type` (`snake_case`), so a line reads as
/// `{"type":"message", ...}`. The serialized form is a **compatibility contract** (piece
/// 10 re-streams these same shapes over SSE) and is pinned by a snapshot test.
///
/// Loads are tolerant: a line whose `type` this version does not recognize (or that is
/// otherwise unparseable) is skipped with a warning on load, not treated as a fatal error
/// (see [`history::load_conversation`]). New variants are therefore additive across
/// versions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A message appended to the in-memory conversation, stored as its exact wire value so a
    /// replay re-sends it faithfully. This is the only variant [`history::load_conversation`]
    /// replays into the reconstructed conversation.
    Message {
        /// The wire message, byte-faithful to what was appended.
        message: MessageParam,
        /// Unix seconds when the event was recorded.
        ts: u64,
    },
    /// A completed tool call: which tool ran, how long it took, and whether it reported an
    /// error (a normal, recoverable outcome). Observational, not replayed into the
    /// conversation, which already carries the `tool_result` as a [`Event::Message`].
    ToolRun {
        /// The `tool_use` id this run answered.
        tool_use_id: String,
        /// The tool's name.
        name: String,
        /// How long the tool took, in milliseconds.
        duration_ms: u64,
        /// Whether the tool reported an error.
        is_error: bool,
        /// Unix seconds when the event was recorded.
        ts: u64,
    },
    /// An approval decision for a gated tool. Produced starting in piece 07 (the approval
    /// gate); the variant exists here so the log format is stable before then.
    Approval {
        /// The `tool_use` id the decision applied to.
        tool_use_id: String,
        /// The tool's name.
        name: String,
        /// The effect that was applied (`allow`/`ask`/`deny`), stored as a string so this
        /// module carries no forward dependency on piece 07's `approval::Effect`.
        effect: String,
        /// An optional human-readable reason (e.g. a denial explanation).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Unix seconds when the event was recorded.
        ts: u64,
    },
    /// A free-form note recorded against the session (e.g. a lifecycle marker).
    Note {
        /// The note text.
        text: String,
        /// Unix seconds when the event was recorded.
        ts: u64,
    },
    /// A turn-completion signal for live streaming (piece 10). **Unlike every other variant
    /// this is not persisted to `history.jsonl`**: it is a transient marker broadcast to
    /// attached SSE clients through an [`history::EventTee`] so a remote TUI knows a turn
    /// finished and can clear its busy state (the durable final answer already arrived as the
    /// preceding assistant [`Event::Message`]). It is part of the streaming `Event` wire
    /// vocabulary and the snapshot contract, but never appears on disk, so local runs (which
    /// install no tee) are byte-for-byte unchanged.
    TurnFinished {
        /// Unix seconds when the turn finished.
        ts: u64,
    },
}

/// Errors from the session subsystem.
///
/// Each variant offers a one-line [`SessionError::help`] hint that
/// [`crate::errors::display_error`] surfaces as `hint: …`. All map to the runtime exit code
/// (1); a malformed or unknown id is a runtime problem, not a config one.
#[derive(Debug, Error)]
pub enum SessionError {
    /// A session id contained characters outside `[a-z0-9-]`, or was empty.
    #[error("`{id}` is not a valid session id")]
    InvalidId {
        /// The rejected id.
        id: String,
    },
    /// A resume was requested for an id with no session on disk.
    #[error("no session with id `{id}`{}", format_available(available))]
    NotFound {
        /// The requested id.
        id: String,
        /// The ids that *do* exist, newest first, for a helpful message.
        available: Vec<String>,
    },
}

impl SessionError {
    /// A one-line, actionable hint, or `None` when the message already says everything.
    pub fn help(&self) -> Option<String> {
        match self {
            SessionError::InvalidId { .. } => {
                Some("session ids use only lowercase letters, digits, and hyphens".to_string())
            }
            SessionError::NotFound { .. } => {
                Some("run `clank sessions list` to see resumable sessions".to_string())
            }
        }
    }
}

/// Render the available-ids suffix for [`SessionError::NotFound`]'s message.
fn format_available(available: &[String]) -> String {
    if available.is_empty() {
        "; there are no saved sessions yet".to_string()
    } else {
        format!("; available: {}", available.join(", "))
    }
}

/// Current unix time in whole seconds, or `0` if the clock is before the epoch.
///
/// The `0` fallback keeps timestamping infallible (no `unwrap`, no error path through the
/// fail-safe recording code); a pre-1970 clock is not worth crashing a turn over.
pub(crate) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Format unix seconds as a compact UTC timestamp `YYYY-MM-DDThh:mm:ssZ`.
///
/// Dependency-free (no `chrono`/`time`): the calendar split uses Howard Hinnant's
/// `civil_from_days` algorithm. Used for the human `sessions list` table and the TUI picker,
/// where a bare epoch integer would be unreadable.
pub(crate) fn format_unix(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Convert a day count since 1970-01-01 into a `(year, month, day)` civil date.
///
/// The public-domain algorithm from Howard Hinnant's "chrono-Compatible Low-Level Date
/// Algorithms"; correct for the whole range a `u64` seconds value can reach.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_are_valid_sortable_and_unique() {
        let ids: Vec<SessionId> = (0..50).map(|_| SessionId::generate()).collect();

        // Every generated id is valid by construction and begins with the scheme marker.
        for id in &ids {
            assert!(SessionId::is_valid(id.as_str()), "invalid id: {id}");
            assert!(id.as_str().starts_with('s'));
        }

        // Sortable: minted in order, they are strictly increasing (the zero-padded seq keeps
        // 9→10 from inverting, and a same-second batch orders by seq).
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(sorted, ids, "generated ids do not sort into creation order");

        // Unique.
        let mut deduped = ids.clone();
        deduped.dedup();
        assert_eq!(deduped.len(), ids.len(), "generated ids collided");
    }

    #[test]
    fn try_from_accepts_valid_and_rejects_invalid() {
        assert!(SessionId::try_from("s123-45-000000".to_string()).is_ok());
        assert!(SessionId::try_from("abc-123".to_string()).is_ok());

        for bad in [
            "",
            "UPPER",
            "has space",
            "with_underscore",
            "dot.dot",
            "../escape",
            "a/b",
        ] {
            let err = SessionId::try_from(bad.to_string()).unwrap_err();
            assert!(
                matches!(err, SessionError::InvalidId { .. }),
                "accepted {bad:?}"
            );
            assert!(err.help().is_some());
        }
    }

    #[test]
    fn session_id_round_trips_through_json_as_a_bare_string() {
        let id = SessionId::try_from("s1-2-3".to_string()).unwrap();
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, "\"s1-2-3\"");
        let back: SessionId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, id);

        // A malformed id in JSON fails to deserialize rather than smuggling in an invalid id.
        assert!(serde_json::from_str::<SessionId>("\"BAD_ID\"").is_err());
    }

    #[test]
    fn not_found_message_lists_available_or_says_none() {
        let none = SessionError::NotFound {
            id: "missing".into(),
            available: vec![],
        };
        assert!(none.to_string().contains("no saved sessions"));

        let some = SessionError::NotFound {
            id: "missing".into(),
            available: vec!["s1-2-3".into(), "s4-5-6".into()],
        };
        assert!(some.to_string().contains("s1-2-3"));
        assert!(some.to_string().contains("s4-5-6"));
    }

    #[test]
    fn format_unix_matches_known_instants() {
        assert_eq!(format_unix(0), "1970-01-01T00:00:00Z");
        // 1_700_000_000 is 2023-11-14T22:13:20Z.
        assert_eq!(format_unix(1_700_000_000), "2023-11-14T22:13:20Z");
        // A round day boundary.
        assert_eq!(format_unix(1_751_328_000), "2025-07-01T00:00:00Z");
    }
}
