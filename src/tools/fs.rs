//! The filesystem tools: [`ListFiles`], [`ReadFile`], [`CreateFile`], and [`EditFile`].
//!
//! Each pairs a [`ToolSpec`] with a typed input struct (optionals `#[serde(default)]`, no
//! `deny_unknown_fields`) and resolves its `path` against [`ToolCtx::cwd`]: relative paths
//! against the working directory, absolute paths as-is. `clank` is not a sandbox (see the
//! README threat model); these tools deliberately permit absolute paths, and the working
//! directory is only the default context, not a jail. Every failure (a missing file,
//! non-UTF-8 bytes, an overwrite attempt) degrades to a [`ToolOutput::error`] the model
//! can read, never a panic.
//!
//! The operations use synchronous `std::fs` rather than `tokio::fs`: the reads are small
//! and one-at-a-time at CLI concurrency, and the crate does not enable tokio's `fs`
//! feature. Process-spawning tools (piece 07) get their own async exec helper.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolOutput, ToolSpec, decode_input};

/// The filesystem tools, in canonical registration order.
///
/// Piece 03 builds the run's [`super::ToolRegistry`] from this (plus later pieces' tools);
/// the order here is the order the model sees and the schema snapshot pins.
pub fn all() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ListFiles::new()),
        Arc::new(ReadFile::new()),
        Arc::new(CreateFile::new()),
        Arc::new(EditFile::new()),
    ]
}

/// Resolve a model-supplied `path` against the context's working directory. A relative
/// path joins onto `ctx.cwd`; an absolute path replaces it (clank is not a sandbox).
fn resolve(ctx: &ToolCtx, path: &str) -> PathBuf {
    ctx.cwd.join(path)
}

/// The `list_files` tool: a non-recursive directory listing.
pub struct ListFiles {
    spec: ToolSpec,
}

/// Input to [`ListFiles`]: an optional directory path (defaults to the working directory).
#[derive(Debug, Deserialize)]
struct ListFilesInput {
    #[serde(default)]
    path: Option<String>,
}

impl ListFiles {
    /// Construct the tool with its static spec.
    pub fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "list_files",
                description: "List the entries in a directory, non-recursively, one per line \
                    as `name<TAB>size_in_bytes`, with directories marked by a trailing `/`. \
                    `path` defaults to the working directory and may be relative to it or \
                    absolute.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Directory to list; relative to the working directory or absolute. Defaults to the working directory."
                        }
                    }
                }),
            },
        }
    }
}

impl Default for ListFiles {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for ListFiles {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: ListFilesInput = match decode_input("list_files", input) {
            Ok(args) => args,
            Err(out) => return out,
        };
        let dir = resolve(ctx, args.path.as_deref().unwrap_or("."));
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                return ToolOutput::error(format!("could not list `{}`: {err}", dir.display()));
            }
        };
        let mut rows: Vec<(String, u64, bool)> = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    return ToolOutput::error(format!("could not list `{}`: {err}", dir.display()));
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.metadata();
            let is_dir = meta.as_ref().is_ok_and(|m| m.is_dir());
            let size = meta.as_ref().map_or(0, |m| m.len());
            rows.push((name, size, is_dir));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = String::new();
        for (name, size, is_dir) in rows {
            let slash = if is_dir { "/" } else { "" };
            out.push_str(&format!("{name}{slash}\t{size}\n"));
        }
        ToolOutput::ok(out)
    }
}

/// The `read_file` tool: return a text file's UTF-8 contents.
pub struct ReadFile {
    spec: ToolSpec,
}

/// Input to [`ReadFile`]: the required path of the file to read.
#[derive(Debug, Deserialize)]
struct ReadFileInput {
    path: String,
}

impl ReadFile {
    /// Construct the tool with its static spec.
    pub fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "read_file",
                description: "Read a text file and return its UTF-8 contents. `path` may be \
                    relative to the working directory or absolute. Binary (non-UTF-8) files \
                    are rejected; very large files are returned truncated.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "File to read; relative to the working directory or absolute."
                        }
                    },
                    "required": ["path"]
                }),
            },
        }
    }
}

impl Default for ReadFile {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for ReadFile {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: ReadFileInput = match decode_input("read_file", input) {
            Ok(args) => args,
            Err(out) => return out,
        };
        let path = resolve(ctx, &args.path);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                return ToolOutput::error(format!("could not read `{}`: {err}", path.display()));
            }
        };
        match String::from_utf8(bytes) {
            Ok(text) => ToolOutput::ok(text),
            Err(_) => ToolOutput::error(format!(
                "`{}` is not valid UTF-8; it appears to be a binary file, which read_file \
                 cannot display.",
                path.display()
            )),
        }
    }
}

/// The `create_file` tool: create a new file, refusing to overwrite an existing one.
pub struct CreateFile {
    spec: ToolSpec,
}

/// Input to [`CreateFile`]: the new file's path and its full contents.
#[derive(Debug, Deserialize)]
struct CreateFileInput {
    path: String,
    content: String,
}

impl CreateFile {
    /// Construct the tool with its static spec.
    pub fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "create_file",
                description: "Create a new file at `path` (relative to the working directory \
                    or absolute) containing `content`, creating parent directories as needed. \
                    Refuses to overwrite an existing file; choose a new path.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path of the new file; relative to the working directory or absolute."
                        },
                        "content": {
                            "type": "string",
                            "description": "The full contents to write to the new file."
                        }
                    },
                    "required": ["path", "content"]
                }),
            },
        }
    }
}

impl Default for CreateFile {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for CreateFile {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: CreateFileInput = match decode_input("create_file", input) {
            Ok(args) => args,
            Err(out) => return out,
        };
        let target = resolve(ctx, &args.path);
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            return ToolOutput::error(format!(
                "could not create parent directories for `{}`: {err}",
                target.display()
            ));
        }
        // `create_new` fails atomically if the path already exists, which is how the
        // no-overwrite guarantee is enforced without a racy exists() pre-check.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
        {
            Ok(mut file) => match file.write_all(args.content.as_bytes()) {
                Ok(()) => ToolOutput::ok(format!(
                    "created `{}` ({} bytes)",
                    target.display(),
                    args.content.len()
                )),
                Err(err) => {
                    ToolOutput::error(format!("could not write `{}`: {err}", target.display()))
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                ToolOutput::error(format!(
                    "refusing to overwrite the existing path `{}`. create_file only creates \
                     new files; use edit_file to modify an existing file, or choose a \
                     different path.",
                    target.display()
                ))
            }
            Err(err) => {
                ToolOutput::error(format!("could not create `{}`: {err}", target.display()))
            }
        }
    }
}

/// The `edit_file` tool: replace an exact substring in an existing file.
pub struct EditFile {
    spec: ToolSpec,
}

/// Input to [`EditFile`]: the file, the exact text to find, its replacement, and whether to
/// replace every occurrence.
#[derive(Debug, Deserialize)]
struct EditFileInput {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

impl EditFile {
    /// Construct the tool with its static spec.
    pub fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "edit_file",
                description: "Edit an existing file by replacing an exact substring. \
                    `old_string` must match the file's contents EXACTLY, including whitespace \
                    and indentation. If it is not found, the edit fails (read the file first \
                    and copy the text verbatim). If it appears more than once, the edit fails \
                    unless `replace_all` is true; otherwise include enough surrounding context \
                    to make `old_string` unique. Use create_file to make a new file.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "File to edit; relative to the working directory or absolute. Must already exist."
                        },
                        "old_string": {
                            "type": "string",
                            "description": "The exact text to replace, matched verbatim including whitespace."
                        },
                        "new_string": {
                            "type": "string",
                            "description": "The text to replace it with."
                        },
                        "replace_all": {
                            "type": "boolean",
                            "description": "Replace every occurrence instead of failing when old_string is ambiguous. Defaults to false."
                        }
                    },
                    "required": ["path", "old_string", "new_string"]
                }),
            },
        }
    }
}

impl Default for EditFile {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for EditFile {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: EditFileInput = match decode_input("edit_file", input) {
            Ok(args) => args,
            Err(out) => return out,
        };

        // An empty `old_string` has no well-defined match position (it "matches" between every
        // character), so reject it up front rather than produce nonsense counts.
        if args.old_string.is_empty() {
            return ToolOutput::error(
                "old_string is empty; provide the exact existing text to replace (use \
                 create_file to make a new file).",
            );
        }

        let path = resolve(ctx, &args.path);
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) => {
                return ToolOutput::error(format!(
                    "could not read `{}` to edit it: {err}",
                    path.display()
                ));
            }
        };

        let count = content.matches(&args.old_string).count();
        let updated = match (count, args.replace_all) {
            (0, _) => {
                return ToolOutput::error(format!(
                    "old_string not found in `{}`; read the file and match exactly, including \
                     whitespace.",
                    path.display()
                ));
            }
            (n, false) if n > 1 => {
                return ToolOutput::error(format!(
                    "old_string appears {n} times in `{}`; it must be unique. Include more \
                     surrounding text to match a single occurrence, or set replace_all to \
                     replace all {n}.",
                    path.display()
                ));
            }
            // Exactly one match, or replace_all with one or more matches.
            (_, true) => content.replace(&args.old_string, &args.new_string),
            (_, false) => content.replacen(&args.old_string, &args.new_string, 1),
        };

        match std::fs::write(&path, updated.as_bytes()) {
            Ok(()) => {
                let replaced = if args.replace_all { count } else { 1 };
                ToolOutput::ok(format!(
                    "edited `{}` ({replaced} replacement{})",
                    path.display(),
                    if replaced == 1 { "" } else { "s" }
                ))
            }
            Err(err) => ToolOutput::error(format!("could not write `{}`: {err}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    fn ctx(dir: &std::path::Path) -> ToolCtx {
        ToolCtx {
            cwd: dir.to_path_buf(),
            spawner: None,
            subagent_depth: 0,
        }
    }

    #[tokio::test]
    async fn list_files_sorts_and_marks_directories() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("banana.txt"), b"yellow").unwrap();
        std::fs::write(dir.path().join("apple.txt"), b"red!!").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let out = ListFiles::new().call(json!({}), &ctx(dir.path())).await;
        assert!(!out.is_error, "{}", out.content);
        // Sorted by name: apple before banana before sub.
        let apple = out.content.find("apple.txt").unwrap();
        let banana = out.content.find("banana.txt").unwrap();
        let sub = out.content.find("sub/").unwrap();
        assert!(
            apple < banana && banana < sub,
            "listing not sorted: {}",
            out.content
        );
        assert!(out.content.contains("apple.txt\t5"));
        assert!(out.content.contains("banana.txt\t6"));
        // A directory is marked with a trailing slash before the tab.
        assert!(out.content.contains("sub/\t"));
    }

    #[tokio::test]
    async fn list_files_defaults_to_the_working_directory() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("only.txt"), b"x").unwrap();
        // No `path` supplied: the cwd is listed.
        let out = ListFiles::new().call(json!({}), &ctx(dir.path())).await;
        assert!(!out.is_error);
        assert!(out.content.contains("only.txt\t1"));
    }

    #[tokio::test]
    async fn list_files_missing_path_is_error() {
        let dir = tempdir().unwrap();
        let out = ListFiles::new()
            .call(json!({ "path": "does-not-exist" }), &ctx(dir.path()))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("could not list"));
    }

    #[tokio::test]
    async fn read_file_returns_utf8_contents() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("hi.txt"), b"hello world").unwrap();
        let out = ReadFile::new()
            .call(json!({ "path": "hi.txt" }), &ctx(dir.path()))
            .await;
        assert!(!out.is_error);
        assert_eq!(out.content, "hello world");
    }

    #[tokio::test]
    async fn read_file_missing_path_is_error_not_panic() {
        let dir = tempdir().unwrap();
        let out = ReadFile::new()
            .call(json!({ "path": "nope.txt" }), &ctx(dir.path()))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("could not read"));
    }

    #[tokio::test]
    async fn read_file_rejects_binary() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("blob.bin"), [0xff, 0xfe, 0x00, 0x01]).unwrap();
        let out = ReadFile::new()
            .call(json!({ "path": "blob.bin" }), &ctx(dir.path()))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("binary"));
    }

    #[tokio::test]
    async fn read_file_truncates_past_the_cap() {
        let dir = tempdir().unwrap();
        let big = "a".repeat(crate::tools::MAX_TOOL_OUTPUT_BYTES + 5_000);
        std::fs::write(dir.path().join("big.txt"), &big).unwrap();
        let out = ReadFile::new()
            .call(json!({ "path": "big.txt" }), &ctx(dir.path()))
            .await;
        assert!(!out.is_error);
        assert!(out.content.contains("[truncated 5000 bytes]"));
        assert!(out.content.len() < big.len());
    }

    #[tokio::test]
    async fn create_file_writes_and_makes_parents() {
        let dir = tempdir().unwrap();
        let out = CreateFile::new()
            .call(
                json!({ "path": "nested/deep/new.txt", "content": "fresh" }),
                &ctx(dir.path()),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        let written = std::fs::read_to_string(dir.path().join("nested/deep/new.txt")).unwrap();
        assert_eq!(written, "fresh");
    }

    #[tokio::test]
    async fn create_file_refuses_overwrite() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("exists.txt"), b"old").unwrap();
        let out = CreateFile::new()
            .call(
                json!({ "path": "exists.txt", "content": "new" }),
                &ctx(dir.path()),
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("refusing to overwrite"));
        // The original content is untouched.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("exists.txt")).unwrap(),
            "old"
        );
    }

    #[tokio::test]
    async fn absolute_path_escapes_the_working_directory() {
        let cwd = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        let target = elsewhere.path().join("abs.txt");
        // The cwd is `cwd`, but an absolute path is honored as-is: clank is not a sandbox.
        let out = CreateFile::new()
            .call(
                json!({ "path": target.to_str().unwrap(), "content": "x" }),
                &ctx(cwd.path()),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(target.exists());
    }

    #[tokio::test]
    async fn create_file_refusal_points_at_edit_file() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("exists.txt"), b"old").unwrap();
        let out = CreateFile::new()
            .call(
                json!({ "path": "exists.txt", "content": "new" }),
                &ctx(dir.path()),
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("edit_file"), "{}", out.content);
    }

    #[tokio::test]
    async fn edit_file_replaces_a_unique_match() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"hello world").unwrap();
        let out = EditFile::new()
            .call(
                json!({ "path": "f.txt", "old_string": "hello", "new_string": "goodbye" }),
                &ctx(dir.path()),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "goodbye world"
        );
    }

    #[tokio::test]
    async fn edit_file_missing_old_string_is_an_error() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"hello world").unwrap();
        let out = EditFile::new()
            .call(
                json!({ "path": "f.txt", "old_string": "absent", "new_string": "x" }),
                &ctx(dir.path()),
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("not found"), "{}", out.content);
        // The file is left untouched on a failed edit.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "hello world"
        );
    }

    #[tokio::test]
    async fn edit_file_ambiguous_match_reports_the_count() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"a a a").unwrap();
        let out = EditFile::new()
            .call(
                json!({ "path": "f.txt", "old_string": "a", "new_string": "b" }),
                &ctx(dir.path()),
            )
            .await;
        assert!(out.is_error);
        // The count (3) and the replace_all suggestion are both reported.
        assert!(out.content.contains('3'), "{}", out.content);
        assert!(out.content.contains("replace_all"), "{}", out.content);
        // Nothing was written.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "a a a"
        );
    }

    #[tokio::test]
    async fn edit_file_replace_all_replaces_every_occurrence() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"a a a").unwrap();
        let out = EditFile::new()
            .call(
                json!({
                    "path": "f.txt",
                    "old_string": "a",
                    "new_string": "b",
                    "replace_all": true
                }),
                &ctx(dir.path()),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("3 replacements"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "b b b"
        );
    }

    #[tokio::test]
    async fn edit_file_is_whitespace_exact() {
        let dir = tempdir().unwrap();
        // The file indents with a TAB; a near-miss indented with spaces must NOT match (it is
        // not even a substring), so whitespace really is matched exactly.
        std::fs::write(dir.path().join("code.rs"), b"\tlet x = 1;\n").unwrap();
        let out = EditFile::new()
            .call(
                json!({
                    "path": "code.rs",
                    "old_string": "    let x = 1;",
                    "new_string": "    let x = 2;"
                }),
                &ctx(dir.path()),
            )
            .await;
        assert!(
            out.is_error,
            "a space-indented near-miss must not match a tab"
        );
        assert!(out.content.contains("not found"));
        // The exact match, with the real tab indentation, succeeds.
        let out = EditFile::new()
            .call(
                json!({
                    "path": "code.rs",
                    "old_string": "\tlet x = 1;",
                    "new_string": "\tlet x = 2;"
                }),
                &ctx(dir.path()),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("code.rs")).unwrap(),
            "\tlet x = 2;\n"
        );
    }

    #[tokio::test]
    async fn edit_file_missing_file_is_an_error_not_a_panic() {
        let dir = tempdir().unwrap();
        let out = EditFile::new()
            .call(
                json!({ "path": "nope.txt", "old_string": "a", "new_string": "b" }),
                &ctx(dir.path()),
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("could not read"));
    }

    #[test]
    fn edit_file_schema_is_the_model_facing_contract() {
        let edit = EditFile::new();
        let spec = edit.spec();
        let schema = crate::api::types::ToolSchema {
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            input_schema: spec.input_schema.clone(),
        };
        insta::assert_snapshot!(
            "edit_file_schema",
            serde_json::to_string_pretty(&schema).unwrap()
        );
    }
}
