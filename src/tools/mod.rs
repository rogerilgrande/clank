//! The tool layer: a two-layer model that lets the model call into the host safely.
//!
//! Every tool has two faces:
//!
//! 1. A static [`ToolSpec`] (`name`, `description`, and a JSON-Schema `input_schema`)
//!    that becomes one entry of the request's `tools` array (see
//!    [`ToolRegistry::schemas`]). This is what the *model* sees.
//! 2. A typed input struct it decodes the model's raw JSON arguments into via
//!    [`decode_input`], plus the [`Tool::call`] body that does the work.
//!
//! The defining rule of this layer is that **failure is data, not control flow**. A
//! malformed argument, an unknown tool name, an I/O error: none of them return `Err` or
//! panic. They all become a [`ToolOutput`] with `is_error = true`, which the loop feeds
//! back to the model as a `tool_result` so it can read the message and correct itself. A
//! panicking tool would kill the whole turn; an error *output* costs the model one round
//! trip. Every output also passes through a shared size cap (applied by [`ToolOutput::ok`]
//! and [`ToolOutput::error`], bounded by [`MAX_TOOL_OUTPUT_BYTES`]) so one runaway tool
//! cannot blow up the request payload or crowd out the model's context.
//!
//! Tools know nothing of configuration, the UI, or the client; they depend on
//! [`crate::api::types`] only for [`crate::api::types::ToolSchema`]. Adding a tool in a
//! later piece is additive: implement [`Tool`], then register it.

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::api::types::ToolSchema;

pub mod exec;
pub mod fs;
pub mod script;
pub mod shell;
pub mod subagent;

/// The default tool set a run registers: the filesystem tools ([`fs::all`]), [`shell`],
/// [`script`], and [`subagent`], in the canonical order of PLAN.md §2.3.
///
/// One assembly point so every entry (the headless `run` command, the TUI launcher, and a
/// spawned subagent) offers the model the same tools in the same order. That uniformity is
/// what "a subagent has the same tools" means: a child rebuilds its registry from this same
/// function, so it can itself delegate (bounded by the depth budget in [`ToolCtx`]). Adding a
/// tool is additive: implement [`Tool`], append it here (and give it an approval default in
/// [`crate::approval::ApprovalPolicy`]).
pub fn default_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    let mut tools = fs::all();
    tools.extend(shell::all());
    tools.extend(script::all());
    tools.extend(subagent::all());
    tools
}

/// The maximum size, in bytes, of a [`ToolOutput`]'s `content`.
///
/// Anything longer is truncated (see [`ToolOutput::ok`]) so a single tool result (a huge
/// file, a chatty command) cannot bloat the request payload or crowd out the model's
/// context window. Roughly 30 KB is generous for text a model needs to reason over.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 30_000;

/// The static, model-facing descriptor of a tool: exactly one entry of the request `tools`
/// array.
#[derive(Debug)]
pub struct ToolSpec {
    /// The tool's name, matched against a `tool_use` block's `name`.
    pub name: &'static str,
    /// A concise, model-facing description of what the tool does, its defaults, and its
    /// limits.
    pub description: &'static str,
    /// The JSON Schema for the tool's input object, built once with `serde_json::json!`.
    pub input_schema: Value,
}

/// A tool the model can invoke: a [`ToolSpec`] the model sees plus a [`Tool::call`] body
/// that runs when the model asks for it.
///
/// Implementations must be `Send + Sync` (the registry stores them behind `Arc` and the
/// loop calls them across `.await` points) and must **never panic**: every input or
/// execution failure is returned as a [`ToolOutput`] with `is_error = true` instead.
#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    /// The tool's static descriptor.
    fn spec(&self) -> &ToolSpec;

    /// Run the tool against the model-supplied `input` (raw JSON) in the context `ctx`.
    ///
    /// Never panics; a malformed `input` or a failed operation comes back as
    /// [`ToolOutput::error`], which the loop relays to the model so it can self-correct.
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput;
}

/// The result of a [`Tool::call`], as it will be relayed to the model in a `tool_result`.
///
/// `is_error` becomes the `tool_result` block's `is_error` flag: a failed tool is a normal,
/// recoverable event the model reads and reacts to, not an exception the loop must catch.
#[derive(Debug)]
pub struct ToolOutput {
    /// The textual result the model sees.
    pub content: String,
    /// Whether the call failed. `true` marks the `tool_result` as an error.
    pub is_error: bool,
}

impl ToolOutput {
    /// A successful result carrying `content`, capped at [`MAX_TOOL_OUTPUT_BYTES`].
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: cap(content.into()),
            is_error: false,
        }
    }

    /// A failed result carrying an explanatory `message`, capped at
    /// [`MAX_TOOL_OUTPUT_BYTES`]. The message is written for the model to read and act on.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: cap(message.into()),
            is_error: true,
        }
    }
}

/// Ambient context passed to every [`Tool::call`].
///
/// It carries the working directory plus the machinery the [`subagent`] tool needs: an
/// optional [`subagent::SubagentSpawner`] and the recursion budget. Tools stay ignorant of
/// approval and session recording; those are enforced at the loop's dispatch chokepoint, not
/// here.
///
/// `Debug` is hand-written because a `dyn SubagentSpawner` is not `Debug`; it reports whether
/// a spawner is present rather than its contents.
#[derive(Clone)]
pub struct ToolCtx {
    /// The working directory that relative tool paths resolve against.
    pub cwd: std::path::PathBuf,
    /// The spawner the [`subagent`] tool delegates to, or `None` when subagents are not wired
    /// for this run (the tool then returns an error output rather than spawning).
    pub spawner: Option<Arc<dyn subagent::SubagentSpawner>>,
    /// The remaining subagent-nesting budget: how many further levels of subagent may still be
    /// spawned from here.
    ///
    /// **Invariant (the recursion backstop):** the [`subagent`] tool refuses to spawn when this
    /// is `0`, and every spawn builds the child with `subagent_depth - 1`. Because the budget
    /// strictly decreases on each level and spawning stops at `0`, an unbounded
    /// subagent-in-subagent chain is impossible even if the model keeps requesting one; the
    /// deepest permitted call bottoms out at an error `tool_result`, never another loop.
    pub subagent_depth: u8,
}

impl std::fmt::Debug for ToolCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCtx")
            .field("cwd", &self.cwd)
            .field("spawner", &self.spawner.as_ref().map(|_| "<spawner>"))
            .field("subagent_depth", &self.subagent_depth)
            .finish()
    }
}

/// Decode a tool's raw JSON `input` into its typed argument struct `T`, turning a serde
/// failure into a model-readable [`ToolOutput::error`] rather than an `Err` the loop would
/// have to unwind.
///
/// The error text names the tool and quotes serde's message (which names the offending
/// field), e.g. `invalid input for read_file: missing field `path``, so the model can fix
/// its call on the next turn. Input structs should mark optionals `#[serde(default)]` and
/// must never use `deny_unknown_fields` (the model may send fields this version ignores).
pub fn decode_input<T: DeserializeOwned>(tool: &str, input: Value) -> Result<T, ToolOutput> {
    serde_json::from_value(input)
        .map_err(|err| ToolOutput::error(format!("invalid input for {tool}: {err}")))
}

/// Truncate `content` to [`MAX_TOOL_OUTPUT_BYTES`] on a UTF-8 boundary, appending a
/// `\n[truncated <n> bytes]` marker when anything was dropped. The single chokepoint every
/// output flows through via the [`ToolOutput`] constructors.
fn cap(content: String) -> String {
    if content.len() <= MAX_TOOL_OUTPUT_BYTES {
        return content;
    }
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while !content.is_char_boundary(end) {
        end -= 1;
    }
    let dropped = content.len() - end;
    let mut out = content;
    out.truncate(end);
    out.push_str(&format!("\n[truncated {dropped} bytes]"));
    out
}

/// The set of tools available to a run: the request `tools` array and the dispatcher that
/// routes a `tool_use` to its implementation.
///
/// Registration order is emission order: [`ToolRegistry::schemas`] returns specs in the
/// order tools were added, which is the order the model sees and which the schema snapshot
/// test pins. Adding a tool in a later piece is additive: implement [`Tool`], register it.
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `tool`, appending it to the emission and dispatch order. Returns `&mut self`
    /// so registrations can be chained.
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> &mut Self {
        self.tools.push(tool);
        self
    }

    /// The wire `tools` array: one [`ToolSchema`] per registered tool, in registration
    /// order. This is exactly what a request's `tools` field carries.
    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.tools
            .iter()
            .map(|tool| {
                let spec = tool.spec();
                ToolSchema {
                    name: spec.name.to_string(),
                    description: spec.description.to_string(),
                    input_schema: spec.input_schema.clone(),
                }
            })
            .collect()
    }

    /// Whether no tools are registered (a request omits its `tools` field when empty).
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// The number of registered tools.
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// Dispatch a `tool_use` to the tool named `name`.
    ///
    /// An unknown name is not a crash: it returns a [`ToolOutput::error`] listing the
    /// available names so the model can retry with a valid one. A known tool's own
    /// input or execution failures likewise come back as error outputs.
    pub async fn dispatch(&self, name: &str, input: Value, ctx: &ToolCtx) -> ToolOutput {
        match self.tools.iter().find(|tool| tool.spec().name == name) {
            Some(tool) => tool.call(input, ctx).await,
            None => {
                let available = self
                    .tools
                    .iter()
                    .map(|tool| tool.spec().name)
                    .collect::<Vec<_>>()
                    .join(", ");
                ToolOutput::error(format!("unknown tool `{name}`; available: {available}"))
            }
        }
    }
}

impl FromIterator<Arc<dyn Tool>> for ToolRegistry {
    fn from_iter<I: IntoIterator<Item = Arc<dyn Tool>>>(iter: I) -> Self {
        Self {
            tools: iter.into_iter().collect(),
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
    async fn unknown_tool_yields_error_output() {
        let registry: ToolRegistry = fs::all().into_iter().collect();
        let dir = tempdir().unwrap();
        let out = registry
            .dispatch("frobnicate", json!({}), &ctx(dir.path()))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("unknown tool `frobnicate`"));
        // The available names are listed so the model can retry with a real one.
        assert!(out.content.contains("list_files"));
        assert!(out.content.contains("read_file"));
        assert!(out.content.contains("create_file"));
    }

    #[tokio::test]
    async fn malformed_input_yields_decode_error_output() {
        // `read_file` requires `path`; omitting it must produce a decode error output that
        // names the missing field (via serde) so the model can correct itself.
        let dir = tempdir().unwrap();
        let out = fs::ReadFile::new().call(json!({}), &ctx(dir.path())).await;
        assert!(out.is_error);
        assert!(out.content.contains("invalid input for read_file"));
        assert!(out.content.contains("path"));
    }

    #[tokio::test]
    async fn dispatch_routes_to_the_named_tool() {
        let registry: ToolRegistry = fs::all().into_iter().collect();
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"hi").unwrap();
        let out = registry
            .dispatch("read_file", json!({ "path": "f.txt" }), &ctx(dir.path()))
            .await;
        assert!(!out.is_error);
        assert_eq!(out.content, "hi");
    }

    #[test]
    fn output_cap_truncates_with_marker() {
        let big = "x".repeat(MAX_TOOL_OUTPUT_BYTES + 42);
        let out = ToolOutput::ok(big);
        assert!(!out.is_error);
        assert!(out.content.contains("[truncated 42 bytes]"));
        assert!(out.content.len() <= MAX_TOOL_OUTPUT_BYTES + "\n[truncated 42 bytes]".len());
    }

    #[test]
    fn output_under_the_cap_is_untouched() {
        let out = ToolOutput::ok("small");
        assert_eq!(out.content, "small");
    }

    #[test]
    fn schemas_are_the_wire_tools_array() {
        let registry: ToolRegistry = fs::all().into_iter().collect();
        let schemas = registry.schemas();
        assert_eq!(schemas.len(), 4);
        // Registration order is emission order.
        assert_eq!(schemas[0].name, "list_files");
        assert_eq!(schemas[1].name, "read_file");
        assert_eq!(schemas[2].name, "create_file");
        assert_eq!(schemas[3].name, "edit_file");
        // This serialized array is exactly what the API receives as `tools`.
        let json = serde_json::to_string_pretty(&schemas).unwrap();
        insta::assert_snapshot!("fs_tool_schemas", json);
    }

    #[test]
    fn default_tools_are_the_fs_tools_then_shell_then_script_then_subagent() {
        let registry: ToolRegistry = default_tools().into_iter().collect();
        let names: Vec<String> = registry.schemas().into_iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            [
                "list_files",
                "read_file",
                "create_file",
                "edit_file",
                "shell",
                "script",
                "subagent"
            ]
        );
    }
}
