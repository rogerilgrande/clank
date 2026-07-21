//! The allow/ask/deny approval gate: a single consent chokepoint in front of every tool
//! dispatch.
//!
//! A **consent UI, not a security boundary**: a cooperative control for a cooperative
//! model. It does not sandbox or contain a tool (one that runs, runs with the user's full
//! privileges; see the README threat model). Its job is a human veto over the dangerous
//! calls before they happen.
//!
//! Three pieces:
//!
//! - [`ApprovalPolicy`] maps a tool to its default [`Effect`]: most tools
//!   [`Effect::Allow`], the program-running `shell` and `script` [`Effect::Ask`].
//!   `--approve-all` upgrades every `Ask` to `Allow`.
//! - An [`Approver`] resolves an [`Effect::Ask`] into a [`Decision`] and is the *only* thing
//!   that can: the TUI confirm dialog, the headless [`DenyingApprover`], or a test double.
//! - The chokepoint in [`crate::agent`] consults both before every dispatch, records the
//!   outcome, and either runs the tool or feeds back a denial `tool_result`.
//!
//! Tools know nothing of this: it is enforced on the dispatch path, so a newly registered
//! tool is gated by its policy default without any change to its own code.

use std::collections::HashMap;

use async_trait::async_trait;

/// What the gate should do with a tool call before it is dispatched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Run the tool without asking.
    Allow,
    /// Ask a human (via an [`Approver`]) before running it.
    Ask,
    /// Refuse to run it and tell the model not to retry.
    Deny,
}

/// The per-tool default [`Effect`] map, plus the `--approve-all` override.
///
/// A tool not named in the map takes the policy's default effect. `--approve-all`
/// ([`ApprovalPolicy::approve_all`]) upgrades every `Ask` to `Allow`, but deliberately does
/// **not** touch a `Deny`: an explicit policy denial is not something a blanket "yes" should
/// silently override.
#[derive(Debug, Clone)]
pub struct ApprovalPolicy {
    /// Per-tool effect overrides. Tools absent here take `default_effect`.
    effects: HashMap<String, Effect>,
    /// The effect for a tool with no explicit entry.
    default_effect: Effect,
    /// When true, every `Ask` resolves to `Allow` without consulting the approver.
    approve_all: bool,
}

impl Default for ApprovalPolicy {
    /// The default policy per `PLAN.md` §2.8: everything is [`Effect::Allow`] except `shell`
    /// and `script`, which are [`Effect::Ask`]. Read-only and file tools allowing by default is
    /// deliberate: running them *is* the agent's job; the gate exists for the two tools that
    /// execute arbitrary programs (`shell` and `script`), which ask.
    fn default() -> Self {
        let mut effects = HashMap::new();
        effects.insert("shell".to_string(), Effect::Ask);
        // `script` runs a full-stdlib Python interpreter, more capable than a single shell
        // command, so it asks by default exactly like `shell`.
        effects.insert("script".to_string(), Effect::Ask);
        // `subagent` is explicitly `Allow`, not left to the default: the delegation itself is
        // not gated because the child's own tool calls are individually gated by the same shared
        // approver, so gating the wrapper too would double-charge the human. An `Ask` here would
        // also auto-deny in a headless run, making delegation impossible without `--approve-all`.
        effects.insert("subagent".to_string(), Effect::Allow);
        Self {
            effects,
            default_effect: Effect::Allow,
            approve_all: false,
        }
    }
}

impl ApprovalPolicy {
    /// The resolved [`Effect`] for `tool`, applying the `--approve-all` upgrade.
    ///
    /// An unmapped tool takes the default effect. With `approve_all` set, an `Ask` becomes an
    /// `Allow`; a `Deny` is left intact.
    pub fn effect(&self, tool: &str) -> Effect {
        let base = self
            .effects
            .get(tool)
            .copied()
            .unwrap_or(self.default_effect);
        match (base, self.approve_all) {
            (Effect::Ask, true) => Effect::Allow,
            (effect, _) => effect,
        }
    }

    /// Return this policy with `--approve-all` enabled (every `Ask` → `Allow`).
    pub fn approve_all(mut self) -> Self {
        self.approve_all = true;
        self
    }

    /// Set the effect for one tool, overriding its default. Chiefly for tests and any future
    /// policy configuration.
    pub fn with_effect(mut self, tool: impl Into<String>, effect: Effect) -> Self {
        self.effects.insert(tool.into(), effect);
        self
    }

    /// Whether `--approve-all` is in force.
    pub fn is_approve_all(&self) -> bool {
        self.approve_all
    }
}

/// A tool call awaiting an approval decision: what the human is asked to allow or deny.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    /// The tool's name (e.g. `shell`).
    pub tool: String,
    /// A one-line, human-readable summary of the call's input (e.g. the argv).
    pub summary: String,
}

/// The outcome of resolving an [`Effect::Ask`]: run it, or refuse it with a reason.
#[derive(Debug, Clone)]
pub enum Decision {
    /// Run the tool.
    Allow,
    /// Do not run the tool; `reason` explains why (surfaced to the model and recorded).
    Deny {
        /// The human-readable reason the call was refused.
        reason: String,
    },
}

/// Resolves an [`Effect::Ask`] into a [`Decision`]. The single seam behind which the TUI
/// confirm dialog, the headless auto-denier, and tests' scripted approvers all sit.
///
/// The gate consults an approver *only* for [`Effect::Ask`]; `Allow`/`Deny` are resolved
/// from the policy alone. An implementation must never panic: a lost UI or a dropped reply
/// channel is a [`Decision::Deny`], the fail-safe outcome, not a crash.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Decide whether the tool call described by `req` may run.
    async fn decide(&self, req: &ApprovalRequest) -> Decision;
}

/// The headless approver: it cannot ask a human, so every [`Effect::Ask`] becomes a
/// [`Decision::Deny`] with a hint to use `--approve-all` or the TUI.
///
/// This is the fail-safe posture (`AGENTS.md`): with no way to obtain consent, stop rather
/// than proceed. It is also the [`crate::agent::Agent`]'s default approver, so an agent built
/// without an explicit one never silently runs an `Ask` tool.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyingApprover;

#[async_trait]
impl Approver for DenyingApprover {
    async fn decide(&self, _req: &ApprovalRequest) -> Decision {
        Decision::Deny {
            reason: "non-interactive run; re-run with --approve-all or use the TUI".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_asks_for_shell_and_allows_the_rest() {
        let policy = ApprovalPolicy::default();
        assert_eq!(policy.effect("shell"), Effect::Ask);
        // `script` is the other program-running tool, so it asks too (see `script_defaults_to_ask`).
        assert_eq!(policy.effect("script"), Effect::Ask);
        assert_eq!(policy.effect("read_file"), Effect::Allow);
        assert_eq!(policy.effect("list_files"), Effect::Allow);
        assert_eq!(policy.effect("create_file"), Effect::Allow);
        assert_eq!(policy.effect("edit_file"), Effect::Allow);
        // `subagent` is Allow: the delegation itself is not gated (the child's own tool calls
        // are), and an Ask default would break headless delegation.
        assert_eq!(policy.effect("subagent"), Effect::Allow);
        // An unknown tool takes the permissive default (a new tool is not gated until a
        // default is chosen for it).
        assert_eq!(policy.effect("something_new"), Effect::Allow);
    }

    #[test]
    fn script_defaults_to_ask() {
        // `script` runs a Python interpreter with the user's full privileges, so like `shell`
        // it asks by default, and `--approve-all` upgrades that ask to allow.
        let policy = ApprovalPolicy::default();
        assert_eq!(policy.effect("script"), Effect::Ask);
        assert_eq!(
            ApprovalPolicy::default().approve_all().effect("script"),
            Effect::Allow
        );
    }

    #[test]
    fn approve_all_upgrades_ask_to_allow_but_not_deny() {
        let policy = ApprovalPolicy::default()
            .with_effect("locked", Effect::Deny)
            .approve_all();
        assert!(policy.is_approve_all());
        // Ask → Allow under --approve-all.
        assert_eq!(policy.effect("shell"), Effect::Allow);
        // A hard Deny is left intact even under --approve-all.
        assert_eq!(policy.effect("locked"), Effect::Deny);
    }

    #[tokio::test]
    async fn denying_approver_denies_with_a_hint() {
        let request = ApprovalRequest {
            tool: "shell".to_string(),
            summary: r#"["echo","hi"]"#.to_string(),
        };
        match DenyingApprover.decide(&request).await {
            Decision::Deny { reason } => {
                assert!(reason.contains("--approve-all"));
                assert!(reason.contains("TUI"));
            }
            Decision::Allow => panic!("the headless approver must deny an Ask"),
        }
    }
}
