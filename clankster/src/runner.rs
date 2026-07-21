//! Discovering, running, and validating scripts against the compiled `clank` binary.
//!
//! `run` drives each script end to end: parse it, build the stub responses, create an
//! isolated temp environment (a `home/` and a `project/`), start a per-script stub server,
//! then run each step's command with the ambient `CLANK_*`/`ANTHROPIC_*` env scrubbed and
//! re-set to point at the stub. Scripts run in parallel (rayon), each fully isolated;
//! `-j 1` forces serial. `validate` parses and sanity-checks scripts without executing
//! them.
//!
//! The harness never panics: a script that fails to parse or set up becomes a synthetic
//! failing step, and a step whose command cannot be spawned becomes a failing step, so a
//! broken fixture yields a readable FAIL rather than a crash.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, anyhow, bail};
use rayon::prelude::*;

use clank::api::types::MessagesRequest;

use crate::expect::{Outcome, evaluate, substitute_session_id};
use crate::script::{Script, Step, build_responses};
use crate::stub::StubServer;

/// The dummy API key the harness sets. Deliberately not a real key pattern.
const DUMMY_API_KEY: &str = "clankster-dummy";

/// Run the scripts under `target` (a file or directory) and print per-step results.
///
/// Returns `true` iff every step passed. `jobs` controls parallelism (`Some(1)` serial,
/// `None` the rayon default).
pub fn run(target: &Path, jobs: Option<usize>, verbose: bool) -> Result<bool> {
    let scripts = discover(target)?;
    if scripts.is_empty() {
        bail!("no .yaml scripts found under {}", target.display());
    }
    let clank = clank_binary()?;

    let reports = run_all(&scripts, &clank, jobs)?;

    print_reports(&reports, verbose);
    let summary = Summary::of(&reports);
    println!(
        "\n{} scripts, {} steps: {} passed, {} failed",
        summary.scripts, summary.steps, summary.passed, summary.failed
    );
    Ok(summary.failed == 0)
}

/// Parse and sanity-check the scripts under `target` without running them, printing one
/// line per script. Returns `true` iff every script parsed and converted cleanly.
pub fn validate(target: &Path, verbose: bool) -> Result<bool> {
    let scripts = discover(target)?;
    if scripts.is_empty() {
        bail!("no .yaml scripts found under {}", target.display());
    }

    let mut ok = true;
    for path in &scripts {
        match validate_one(path) {
            Ok(report) => {
                let tag = if report.warning.is_some() {
                    "WARN"
                } else {
                    "OK"
                };
                let mut line = format!("[{tag:<4}] {}", path.display());
                if let Some(warning) = &report.warning {
                    line.push_str(": ");
                    line.push_str(warning);
                }
                if verbose {
                    line.push_str(&format!(
                        "  (model_turns: {}, steps: {})",
                        report.model_turns, report.steps
                    ));
                }
                println!("{line}");
            }
            Err(err) => {
                ok = false;
                println!("[FAIL] {}: {err:#}", path.display());
            }
        }
    }
    Ok(ok)
}

// discovery

/// Resolve `target` to a sorted list of script paths: a single file, or every `*.yaml` /
/// `*.yml` under a directory (recursively).
fn discover(target: &Path) -> Result<Vec<PathBuf>> {
    let meta =
        std::fs::metadata(target).with_context(|| format!("accessing {}", target.display()))?;
    let mut scripts = Vec::new();
    if meta.is_file() {
        scripts.push(target.to_path_buf());
    } else if meta.is_dir() {
        collect_yaml(target, &mut scripts)?;
        scripts.sort();
    }
    Ok(scripts)
}

fn collect_yaml(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("reading directory {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading an entry in {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat-ing {}", path.display()))?;
        if file_type.is_dir() {
            collect_yaml(&path, out)?;
        } else if is_yaml(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn is_yaml(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("yaml") | Some("yml")
    )
}

/// Whether `key` is a proxy-configuration environment variable (either case).
fn is_proxy_var(key: &str) -> bool {
    matches!(
        key.to_ascii_uppercase().as_str(),
        "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY"
    )
}

/// Find the `clank` binary sitting next to the running `clankster` binary (both land in
/// `target/<profile>/`).
fn clank_binary() -> Result<PathBuf> {
    let current = std::env::current_exe().context("locating the clankster binary")?;
    let dir = current
        .parent()
        .ok_or_else(|| anyhow!("the clankster binary has no parent directory"))?;
    let clank = dir.join(format!("clank{}", std::env::consts::EXE_SUFFIX));
    if !clank.exists() {
        bail!(
            "clank binary not found next to clankster at {}\n\
             run `cargo build --workspace --bins` first",
            clank.display()
        );
    }
    Ok(clank)
}

// running

/// Run every script, in parallel or serial per `jobs`. Results come back in input order.
fn run_all(scripts: &[PathBuf], clank: &Path, jobs: Option<usize>) -> Result<Vec<ScriptReport>> {
    match jobs {
        Some(1) => Ok(scripts.iter().map(|path| run_script(path, clank)).collect()),
        Some(n) => {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(n)
                .build()
                .context("building the rayon thread pool")?;
            Ok(pool.install(|| {
                scripts
                    .par_iter()
                    .map(|path| run_script(path, clank))
                    .collect()
            }))
        }
        None => Ok(scripts
            .par_iter()
            .map(|path| run_script(path, clank))
            .collect()),
    }
}

/// Run one script, converting any parse/setup failure into a synthetic failing step so the
/// harness never propagates an error out of a single script.
fn run_script(path: &Path, clank: &Path) -> ScriptReport {
    match try_run_script(path, clank) {
        Ok(report) => report,
        Err(err) => ScriptReport::setup_failure(path, &err),
    }
}

fn try_run_script(path: &Path, clank: &Path) -> Result<ScriptReport> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let script: Script =
        serde_yaml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;

    let responses = build_responses(&script.model_turns).context("building stub responses")?;

    let tmp = tempfile::tempdir().context("creating the temp environment")?;
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".clank")).context("creating the temp home dir")?;
    std::fs::create_dir_all(&project).context("creating the temp project dir")?;

    for file in &script.files {
        seed_file(&project, &file.path, &file.content)?;
    }

    let stub = StubServer::start(responses).context("starting the stub model server")?;

    // A session id captured by a `capture_session_id` step, substituted into later steps'
    // args and file-check paths. The id is not knowable when the script is written.
    let mut session_id: Option<String> = None;
    let mut step_reports = Vec::with_capacity(script.steps.len());
    for step in &script.steps {
        step_reports.push(run_and_check(
            step,
            &script,
            clank,
            &home,
            &project,
            &stub,
            session_id.as_deref(),
        ));
        if step.capture_session_id {
            session_id = capture_session_id(&script, clank, &home, &project, &stub.base_url());
        }
    }

    Ok(ScriptReport {
        name: script.meta.name.clone(),
        description: script.meta.description.clone(),
        path: path.to_path_buf(),
        steps: step_reports,
    })
    // `stub` (stopped) and `tmp` (removed) drop here, after every step's assertions,
    // including file checks, have already read from `project`/`home`.
}

/// Write one seeded file under `project`, creating parent directories.
fn seed_file(project: &Path, rel_path: &str, content: &str) -> Result<()> {
    let target = project.join(rel_path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating parents for seed file {}", target.display()))?;
    }
    std::fs::write(&target, content)
        .with_context(|| format!("writing seed file {}", target.display()))?;
    Ok(())
}

/// Run one step's command and evaluate its expectations, producing its [`StepReport`]. A
/// spawn failure becomes a failing step rather than aborting the script.
///
/// `session_id` is the id captured by an earlier step (if any): it is substituted into the
/// argv and threaded into the outcome so file-check paths can reference it too.
fn run_and_check(
    step: &Step,
    script: &Script,
    clank: &Path,
    home: &Path,
    project: &Path,
    stub: &StubServer,
    session_id: Option<&str>,
) -> StepReport {
    let argv: Vec<String> = step
        .args
        .to_argv()
        .iter()
        .map(|arg| substitute_session_id(arg, session_id))
        .collect();
    let before = stub.request_count();
    let before_bodies = stub.request_bodies().len();

    let mut outcome = match run_step(&argv, script, clank, home, project, &stub.base_url()) {
        Ok(outcome) => outcome,
        Err(err) => {
            return StepReport {
                name: step_name(step, &argv),
                passed: false,
                failures: vec![format!("failed to run the command: {err:#}")],
                detail: None,
            };
        }
    };
    outcome.request_count = stub.request_count().saturating_sub(before);
    // The message count of this step's *last* request to the stub (the resumed request, when
    // proving a conversation was replayed).
    let bodies = stub.request_bodies();
    outcome.last_request_messages = bodies
        .get(before_bodies..)
        .and_then(<[String]>::last)
        .and_then(|body| message_count(body));
    outcome.session_id = session_id.map(str::to_owned);

    let failures = evaluate(&step.expect, &outcome);
    StepReport {
        name: step_name(step, &argv),
        passed: failures.is_empty(),
        failures,
        detail: Some(StepDetail {
            argv,
            exit_code: outcome.exit_code,
            request_count: outcome.request_count,
        }),
    }
}

/// The number of `messages` in a captured request body, or `None` if it does not parse as a
/// [`MessagesRequest`]. Reuses clank's own wire type so the count means exactly what clank
/// sent.
fn message_count(body: &str) -> Option<usize> {
    serde_json::from_str::<MessagesRequest>(body)
        .ok()
        .map(|request| request.messages.len())
}

/// After a `capture_session_id` step, read the newest session's id from
/// `clank sessions list --json` (newest first, so the first element is the one the step just
/// created). Best-effort: a failure leaves the id uncaptured, so a dependent step visibly
/// fails on the literal `{session_id}` rather than the harness crashing.
fn capture_session_id(
    script: &Script,
    clank: &Path,
    home: &Path,
    project: &Path,
    base_url: &str,
) -> Option<String> {
    let argv = [
        "sessions".to_string(),
        "list".to_string(),
        "--json".to_string(),
    ];
    let outcome = run_step(&argv, script, clank, home, project, base_url).ok()?;
    let sessions: Vec<serde_json::Value> = serde_json::from_str(&outcome.stdout).ok()?;
    sessions.first()?.get("id")?.as_str().map(str::to_owned)
}

/// Spawn `clank` with the isolated, scrubbed environment and capture its result.
fn run_step(
    argv: &[String],
    script: &Script,
    clank: &Path,
    home: &Path,
    project: &Path,
    base_url: &str,
) -> Result<Outcome> {
    let mut command = Command::new(clank);
    command.args(argv);
    command.current_dir(project);

    // Scrub any ambient CLANK_* / ANTHROPIC_* (and proxy) vars so the host environment
    // cannot leak in. The proxy scrub matters: clank's production client does not set
    // `.no_proxy()`, so an ambient HTTP(S)_PROXY / ALL_PROXY would divert the request meant
    // for the loopback stub, a hermeticity break. `NO_PROXY` is then set belt-and-suspenders
    // so loopback is bypassed even if a proxy var somehow survives.
    for (key, _) in std::env::vars() {
        if key.starts_with("CLANK_") || key.starts_with("ANTHROPIC_") || is_proxy_var(&key) {
            command.env_remove(&key);
        }
    }
    command.env("HOME", home);
    command.env("CLANK_HOME", home.join(".clank"));
    command.env("ANTHROPIC_BASE_URL", base_url);
    command.env("NO_PROXY", "127.0.0.1,localhost");
    command.env("no_proxy", "127.0.0.1,localhost");
    if !script.no_api_key {
        command.env("ANTHROPIC_API_KEY", DUMMY_API_KEY);
    }

    let output = command
        .output()
        .with_context(|| format!("spawning {}", clank.display()))?;

    Ok(Outcome {
        exit_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        request_count: 0, // filled in by the caller from the stub's counter delta.
        last_request_messages: None, // filled in by the caller from the recorded bodies.
        session_id: None, // filled in by the caller from the captured id.
        home_dir: home.to_path_buf(),
        project_dir: project.to_path_buf(),
    })
}

fn step_name(step: &Step, argv: &[String]) -> String {
    if step.name.is_empty() {
        argv.join(" ")
    } else {
        step.name.clone()
    }
}

// validation

/// The result of validating one script.
struct ValidateReport {
    warning: Option<String>,
    model_turns: usize,
    steps: usize,
}

fn validate_one(path: &Path) -> Result<ValidateReport> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let script: Script =
        serde_yaml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;

    // Building the responses catches a malformed model turn (both/neither text & tool_calls).
    build_responses(&script.model_turns).context("model_turns are not valid responses")?;

    let runs_agent = script.steps.iter().any(step_runs_agent);
    let warning = if !script.model_turns.is_empty() && !runs_agent {
        Some("has model_turns but no step runs the agent (`run`)".to_string())
    } else {
        None
    };

    Ok(ValidateReport {
        warning,
        model_turns: script.model_turns.len(),
        steps: script.steps.len(),
    })
}

/// Whether a step invokes the agent (its first argument is the `run` subcommand).
fn step_runs_agent(step: &Step) -> bool {
    step.args.to_argv().first().is_some_and(|arg| arg == "run")
}

// reporting

/// A run report for one script.
struct ScriptReport {
    name: String,
    description: String,
    path: PathBuf,
    steps: Vec<StepReport>,
}

impl ScriptReport {
    /// A synthetic report standing in for a script that could not be parsed or set up.
    fn setup_failure(path: &Path, err: &anyhow::Error) -> Self {
        ScriptReport {
            name: path.display().to_string(),
            description: String::new(),
            path: path.to_path_buf(),
            steps: vec![StepReport {
                name: "setup".to_string(),
                passed: false,
                failures: vec![format!("failed to parse or set up: {err:#}")],
                detail: None,
            }],
        }
    }
}

/// A run report for one step.
struct StepReport {
    name: String,
    passed: bool,
    failures: Vec<String>,
    detail: Option<StepDetail>,
}

/// Extra per-step context printed under `-v`.
struct StepDetail {
    argv: Vec<String>,
    exit_code: Option<i32>,
    request_count: usize,
}

/// A run's aggregate counts.
struct Summary {
    scripts: usize,
    steps: usize,
    passed: usize,
    failed: usize,
}

impl Summary {
    fn of(reports: &[ScriptReport]) -> Self {
        let mut summary = Summary {
            scripts: reports.len(),
            steps: 0,
            passed: 0,
            failed: 0,
        };
        for report in reports {
            for step in &report.steps {
                summary.steps += 1;
                if step.passed {
                    summary.passed += 1;
                } else {
                    summary.failed += 1;
                }
            }
        }
        summary
    }
}

fn print_reports(reports: &[ScriptReport], verbose: bool) {
    for report in reports {
        println!("{}  ({})", report.name, report.path.display());
        if !report.description.is_empty() {
            println!("    {}", report.description);
        }
        for step in &report.steps {
            let mark = if step.passed { "PASS" } else { "FAIL" };
            println!("  [{mark}] {}", step.name);
            if verbose && let Some(detail) = &step.detail {
                println!(
                    "        argv: {:?}  exit: {}  requests: {}",
                    detail.argv,
                    detail
                        .exit_code
                        .map_or_else(|| "signal".to_string(), |code| code.to_string()),
                    detail.request_count
                );
            }
            for failure in &step.failures {
                println!("        - {failure}");
            }
        }
    }
}
