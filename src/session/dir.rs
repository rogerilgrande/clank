//! [`SessionDir`]: the typed handle that owns a session's on-disk layout.
//!
//! This is the **only** module that knows where a session's files live and what they are
//! called. Everything else (the recorder, the resume surfaces, the `sessions list` command)
//! asks a `SessionDir` for a path rather than joining strings itself, so the layout can
//! change in one place. The layout, rooted at `<state_dir>/sessions/<id>/`:
//!
//! ```text
//! <state_dir>/sessions/<session-id>/
//!   history.jsonl    append-only event log: the source of truth
//!   meta.json        small sidecar: counters, title, model, subagent links
//! ```

use std::path::{Path, PathBuf};

use super::SessionId;
use super::history::{self, SessionMeta};

/// The directory name under the state dir that holds all sessions.
const SESSIONS_SUBDIR: &str = "sessions";
/// The append-only event-log filename within a session dir.
const HISTORY_FILE: &str = "history.jsonl";
/// The metadata sidecar filename within a session dir.
const META_FILE: &str = "meta.json";
/// The temp filename [`SessionDir::meta_tmp_path`] writes before the atomic rename. A fixed
/// sibling name is safe under the single-writer-per-session-dir design (file locks are out of
/// scope this piece), and its `.tmp` suffix makes the write-then-rename convention assertable.
const META_TMP_FILE: &str = "meta.json.tmp";

/// A typed handle to one session's directory: its id and root path, plus one method per file.
///
/// Constructing a `SessionDir` performs no I/O; it only computes paths. [`SessionDir::create`]
/// makes the directory; the [`history`] functions read and write the files.
#[derive(Debug, Clone)]
pub struct SessionDir {
    id: SessionId,
    root: PathBuf,
}

impl SessionDir {
    /// Compute the handle for `id` under `state_dir`. Does no I/O.
    ///
    /// The id is validated (`[a-z0-9-]`, see [`SessionId`]), so joining it onto `state_dir`
    /// cannot escape the sessions directory.
    pub fn new(state_dir: &Path, id: &SessionId) -> Self {
        Self {
            id: id.clone(),
            root: state_dir.join(SESSIONS_SUBDIR).join(id.as_str()),
        }
    }

    /// The session's id.
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// The session directory's root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The path to the append-only `history.jsonl` event log.
    pub fn history_path(&self) -> PathBuf {
        self.root.join(HISTORY_FILE)
    }

    /// The path to the `meta.json` sidecar.
    pub fn meta_path(&self) -> PathBuf {
        self.root.join(META_FILE)
    }

    /// The temp path a meta rewrite writes before renaming it over [`meta_path`](Self::meta_path).
    ///
    /// Exposed so the atomic-rewrite invariant is testable: `meta.json` only ever appears via
    /// a rename *from* this path, so a crash between write and rename leaves the temp file,
    /// never a half-written `meta.json`.
    pub fn meta_tmp_path(&self) -> PathBuf {
        self.root.join(META_TMP_FILE)
    }

    /// Create the session directory (and any missing parents). Idempotent.
    pub fn create(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)
    }

    /// Whether a session actually exists on disk here (either of its files is present).
    ///
    /// Used by the resume path to tell a real session from an unknown id. A session is
    /// resumable from the moment it is created (`meta.json` is written at creation, before
    /// any event) and stays resumable via `history.jsonl` even if the best-effort sidecar
    /// never made it to disk. Checking both keeps this consistent with [`list_sessions`],
    /// which shows every session with a readable sidecar: an id that is listed can always be
    /// resumed (an empty log replays as an empty conversation).
    pub fn exists(&self) -> bool {
        self.history_path().exists() || self.meta_path().exists()
    }
}

/// List every session's metadata under `state_dir`, sorted newest-first by `updated_at`.
///
/// Best-effort and non-fatal: a missing `sessions/` directory yields an empty list, and a
/// session directory whose `meta.json` is missing or unreadable is skipped with a warning
/// rather than failing the whole listing; a half-written session should never break
/// `sessions list` or the TUI picker.
pub fn list_sessions(state_dir: &Path) -> Vec<SessionMeta> {
    let sessions_root = state_dir.join(SESSIONS_SUBDIR);
    let entries = match std::fs::read_dir(&sessions_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::warn!(error = %err, path = %sessions_root.display(), "listing sessions failed");
            return Vec::new();
        }
    };

    let mut metas = Vec::new();
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        // A directory whose name is not a valid session id is not one of ours, so skip it
        // rather than treating it as a corrupt session.
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(id) = SessionId::try_from(name) else {
            continue;
        };
        let dir = SessionDir::new(state_dir, &id);
        match history::load_meta(&dir) {
            Ok(meta) => metas.push(meta),
            Err(err) => {
                tracing::warn!(error = %err, path = %dir.root().display(), "skipping unreadable session meta");
            }
        }
    }

    // Newest first. A stable tie-break on the id keeps the order deterministic when two
    // sessions share an `updated_at` (e.g. within the same second).
    metas.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    metas
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_rooted_under_sessions_and_named_conventionally() {
        let id = SessionId::try_from("s1-2-000000".to_string()).unwrap();
        let dir = SessionDir::new(Path::new("/state"), &id);
        assert_eq!(dir.root(), Path::new("/state/sessions/s1-2-000000"));
        assert_eq!(
            dir.history_path(),
            Path::new("/state/sessions/s1-2-000000/history.jsonl")
        );
        assert_eq!(
            dir.meta_path(),
            Path::new("/state/sessions/s1-2-000000/meta.json")
        );
        // The temp path is a distinct sibling with a `.tmp` suffix, the atomic-rewrite
        // convention.
        assert_ne!(dir.meta_tmp_path(), dir.meta_path());
        assert!(dir.meta_tmp_path().to_string_lossy().ends_with(".tmp"));
    }

    #[test]
    fn list_sessions_is_empty_when_no_sessions_dir() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(list_sessions(tmp.path()).is_empty());
    }

    #[test]
    fn list_sessions_returns_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        // Three sessions with distinct `updated_at`; the listing must be newest first.
        for (id, updated) in [
            ("s1-1-000000", 100u64),
            ("s2-2-000000", 300),
            ("s3-3-000000", 200),
        ] {
            let sid = SessionId::try_from(id.to_string()).unwrap();
            let dir = SessionDir::new(tmp.path(), &sid);
            dir.create().unwrap();
            let meta = SessionMeta {
                id: sid,
                created_at: updated,
                updated_at: updated,
                model: "m".to_string(),
                title: None,
                turns: 1,
                subagents: Vec::new(),
            };
            history::write_meta(&dir, &meta);
        }
        let ids: Vec<String> = list_sessions(tmp.path())
            .into_iter()
            .map(|meta| meta.id.to_string())
            .collect();
        assert_eq!(ids, ["s2-2-000000", "s3-3-000000", "s1-1-000000"]);
    }

    #[test]
    fn list_sessions_skips_non_session_dirs_and_bad_meta() {
        let tmp = tempfile::tempdir().unwrap();
        // A dir whose name is not a valid id is ignored; a valid id with corrupt meta is
        // skipped, not fatal.
        let sessions = tmp.path().join("sessions");
        std::fs::create_dir_all(sessions.join("Not_An_Id")).unwrap();
        std::fs::create_dir_all(sessions.join("s5-5-000000")).unwrap();
        std::fs::write(sessions.join("s5-5-000000/meta.json"), b"{ corrupt").unwrap();
        assert!(list_sessions(tmp.path()).is_empty());
    }

    #[test]
    fn exists_tracks_either_session_file() {
        let tmp = tempfile::tempdir().unwrap();
        let id = SessionId::generate();
        let dir = SessionDir::new(tmp.path(), &id);
        dir.create().unwrap();
        // A bare directory is not a session: neither file exists yet.
        assert!(!dir.exists());
        // meta.json alone (a created-but-never-prompted session) is resumable, so listing
        // and resuming agree on what exists...
        std::fs::write(dir.meta_path(), b"{}").unwrap();
        assert!(dir.exists());
        // ...and so is a history log whose best-effort sidecar never made it to disk.
        std::fs::remove_file(dir.meta_path()).unwrap();
        std::fs::write(dir.history_path(), b"").unwrap();
        assert!(dir.exists());
    }
}
