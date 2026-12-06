//! Task 1 (red step): workflow step timeouts.
//!
//! What these tests pin down, and which part of the surface they touch:
//!
//! * `turn({ timeout })` — a per-turn limit in milliseconds, like a shell
//!   step's `timeout`. Absent means "no limit"; `0` is a bad-args error that
//!   names `timeout` (it is not silently "no limit" and it is not an
//!   unknown-field parse error).
//! * When the limit expires the turn is cancelled and the step fails with the
//!   coded error `gait.turn.timed_out` (class Transient); a shell step that
//!   hits its own limit reports `gait.shell.timed_out` (class Transient). A
//!   shell step that fails for any other reason reports no code.
//! * Every step result carries `errorCode`: the code string, or `null`.
//! * The code is the assertion everywhere: these tests NEVER match on message
//!   text, so the wording of an error is free to change.
//!
//! Everything here fails against today's code (the `timeout` field is rejected
//! as unknown, and no result carries `errorCode`); the tests must COMPILE
//! against today's code, which is why they read the step results as JSON on
//! the script side instead of naming new Rust fields, and why the `Clock`
//! surface is exercised through `gait_workflow::clock` only.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gait_core::proto::gait::workflow::v1::workflow_event;
use gait_core::proto::gait::workflow::v1::NodeErrorKind;
use gait_workflow::outcome::WorkflowOutcome;
use gait_workflow::run_log::WorkflowRunLog;
use gait_workflow::script::{run_script, ScriptRunOpts};
use gait_workflow::turn_exec::testing::ScriptedTurnExecutor;
use gait_workflow::turn_exec::{TurnExecutor, TurnOutcome, TurnRequest};
use tempfile::TempDir;

/// The code a timed-out turn must report.
const TURN_TIMED_OUT: &str = "gait.turn.timed_out";
/// The code a timed-out shell step must report.
const SHELL_TIMED_OUT: &str = "gait.shell.timed_out";

// ── shared plumbing (same shape as the other script tests) ──────────────────

fn init_git_repo(gait_dir: &Path) {
    std::process::Command::new("git")
        .args(["init", "--initial-branch=main"])
        .current_dir(gait_dir)
        .output()
        .unwrap();
    std::process::Command::new("git")
        .args(["commit", "--allow-empty", "-m", "init"])
        .current_dir(gait_dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "t@t.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "t@t.com")
        .output()
        .unwrap();
}

async fn run_js(
    tmp: &TempDir,
    run_id: &str,
    source: &str,
    exec: Arc<dyn TurnExecutor>,
) -> anyhow::Result<WorkflowOutcome> {
    let script_path = tmp.path().join("wf.js");
    std::fs::write(&script_path, source).unwrap();
    let mut sink = gait_core::embed::CliSink::stdio(true);
    run_script(
        ScriptRunOpts {
            script_path,
            run_id: run_id.to_string(),
            gait_dir: tmp.path().to_path_buf(),
            codebase: tmp.path().to_path_buf(),
            args: vec![],
            force_rerun_nodes: vec![],
            force: false,
            turns: exec,
        },
        &mut sink,
        &mut gait_workflow::observer::NullObserver,
    )
    .await
}

/// Run a script with an outer deadline: a step that is supposed to time out but
/// hangs instead must FAIL this test, not wedge it.
async fn run_js_with_deadline(
    tmp: &TempDir,
    run_id: &str,
    source: &str,
    exec: Arc<dyn TurnExecutor>,
) -> anyhow::Result<WorkflowOutcome> {
    tokio::time::timeout(
        Duration::from_secs(5),
        run_js(tmp, run_id, source, exec),
    )
    .await
    .expect("the run must not hang: a step timeout must fire and cancel the step")
}

/// Run a script that must be REFUSED at once (a bad-args rejection). Bounded so
/// an implementation that treats the rejected value as "no limit" fails the
/// test instead of wedging it.
async fn run_js_bounded(
    tmp: &TempDir,
    run_id: &str,
    source: &str,
    exec: Arc<dyn TurnExecutor>,
) -> anyhow::Result<WorkflowOutcome> {
    match tokio::time::timeout(Duration::from_secs(5), run_js(tmp, run_id, source, exec)).await {
        Ok(res) => res,
        Err(_) => panic!("the step must be refused at once: it ran for 5s instead"),
    }
}

fn log_events(gait_dir: &Path, run_id: &str) -> Vec<workflow_event::Kind> {
    WorkflowRunLog::open(&gait_dir.join("workflow-runs"), run_id)
        .unwrap()
        .read_events()
        .unwrap()
        .into_iter()
        .map(|ev| ev.kind.expect("event must have a kind"))
        .collect()
}

fn err_text(res: anyhow::Result<WorkflowOutcome>) -> String {
    match res {
        Ok(_) => panic!("expected Err"),
        Err(e) => format!("{e:#}"),
    }
}

fn assert_completed(res: anyhow::Result<WorkflowOutcome>, what: &str) {
    assert!(
        matches!(res, Ok(WorkflowOutcome::Completed)),
        "{what} must complete: {res:?}"
    );
}

fn node_errors<'a>(
    events: &'a [workflow_event::Kind],
    node: &str,
) -> Vec<&'a gait_core::proto::gait::workflow::v1::NodeError> {
    events
        .iter()
        .filter_map(|k| match k {
            workflow_event::Kind::NodeError(ne) if ne.node_id == node => Some(ne),
            _ => None,
        })
        .collect()
}

fn node_completed(events: &[workflow_event::Kind], node: &str) -> bool {
    events
        .iter()
        .any(|k| matches!(k, workflow_event::Kind::NodeComplete(nc) if nc.node_id == node))
}

/// A turn executor whose every call never resolves: the only way its step can
/// finish is the step timeout cancelling it.
struct Hanging;

#[async_trait::async_trait(?Send)]
impl TurnExecutor for Hanging {
    async fn run_turn(&self, _req: TurnRequest) -> anyhow::Result<TurnOutcome> {
        std::future::pending::<anyhow::Result<TurnOutcome>>().await
    }
}

/// Hangs on the first call, then delegates to a scripted executor: attempt 1 of
/// a retried step times out, attempt 2 answers.
struct HangOnce {
    calls: AtomicUsize,
    inner: ScriptedTurnExecutor,
}

impl HangOnce {
    fn new(inner: ScriptedTurnExecutor) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            inner,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait(?Send)]
impl TurnExecutor for HangOnce {
    async fn run_turn(&self, req: TurnRequest) -> anyhow::Result<TurnOutcome> {
        let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            return std::future::pending::<anyhow::Result<TurnOutcome>>().await;
        }
        self.inner.run_turn(req).await
    }
}

/// Records that its turn future was DROPPED (cancelled) rather than left to
/// run: a timed-out step must cancel the turn, not abandon it.
#[derive(Default)]
struct ProbeState {
    started: AtomicBool,
    dropped: AtomicBool,
}

/// The handle the test keeps; clones share the state the executor writes.
#[derive(Clone, Default)]
struct CancelProbe(Arc<ProbeState>);

impl CancelProbe {
    fn started(&self) -> bool {
        self.0.started.load(Ordering::SeqCst)
    }

    fn dropped(&self) -> bool {
        self.0.dropped.load(Ordering::SeqCst)
    }
}

struct DropFlag(Arc<ProbeState>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.dropped.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait(?Send)]
impl TurnExecutor for CancelProbe {
    async fn run_turn(&self, _req: TurnRequest) -> anyhow::Result<TurnOutcome> {
        self.0.started.store(true, Ordering::SeqCst);
        let _flag = DropFlag(Arc::clone(&self.0));
        std::future::pending::<anyhow::Result<TurnOutcome>>().await
    }
}

fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Poll `check` for up to `limit`, returning true as soon as it holds.
async fn wait_for(limit: Duration, mut check: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < limit {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    check()
}

// ── 1 ───────────────────────────────────────────────────────────────────────

/// A turn that outlives its `timeout` is cancelled and fails the step with the
/// coded error `gait.turn.timed_out`. `onFail: "continue"` resolves the step to
/// an error result so the script can read the code; the NodeError is logged
/// with kind Continued.
#[tokio::test]
async fn a_timed_out_turn_fails_the_step_with_the_turn_timeout_code() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let source = format!(
        r#"
        await gait.wf.config({{ name: "t" }});
        const r = await gait.wf.turn({{
            id: "slow",
            prompt: "x",
            timeout: 300,
            onFail: "continue",
        }});
        if (!r.error) throw new Error("expected an error result: " + JSON.stringify(r));
        if (r.errorCode !== "{TURN_TIMED_OUT}") {{
            throw new Error("wrong errorCode: " + JSON.stringify(r.errorCode));
        }}
    "#
    );
    let run_id = "turn-timeout-001";

    let res = run_js_with_deadline(&tmp, run_id, &source, Arc::new(Hanging)).await;
    assert_completed(res, "the run (the timed-out step continued)");

    let events = log_events(tmp.path(), run_id);
    let errs = node_errors(&events, "slow");
    assert_eq!(
        errs.len(),
        1,
        "exactly one NodeError for the timed-out turn: {events:?}"
    );
    assert_eq!(
        errs[0].kind,
        NodeErrorKind::Continued as i32,
        "a continued timeout logs kind Continued"
    );
    assert!(
        !node_completed(&events, "slow"),
        "a timed-out turn must not log NodeComplete: {events:?}"
    );
}

// ── 2 ───────────────────────────────────────────────────────────────────────

/// No `timeout` means no limit: the turn runs to completion unchanged, and its
/// result carries `errorCode: null` (not an absent field, not a stale code).
#[tokio::test]
async fn a_turn_without_a_timeout_completes_with_a_null_error_code() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let source = r#"
        await gait.wf.config({ name: "t" });
        const r = await gait.wf.turn({ id: "t", prompt: "x" });
        if (r.output !== "hello") throw new Error("output: " + String(r.output));
        if (r.errorCode !== null) throw new Error("errorCode: " + JSON.stringify(r.errorCode));
    "#;
    let run_id = "turn-timeout-002";

    let mut exec = ScriptedTurnExecutor::new();
    exec.script_text("hello");

    let res = run_js_with_deadline(&tmp, run_id, source, Arc::new(exec)).await;
    assert_completed(res, "the run (a turn with no timeout)");

    let events = log_events(tmp.path(), run_id);
    assert!(
        node_completed(&events, "t"),
        "the turn must complete normally: {events:?}"
    );
    assert!(
        node_errors(&events, "t").is_empty(),
        "a successful turn must not log NodeError: {events:?}"
    );
}

// ── 3 ───────────────────────────────────────────────────────────────────────

/// A timed-out attempt is an ordinary failed attempt: with `retry` it is
/// retried, and the second attempt's result is the step's result.
#[tokio::test]
async fn a_timed_out_attempt_is_retried_and_the_next_attempt_wins() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let source = r#"
        await gait.wf.config({ name: "t" });
        const r = await gait.wf.turn({
            id: "flaky",
            prompt: "x",
            timeout: 200,
            retry: { times: 1, delay: 1 },
        });
        if (r.output !== "ok") throw new Error("output: " + String(r.output));
        if (r.errorCode !== null) throw new Error("errorCode: " + JSON.stringify(r.errorCode));
    "#;
    let run_id = "turn-timeout-003";

    let mut inner = ScriptedTurnExecutor::new();
    inner.script_text("ok");
    let exec = Arc::new(HangOnce::new(inner));

    let res = run_js_with_deadline(&tmp, run_id, source, exec.clone() as Arc<dyn TurnExecutor>).await;
    assert_completed(res, "the run (attempt 1 timed out, attempt 2 answered)");

    assert_eq!(
        exec.calls(),
        2,
        "the executor must be called once per attempt"
    );

    let events = log_events(tmp.path(), run_id);
    assert!(
        node_completed(&events, "flaky"),
        "the retried turn must complete: {events:?}"
    );
    assert!(
        node_errors(&events, "flaky").is_empty(),
        "a timeout that a later attempt recovers from is not a NodeError: {events:?}"
    );
}

// ── 4 ───────────────────────────────────────────────────────────────────────

/// `timeout: 0` is rejected as a bad argument naming `timeout`. It is not
/// silently "no limit", and it is not an unknown-field parse error — the field
/// is part of the step vocabulary now.
#[tokio::test]
async fn a_zero_turn_timeout_is_a_bad_args_error_naming_timeout() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let source = r#"
        await gait.wf.config({ name: "t" });
        await gait.wf.turn({ id: "zero", prompt: "x", timeout: 0 });
    "#;
    let run_id = "turn-timeout-004";

    let text = err_text(run_js_bounded(&tmp, run_id, source, Arc::new(Hanging)).await);
    let lowered = text.to_lowercase();
    assert!(
        lowered.contains("timeout"),
        "the error must name the offending field: {text}"
    );
    assert!(
        !lowered.contains("unknown field"),
        "`timeout` must be a known step field, not a parse error: {text}"
    );
    assert!(
        !lowered.contains("invalid type") && !lowered.contains("invalid value"),
        "a zero timeout must be a bad-args error, not a deserialization error: {text}"
    );

    // Nothing ran: a rejected step writes no NodeStart.
    let events = log_events(tmp.path(), run_id);
    assert!(
        !events.iter().any(
            |k| matches!(k, workflow_event::Kind::NodeStart(ns) if ns.node_id == "zero")
        ),
        "a step rejected before it runs must not write NodeStart: {events:?}"
    );
}

// ── 5 ───────────────────────────────────────────────────────────────────────

/// Shell steps report codes too: a step that hits its own `timeout` reports
/// `gait.shell.timed_out`; a step that fails for any other reason (here an
/// outputSchema violation) reports `errorCode: null`.
#[tokio::test]
async fn shell_timeouts_report_their_code_and_other_shell_failures_report_none() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let slow = serde_json::to_string("sleep 5").unwrap();
    let source = format!(
        r#"
        await gait.wf.config({{ name: "t" }});
        const S = {{ type: "object", required: ["n"], properties: {{ n: {{ type: "number" }} }} }};

        const slow = await gait.wf.shell({{
            id: "slow",
            script: {slow},
            timeout: 50,
            onFail: "continue",
        }});
        if (slow.errorCode !== "{SHELL_TIMED_OUT}") {{
            throw new Error("slow errorCode: " + JSON.stringify(slow.errorCode));
        }}

        const bad = await gait.wf.shell({{
            id: "bad",
            script: "printf nope",
            outputSchema: S,
            onFail: "continue",
        }});
        if (!bad.error) throw new Error("bad: expected an error result: " + JSON.stringify(bad));
        if (bad.errorCode !== null) {{
            throw new Error("bad errorCode: " + JSON.stringify(bad.errorCode));
        }}
    "#
    );
    let run_id = "turn-timeout-005";

    let res = run_js_with_deadline(&tmp, run_id, &source, Arc::new(ScriptedTurnExecutor::new())).await;
    assert_completed(res, "the run (both shell failures continued)");

    let events = log_events(tmp.path(), run_id);
    assert_eq!(
        node_errors(&events, "slow").len(),
        1,
        "one NodeError for the timed-out shell: {events:?}"
    );
    assert_eq!(
        node_errors(&events, "bad").len(),
        1,
        "one NodeError for the schema-violating shell: {events:?}"
    );
}

// ── 6 ───────────────────────────────────────────────────────────────────────

// The d.ts golden lives in `tests/fixtures/gait.d.ts` and is asserted by
// `dts_golden.rs`: `TurnOpts.timeout` and `StepResult.errorCode` are part of
// this task's surface, so the fixture names them (and the renderer does not,
// yet).

// ── 7 ───────────────────────────────────────────────────────────────────────

/// A timed-out turn is CANCELLED: the turn future is dropped at the deadline
/// instead of being left running behind a step that already failed.
#[tokio::test]
async fn a_timed_out_turn_is_cancelled() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let source = format!(
        r#"
        await gait.wf.config({{ name: "t" }});
        const r = await gait.wf.turn({{
            id: "slow",
            prompt: "x",
            timeout: 200,
            onFail: "continue",
        }});
        if (r.errorCode !== "{TURN_TIMED_OUT}") {{
            throw new Error("errorCode: " + JSON.stringify(r.errorCode));
        }}
    "#
    );
    let run_id = "turn-timeout-007";

    let probe = CancelProbe::default();
    let res =
        run_js_with_deadline(&tmp, run_id, &source, Arc::new(probe.clone())).await;
    assert_completed(res, "the run (the timed-out step continued)");

    assert!(
        probe.started(),
        "the turn must have been started"
    );
    assert!(
        probe.dropped(),
        "a timed-out turn must be cancelled (its future dropped), not left running"
    );
}

// ── 8 ───────────────────────────────────────────────────────────────────────

/// A shell step that times out leaves no child behind: the process the step
/// started is gone once the step has failed.
#[tokio::test]
async fn a_timed_out_shell_child_is_reaped() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let pid_file = tmp.path().join("CHILD_PID");
    let script =
        serde_json::to_string(&format!("echo $$ > '{}'; exec sleep 30", pid_file.display()))
            .unwrap();
    let source = format!(
        r#"
        await gait.wf.config({{ name: "t" }});
        const r = await gait.wf.shell({{
            id: "slow",
            script: {script},
            timeout: 150,
            onFail: "continue",
        }});
        if (r.errorCode !== "{SHELL_TIMED_OUT}") {{
            throw new Error("errorCode: " + JSON.stringify(r.errorCode));
        }}
    "#
    );
    let run_id = "turn-timeout-008";

    let res = run_js_with_deadline(&tmp, run_id, &source, Arc::new(ScriptedTurnExecutor::new())).await;
    assert_completed(res, "the run (the timed-out shell continued)");

    let read_pid = || {
        std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
    };
    assert!(
        wait_for(Duration::from_secs(2), || read_pid().is_some()).await,
        "the shell step must have started a child and recorded its pid"
    );
    let pid = read_pid().expect("pid file must hold a pid");

    assert!(
        wait_for(Duration::from_secs(2), || !pid_alive(pid)).await,
        "the timed-out shell's child (pid {pid}) must be gone, not leaked"
    );
}

/// The shell's own children die with it: a shell that starts a background
/// process and waits on it (`sleep 600 & wait`) leaves nothing behind after the
/// step times out.
#[tokio::test]
async fn a_timed_out_shell_grandchild_is_reaped() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let pid_file = tmp.path().join("GRANDCHILD_PID");
    let script = serde_json::to_string(&format!(
        "sleep 600 & echo $! > '{}'; wait",
        pid_file.display()
    ))
    .unwrap();
    let source = format!(
        r#"
        await gait.wf.config({{ name: "t" }});
        const r = await gait.wf.shell({{
            id: "slow",
            script: {script},
            timeout: 300,
            onFail: "continue",
        }});
        if (r.errorCode !== "{SHELL_TIMED_OUT}") {{
            throw new Error("errorCode: " + JSON.stringify(r.errorCode));
        }}
    "#
    );
    let res = run_js_with_deadline(
        &tmp,
        "turn-timeout-008b",
        &source,
        Arc::new(ScriptedTurnExecutor::new()),
    )
    .await;
    assert_completed(res, "the run (the timed-out shell continued)");

    let read_pid = || {
        std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
    };
    let pid = read_pid().expect("the shell recorded its background process");
    assert!(
        wait_for(Duration::from_secs(5), || !pid_alive(pid)).await,
        "the timed-out shell's background process (pid {pid}) must be gone, not leaked"
    );
}

// ── 9 ───────────────────────────────────────────────────────────────────────

/// The limit expires exactly at the deadline: `start + limit_ms` has timed out;
/// one millisecond earlier has not. The predicate is pure, so it is testable
/// without any clock at all.
#[test]
fn timed_out_is_inclusive_at_the_limit() {
    let start = Duration::from_millis(1_000);
    assert!(
        !gait_workflow::clock::timed_out(start, Duration::from_millis(1_999), 1_000),
        "999ms into a 1000ms limit has not expired"
    );
    assert!(
        gait_workflow::clock::timed_out(start, Duration::from_millis(2_000), 1_000),
        "exactly at the limit the step has expired"
    );
    assert!(
        gait_workflow::clock::timed_out(start, Duration::from_millis(2_001), 1_000),
        "past the limit the step has expired"
    );
    assert!(
        gait_workflow::clock::timed_out(
            Duration::from_millis(0),
            Duration::from_millis(25),
            25
        ),
        "the elapsed time is measured from the step's start, not from zero"
    );
}

/// A `FakeClock` sleeps only until the test advances it: `sleep_until` resolves
/// on `advance`, with no real time spent. Everything a step can wait on (a turn
/// deadline, a shell deadline, a hook, a recorded command, a retry backoff)
/// goes through this seam so a test can drive all of them.
#[tokio::test]
async fn fake_clock_sleep_until_resolves_on_advance() {
    use gait_workflow::clock::{Clock, FakeClock};

    let clock = Arc::new(FakeClock::new());
    assert_eq!(clock.now(), Duration::from_millis(0), "a fake clock starts at zero");

    let sleeper = Arc::clone(&clock);
    let sleep = async move {
        sleeper.sleep_until(Duration::from_millis(100)).await;
    };
    let advance = async {
        // Real time here only orders the two futures; it is not what the
        // sleeper waits on.
        tokio::time::sleep(Duration::from_millis(10)).await;
        clock.advance(Duration::from_millis(100));
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(sleep, advance);
    })
    .await
    .expect("sleep_until must resolve once the clock reaches the deadline");

    let dyn_clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
    trait_object_clock_reads_zero(dyn_clock.as_ref());
}

fn trait_object_clock_reads_zero(clock: &dyn gait_workflow::clock::Clock) {
    assert_eq!(
        clock.now(),
        Duration::from_millis(0),
        "the clock trait must be usable behind a trait object"
    );
}
