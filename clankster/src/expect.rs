//! The assertion DSL and its evaluation against a step's [`Outcome`].
//!
//! An [`Expectation`] is a tree: leaf checks (`exit_code`, `stdout_contains`,
//! `stdout_regex`, the `stderr_*` twins, `request_count`, and `files`) plus the recursive
//! combinators `all_of`, `any_of`, and `not`. Every field is optional; a node **holds**
//! iff all of its present checks hold (a node is an implicit conjunction of its fields).
//!
//! Evaluation collects failures with a path prefix (`all_of[1].stdout_contains: …`) so a
//! failure points at exactly the sub-expectation that produced it. It distinguishes two
//! kinds of problem:
//!
//! - **failures**: an assertion did not hold. `not` inverts these.
//! - **errors**: a malformed expectation (an invalid regex) or an unreadable asserted
//!   file. These are *never* inverted by `not` and always surface, so an invalid regex is a
//!   step failure rather than something a `not` could accidentally satisfy, and never a
//!   panic.

use std::path::PathBuf;

use regex::Regex;
use serde::Deserialize;

/// A recursive expectation. Every field is optional; the node holds iff all present checks
/// hold. Unknown fields are rejected so a mistyped assertion key is a parse error.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Expectation {
    /// The process exit code must equal this.
    pub exit_code: Option<i32>,
    /// stdout must contain this substring.
    pub stdout_contains: Option<String>,
    /// stdout must match this regex.
    pub stdout_regex: Option<String>,
    /// stderr must contain this substring.
    pub stderr_contains: Option<String>,
    /// stderr must match this regex.
    pub stderr_regex: Option<String>,
    /// The stub must have received exactly this many requests during the step.
    pub request_count: Option<usize>,
    /// The step's final request to the stub must carry at least this many `messages`, proof
    /// that a resumed run replayed the prior conversation into the request.
    pub last_request_min_messages: Option<usize>,
    /// File assertions, each rooted at the temp `home` or `project` dir. A `{session_id}`
    /// placeholder in a path is substituted with the captured session id.
    pub files: Vec<FileCheck>,
    /// Every listed expectation must hold.
    pub all_of: Vec<Expectation>,
    /// At least one listed expectation must hold.
    pub any_of: Vec<Expectation>,
    /// The listed expectation must **not** hold.
    pub not: Option<Box<Expectation>>,
}

/// An assertion about a file produced (or seeded) during a run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileCheck {
    /// The path, relative to `root`.
    pub path: String,
    /// Which temp dir the path is relative to. Defaults to `project`.
    #[serde(default)]
    pub root: Root,
    /// Whether the file must (or must not) exist.
    #[serde(default)]
    pub exists: Option<bool>,
    /// The file's contents must contain this substring.
    #[serde(default)]
    pub contains: Option<String>,
    /// The file's contents must match this regex.
    #[serde(default)]
    pub regex: Option<String>,
    /// The path must be a **directory** with at least this many entries, used to assert that a
    /// run *produced* dirs whose names are not knowable in advance (e.g. a subagent adding a
    /// second session directory).
    #[serde(default)]
    pub min_entries: Option<usize>,
}

/// Which temp directory a [`FileCheck`] path is relative to.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Root {
    /// The isolated `HOME` (and thus `~/.clank`).
    Home,
    /// The project working directory clank runs in. The default.
    #[default]
    Project,
}

/// The observable result of running one step.
pub struct Outcome {
    /// The process exit code, or `None` if it was terminated by a signal.
    pub exit_code: Option<i32>,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// The number of requests the stub received during this step.
    pub request_count: usize,
    /// The number of `messages` in the step's final request to the stub, if one was made and
    /// parsed. `None` when the step made no request (or its body was unparseable).
    pub last_request_messages: Option<usize>,
    /// The session id captured so far in the script, used to substitute `{session_id}` in a
    /// [`FileCheck`] path.
    pub session_id: Option<String>,
    /// The isolated `HOME` directory (for `root: home` file checks).
    pub home_dir: PathBuf,
    /// The project working directory (for `root: project` file checks).
    pub project_dir: PathBuf,
}

/// Failures and hard errors accumulated while evaluating an expectation subtree.
#[derive(Default)]
struct EvalResult {
    /// Assertions that did not hold (invertible by `not`).
    failures: Vec<String>,
    /// Malformed expectations / IO problems (never inverted; always surfaced).
    errors: Vec<String>,
}

impl EvalResult {
    fn merge(&mut self, other: EvalResult) {
        self.failures.extend(other.failures);
        self.errors.extend(other.errors);
    }

    fn holds(&self) -> bool {
        self.failures.is_empty() && self.errors.is_empty()
    }
}

/// Evaluate `expectation` against `outcome`, returning every failure message. An empty
/// result means the step passed; a non-empty result means it failed. Both assertion
/// mismatches and hard errors (invalid regex, unreadable file) are returned.
pub fn evaluate(expectation: &Expectation, outcome: &Outcome) -> Vec<String> {
    let result = eval(expectation, outcome, "");
    let mut all = result.failures;
    all.extend(result.errors);
    all
}

/// Evaluate one node, prefixing every message with `path`.
fn eval(exp: &Expectation, outcome: &Outcome, path: &str) -> EvalResult {
    let mut result = EvalResult::default();

    if let Some(expected) = exp.exit_code
        && outcome.exit_code != Some(expected)
    {
        result.failures.push(format!(
            "{path}exit_code: expected {expected}, got {}",
            describe_exit(outcome.exit_code)
        ));
    }

    check_contains(
        &mut result,
        path,
        "stdout_contains",
        exp.stdout_contains.as_deref(),
        &outcome.stdout,
    );
    check_contains(
        &mut result,
        path,
        "stderr_contains",
        exp.stderr_contains.as_deref(),
        &outcome.stderr,
    );
    check_regex(
        &mut result,
        path,
        "stdout_regex",
        exp.stdout_regex.as_deref(),
        &outcome.stdout,
    );
    check_regex(
        &mut result,
        path,
        "stderr_regex",
        exp.stderr_regex.as_deref(),
        &outcome.stderr,
    );

    if let Some(expected) = exp.request_count
        && outcome.request_count != expected
    {
        result.failures.push(format!(
            "{path}request_count: expected {expected}, got {}",
            outcome.request_count
        ));
    }

    if let Some(min) = exp.last_request_min_messages {
        match outcome.last_request_messages {
            Some(n) if n >= min => {}
            Some(n) => result.failures.push(format!(
                "{path}last_request_min_messages: expected the final request to carry ≥ {min} messages, got {n}"
            )),
            None => result.failures.push(format!(
                "{path}last_request_min_messages: expected ≥ {min}, but no request body was recorded for this step"
            )),
        }
    }

    for (i, file) in exp.files.iter().enumerate() {
        check_file(&mut result, &format!("{path}files[{i}]."), file, outcome);
    }

    for (i, child) in exp.all_of.iter().enumerate() {
        let child_result = eval(child, outcome, &format!("{path}all_of[{i}]."));
        result.merge(child_result);
    }

    if !exp.any_of.is_empty() {
        eval_any_of(&mut result, path, &exp.any_of, outcome);
    }

    if let Some(inner) = &exp.not {
        eval_not(&mut result, path, inner, outcome);
    }

    result
}

/// A leaf `*_contains` check.
fn check_contains(
    result: &mut EvalResult,
    path: &str,
    label: &str,
    needle: Option<&str>,
    haystack: &str,
) {
    if let Some(needle) = needle
        && !haystack.contains(needle)
    {
        result.failures.push(format!(
            "{path}{label}: {needle:?} not found in {}",
            snippet(haystack)
        ));
    }
}

/// A leaf `*_regex` check. An invalid regex is a hard error, never a panic.
fn check_regex(
    result: &mut EvalResult,
    path: &str,
    label: &str,
    pattern: Option<&str>,
    haystack: &str,
) {
    let Some(pattern) = pattern else { return };
    match Regex::new(pattern) {
        Ok(re) if re.is_match(haystack) => {}
        Ok(_) => result.failures.push(format!(
            "{path}{label}: /{pattern}/ did not match {}",
            snippet(haystack)
        )),
        Err(err) => result
            .errors
            .push(format!("{path}{label}: invalid regex /{pattern}/: {err}")),
    }
}

/// A `files[]` check: existence, then (if requested) contents. A `{session_id}` placeholder
/// in the path is substituted with the step's captured session id first.
fn check_file(result: &mut EvalResult, path: &str, file: &FileCheck, outcome: &Outcome) {
    let root = match file.root {
        Root::Home => &outcome.home_dir,
        Root::Project => &outcome.project_dir,
    };
    let rel_path = substitute_session_id(&file.path, outcome.session_id.as_deref());
    let full = root.join(&rel_path);
    let exists = full.exists();

    if let Some(want) = file.exists
        && exists != want
    {
        result.failures.push(format!(
            "{path}exists: expected {want}, but `{}` {}",
            full.display(),
            if exists { "exists" } else { "does not exist" }
        ));
    }

    // A directory-entry-count assertion: the path must be a directory with ≥ `min` entries. A
    // missing/unreadable directory is a *failure* (the expected dirs were not produced), not a
    // harness error; it means the run did not create what was expected.
    if let Some(min) = file.min_entries {
        match std::fs::read_dir(&full) {
            Ok(entries) => {
                let count = entries.flatten().count();
                if count < min {
                    result.failures.push(format!(
                        "{path}min_entries: expected `{}` to be a directory with ≥ {min} entries, got {count}",
                        full.display()
                    ));
                }
            }
            Err(err) => result.failures.push(format!(
                "{path}min_entries: could not read `{}` as a directory: {err}",
                full.display()
            )),
        }
    }

    if file.contains.is_none() && file.regex.is_none() {
        return;
    }

    // A file asserted to have contents that cannot be read is a hard *error* (like an
    // invalid regex): it always surfaces and is never inverted by `not`, per this module's
    // contract. Use `exists` to assert a file is absent.
    let text = match std::fs::read_to_string(&full) {
        Ok(text) => text,
        Err(err) => {
            result.errors.push(format!(
                "{path}: could not read `{}`: {err}",
                full.display()
            ));
            return;
        }
    };

    if let Some(needle) = &file.contains
        && !text.contains(needle.as_str())
    {
        result.failures.push(format!(
            "{path}contains: `{}` does not contain {needle:?}",
            full.display()
        ));
    }
    if let Some(pattern) = &file.regex {
        match Regex::new(pattern) {
            Ok(re) if re.is_match(&text) => {}
            Ok(_) => result.failures.push(format!(
                "{path}regex: `{}` does not match /{pattern}/",
                full.display()
            )),
            Err(err) => result
                .errors
                .push(format!("{path}regex: invalid regex /{pattern}/: {err}")),
        }
    }
}

/// `any_of`: holds iff at least one branch holds. Hard errors in any branch always surface.
fn eval_any_of(result: &mut EvalResult, path: &str, branches: &[Expectation], outcome: &Outcome) {
    let branch_results: Vec<EvalResult> = branches
        .iter()
        .enumerate()
        .map(|(i, branch)| eval(branch, outcome, &format!("{path}any_of[{i}].")))
        .collect();

    // A malformed branch (invalid regex) is a step error regardless of the disjunction.
    for branch in &branch_results {
        result.errors.extend(branch.errors.iter().cloned());
    }

    if !branch_results.iter().any(EvalResult::holds) {
        result.failures.push(format!(
            "{path}any_of: none of {} alternatives held",
            branches.len()
        ));
        for branch in &branch_results {
            result.failures.extend(branch.failures.iter().cloned());
        }
    }
}

/// `not`: holds iff the inner expectation does **not** hold. Inner hard errors are never
/// inverted; they always surface (so `not: { stderr_regex: "[" }` is still a failure).
fn eval_not(result: &mut EvalResult, path: &str, inner: &Expectation, outcome: &Outcome) {
    let inner_result = eval(inner, outcome, &format!("{path}not."));
    result.errors.extend(inner_result.errors.iter().cloned());
    if inner_result.holds() {
        result.failures.push(format!(
            "{path}not: inner expectation unexpectedly held (an excluded condition matched)"
        ));
    }
}

/// Substitute the `{session_id}` placeholder in `template` with `id`, if one is available.
///
/// Shared by [`check_file`] (path substitution) and the runner (argv substitution), so a
/// step can reference a session id captured by an earlier step in both places.
pub(crate) fn substitute_session_id(template: &str, id: Option<&str>) -> String {
    match id {
        Some(id) => template.replace("{session_id}", id),
        None => template.to_string(),
    }
}

/// Render an exit code (or note a signal termination) for a message.
fn describe_exit(code: Option<i32>) -> String {
    match code {
        Some(code) => code.to_string(),
        None => "no exit code (terminated by signal)".to_string(),
    }
}

/// A bounded, quoted snippet of captured output, so a large stream does not flood a
/// failure message.
fn snippet(text: &str) -> String {
    const MAX: usize = 200;
    let trimmed = text.trim();
    if trimmed.len() <= MAX {
        return format!("{trimmed:?}");
    }
    let mut end = MAX;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{:?}…", &trimmed[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(exit: i32, stdout: &str, stderr: &str, request_count: usize) -> Outcome {
        Outcome {
            exit_code: Some(exit),
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            request_count,
            last_request_messages: None,
            session_id: None,
            home_dir: PathBuf::from("/clankster-nonexistent-home"),
            project_dir: PathBuf::from("/clankster-nonexistent-project"),
        }
    }

    /// Build an otherwise-empty expectation and override with a closure, for terse tests.
    fn expectation(build: impl FnOnce(&mut Expectation)) -> Expectation {
        let mut exp = Expectation::default();
        build(&mut exp);
        exp
    }

    #[test]
    fn leaf_checks_pass_and_fail() {
        let out = outcome(0, "hello world", "", 3);

        let pass = expectation(|e| {
            e.exit_code = Some(0);
            e.stdout_contains = Some("hello".into());
            e.request_count = Some(3);
        });
        assert!(evaluate(&pass, &out).is_empty());

        let fail = expectation(|e| {
            e.exit_code = Some(1);
            e.stdout_contains = Some("absent".into());
            e.request_count = Some(9);
        });
        let failures = evaluate(&fail, &out);
        assert_eq!(failures.len(), 3, "{failures:?}");
        assert!(failures.iter().any(|f| f.contains("exit_code")));
        assert!(failures.iter().any(|f| f.contains("stdout_contains")));
        assert!(failures.iter().any(|f| f.contains("request_count")));
    }

    #[test]
    fn all_of_requires_every_branch_and_prefixes_the_path() {
        let out = outcome(0, "ok", "", 0);
        let exp = expectation(|e| {
            e.all_of = vec![
                expectation(|c| c.exit_code = Some(0)),
                expectation(|c| c.stdout_contains = Some("missing".into())),
            ];
        });
        let failures = evaluate(&exp, &out);
        assert_eq!(failures.len(), 1);
        assert!(
            failures[0].starts_with("all_of[1].stdout_contains:"),
            "path prefix wrong: {}",
            failures[0]
        );
    }

    #[test]
    fn any_of_holds_when_one_branch_holds() {
        let out = outcome(2, "nope", "", 0);
        let passing = expectation(|e| {
            e.any_of = vec![
                expectation(|c| c.exit_code = Some(0)), // fails
                expectation(|c| c.exit_code = Some(2)), // holds
            ];
        });
        assert!(evaluate(&passing, &out).is_empty());

        let failing = expectation(|e| {
            e.any_of = vec![
                expectation(|c| c.exit_code = Some(0)),
                expectation(|c| c.exit_code = Some(1)),
            ];
        });
        let failures = evaluate(&failing, &out);
        assert!(failures.iter().any(|f| f.contains("any_of: none of 2")));
    }

    #[test]
    fn not_inverts_a_failure_into_a_pass_and_a_pass_into_a_failure() {
        // The universal panic guard: with no panic in stderr, `not` holds.
        let clean = outcome(0, "", "all good", 0);
        let guard = expectation(|e| {
            e.not = Some(Box::new(expectation(|c| {
                c.stderr_regex = Some("panic|RUST_BACKTRACE".into())
            })));
        });
        assert!(evaluate(&guard, &clean).is_empty());

        // If a panic *is* present, the inner expectation holds, so `not` fails.
        let panicked = outcome(101, "", "thread 'main' panicked at src/x.rs", 0);
        let failures = evaluate(&guard, &panicked);
        assert!(
            failures
                .iter()
                .any(|f| f.contains("not: inner expectation")),
            "{failures:?}"
        );
    }

    #[test]
    fn invalid_regex_is_a_failure_even_inside_not() {
        let out = outcome(0, "", "", 0);

        // Directly: an invalid regex is reported (never a panic).
        let direct = expectation(|e| e.stdout_regex = Some("(".into()));
        let failures = evaluate(&direct, &out);
        assert!(
            failures.iter().any(|f| f.contains("invalid regex")),
            "{failures:?}"
        );

        // Inside `not`: the hard error must still surface; it is not something `not` can
        // invert into a pass.
        let inside_not = expectation(|e| {
            e.not = Some(Box::new(expectation(|c| c.stdout_regex = Some("(".into()))));
        });
        let failures = evaluate(&inside_not, &out);
        assert!(
            failures.iter().any(|f| f.contains("invalid regex")),
            "{failures:?}"
        );
    }

    #[test]
    fn nested_combinators_evaluate_correctly() {
        let out = outcome(0, "done", "", 2);
        // all_of[ any_of[ exit 1, exit 0 ], not[ stderr contains boom ] ]
        let exp = expectation(|e| {
            e.all_of = vec![
                expectation(|c| {
                    c.any_of = vec![
                        expectation(|b| b.exit_code = Some(1)),
                        expectation(|b| b.exit_code = Some(0)),
                    ];
                }),
                expectation(|c| {
                    c.not = Some(Box::new(expectation(|b| {
                        b.stderr_contains = Some("boom".into())
                    })));
                }),
            ];
        });
        assert!(evaluate(&exp, &out).is_empty());
    }

    #[test]
    fn file_checks_read_from_the_right_root() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("out.txt"), "created by clank").unwrap();

        let out = Outcome {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            request_count: 0,
            last_request_messages: None,
            session_id: None,
            home_dir: dir.path().join("home"),
            project_dir: project,
        };

        let pass = expectation(|e| {
            e.files = vec![FileCheck {
                path: "out.txt".into(),
                root: Root::Project,
                exists: Some(true),
                contains: Some("created by clank".into()),
                regex: None,
                min_entries: None,
            }];
        });
        assert!(evaluate(&pass, &out).is_empty());

        let missing = expectation(|e| {
            e.files = vec![FileCheck {
                path: "nope.txt".into(),
                root: Root::Project,
                exists: Some(true),
                contains: None,
                regex: None,
                min_entries: None,
            }];
        });
        assert!(!evaluate(&missing, &out).is_empty());
    }

    #[test]
    fn last_request_min_messages_holds_at_or_above_the_floor() {
        let mut out = outcome(0, "", "", 1);
        out.last_request_messages = Some(3);

        // ≥ floor holds.
        let pass = expectation(|e| e.last_request_min_messages = Some(3));
        assert!(evaluate(&pass, &out).is_empty());
        let pass_lower = expectation(|e| e.last_request_min_messages = Some(2));
        assert!(evaluate(&pass_lower, &out).is_empty());

        // Below the floor fails.
        let fail = expectation(|e| e.last_request_min_messages = Some(4));
        let failures = evaluate(&fail, &out);
        assert!(
            failures
                .iter()
                .any(|f| f.contains("last_request_min_messages")),
            "{failures:?}"
        );

        // No recorded request → fails (a resume that never sent the conversation).
        let mut no_body = outcome(1, "", "", 0);
        no_body.last_request_messages = None;
        let expects = expectation(|e| e.last_request_min_messages = Some(3));
        assert!(!evaluate(&expects, &no_body).is_empty());
    }

    #[test]
    fn file_check_substitutes_the_captured_session_id_in_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let session = home.join(".clank/sessions/s1-2-000000");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("history.jsonl"), "{}\n").unwrap();

        let mut out = outcome(0, "", "", 1);
        out.session_id = Some("s1-2-000000".to_string());
        out.home_dir = home;

        let exp = expectation(|e| {
            e.files = vec![FileCheck {
                path: ".clank/sessions/{session_id}/history.jsonl".into(),
                root: Root::Home,
                exists: Some(true),
                contains: None,
                regex: None,
                min_entries: None,
            }];
        });
        assert!(
            evaluate(&exp, &out).is_empty(),
            "{:?}",
            evaluate(&exp, &out)
        );

        // Without a captured id the placeholder stays literal, so the path does not resolve.
        out.session_id = None;
        assert!(!evaluate(&exp, &out).is_empty());
    }

    #[test]
    fn min_entries_counts_directory_entries() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("home/.clank/sessions");
        // Two "session" subdirectories, mimicking a parent + a subagent child.
        std::fs::create_dir_all(sessions.join("s1-1-000000")).unwrap();
        std::fs::create_dir_all(sessions.join("s2-2-000001")).unwrap();

        let mut out = outcome(0, "", "", 0);
        out.home_dir = dir.path().join("home");

        // ≥2 holds.
        let pass = expectation(|e| {
            e.files = vec![FileCheck {
                path: ".clank/sessions".into(),
                root: Root::Home,
                exists: Some(true),
                contains: None,
                regex: None,
                min_entries: Some(2),
            }];
        });
        assert!(
            evaluate(&pass, &out).is_empty(),
            "{:?}",
            evaluate(&pass, &out)
        );

        // ≥3 fails, and the message names the check.
        let too_few = expectation(|e| {
            e.files = vec![FileCheck {
                path: ".clank/sessions".into(),
                root: Root::Home,
                exists: None,
                contains: None,
                regex: None,
                min_entries: Some(3),
            }];
        });
        let failures = evaluate(&too_few, &out);
        assert!(
            failures.iter().any(|f| f.contains("min_entries")),
            "{failures:?}"
        );

        // A missing directory is a failure (the expected dirs were never produced).
        let missing = expectation(|e| {
            e.files = vec![FileCheck {
                path: "does-not-exist".into(),
                root: Root::Home,
                exists: None,
                contains: None,
                regex: None,
                min_entries: Some(1),
            }];
        });
        assert!(!evaluate(&missing, &out).is_empty());
    }

    #[test]
    fn substitute_session_id_replaces_only_when_present() {
        assert_eq!(
            substitute_session_id("a/{session_id}/b", Some("s9")),
            "a/s9/b"
        );
        assert_eq!(
            substitute_session_id("a/{session_id}/b", None),
            "a/{session_id}/b"
        );
    }

    #[test]
    fn unreadable_asserted_file_is_an_error_not_invertible_by_not() {
        // Asserting the *contents* of a file that cannot be read is a hard error that
        // survives even inside `not`; you cannot satisfy "the file does not contain X" by
        // making the file unreadable.
        let dir = tempfile::tempdir().unwrap();
        let out = Outcome {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            request_count: 0,
            last_request_messages: None,
            session_id: None,
            home_dir: dir.path().join("home"),
            project_dir: dir.path().join("project"),
        };
        let inside_not = expectation(|e| {
            e.not = Some(Box::new(expectation(|c| {
                c.files = vec![FileCheck {
                    path: "absent.txt".into(),
                    root: Root::Project,
                    exists: None,
                    contains: Some("anything".into()),
                    regex: None,
                    min_entries: None,
                }];
            })));
        });
        let failures = evaluate(&inside_not, &out);
        assert!(
            failures.iter().any(|f| f.contains("could not read")),
            "{failures:?}"
        );
    }
}
