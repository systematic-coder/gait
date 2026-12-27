// Test-only mock brain. Spawned by the spine in place of `gait __brain`.
// Ignores all argv except `--gait-dir <DIR>`; replays a prebaked frame blob.
use std::io::{Read, Write};

use gait_core::proto::gait::sandbox::v1::{signal, BrainInit, Impulse, Signal};
use prost::Message;

fn arg_value(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

fn read_one_frame(stdin: &mut impl Read) -> Option<Signal> {
    // [version u8][len u32 BE][len bytes].
    let mut hdr = [0u8; 5];
    if stdin.read_exact(&mut hdr).is_err() {
        return None;
    }
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len];
    stdin.read_exact(&mut body).ok()?;
    Signal::decode(body.as_slice()).ok()
}

fn current_scope(init: Option<BrainInit>) -> (u32, u32) {
    // The spine puts the current turn's durable history in BrainInit.  In
    // particular, this is the authoritative run coordinate after a REPL
    // continues a session; invocation count is not a run number (slash
    // commands and other callers can advance those independently).
    match init {
        Some(init) => init
            .events
            .iter()
            .filter_map(|event| Some((event.run?, event.turn?)))
            .max()
            .unwrap_or((0, 0)),
        None => (0, 0),
    }
}

pub fn run() {
    let dir = arg_value("--gait-dir").expect("mock_brain: --gait-dir required");
    let dir = std::path::PathBuf::from(dir);

    #[cfg(unix)]
    if dir.join("mock_report_sigint").exists() {
        let mut action = unsafe {
            // SAFETY: querying the current SIGINT disposition with a null new action is read-only.
            std::mem::zeroed::<libc::sigaction>()
        };
        unsafe {
            // SAFETY: action is valid storage and the new action pointer is null, so no handler is installed.
            libc::sigaction(libc::SIGINT, std::ptr::null(), &mut action);
        }
        let ignored = action.sa_sigaction == libc::SIG_IGN;
        std::fs::write(dir.join("mock_sigint_ignored"), ignored.to_string())
            .expect("mock_brain: could not report SIGINT disposition");
    }

    #[cfg(unix)]
    if dir.join("mock_ignore_term").exists() {
        unsafe {
            // SAFETY: installing SIG_IGN for this test-only child is intentional.
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
        let marker = dir.join(format!("mock_ignoring_term.{}", std::process::id()));
        std::fs::write(marker, b"").expect("mock_brain: could not write SIGTERM marker");
    }

    // mock_exit_before_init: end without reading BrainInit, as a brain that
    // fails at startup does.
    if dir.join("mock_exit_before_init").exists() {
        end(&dir);
        return;
    }

    // mock_frames_on_term.bin: hold SIGTERM until normal frames are written,
    // then replay this fixture before exiting.
    #[cfg(unix)]
    let frames_on_term = dir.join("mock_frames_on_term.bin").exists();
    #[cfg(unix)]
    let mut signals = unsafe {
        // SAFETY: zeroed storage is immediately initialized by sigemptyset.
        std::mem::zeroed::<libc::sigset_t>()
    };
    #[cfg(unix)]
    if frames_on_term {
        unsafe {
            // SAFETY: signals is valid storage for the signal-set operations.
            libc::sigemptyset(&mut signals);
            // SAFETY: signals is initialized and SIGTERM is a valid signal.
            libc::sigaddset(&mut signals, libc::SIGTERM);
            // SAFETY: signals is initialized; changing this thread's mask is intentional.
            libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        }
    }

    let mut stdin = std::io::stdin();
    let init = read_one_frame(&mut stdin).and_then(|signal| match signal.body {
        Some(signal::Body::BrainInit(init)) => Some(init),
        _ => None,
    }); // consume BrainInit so the spine's write completes
        // One temp name per process: two brains may share a gait dir (two sessions
        // of one process), and a shared temp name lets one publish the other's file.
    let pid_tmp = dir.join(format!("mock_pid.{}.tmp", std::process::id()));
    std::fs::write(&pid_tmp, std::process::id().to_string())
        .expect("mock_brain: could not write pid");
    std::fs::rename(pid_tmp, dir.join("mock_pid")).expect("mock_brain: could not publish pid");
    let (run, turn) = current_scope(init);

    // mock_delay_ms: sleep BEFORE sending frames (brain appears silent during delay).
    if let Ok(ms) = std::fs::read_to_string(dir.join("mock_delay_ms")) {
        if let Ok(ms) = ms.trim().parse::<u64>() {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }

    // Step-aware frame selection: invocation N (0-based) replays
    // `mock_frames.<N>.bin` if present, else falls back to `mock_frames.bin`.
    // The step index lives in `mock_step`, which this brain reads then increments.
    // Single-invocation tests never create numbered files, so every step falls
    // back to `mock_frames.bin` — behavior is unchanged for them.
    let step: u32 = std::fs::read_to_string(dir.join("mock_step"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let _ = std::fs::write(dir.join("mock_step"), (step + 1).to_string());
    // Record the brain's own env so tests can prove per-turn causes reach it.
    let traceparent = std::env::var("TRACEPARENT").unwrap_or_default();
    let baggage = std::env::var("BAGGAGE").unwrap_or_default();
    std::fs::write(
        dir.join(format!("mock_env.{step}.txt")),
        format!("TRACEPARENT={traceparent}\nBAGGAGE={baggage}\n"),
    )
    .expect("mock_brain: could not record env");
    let numbered = dir.join(format!("mock_frames.{step}.bin"));
    let numbered_fixture = numbered.exists();
    let frames_path = if numbered_fixture {
        numbered
    } else {
        dir.join("mock_frames.bin")
    };
    let mut stdout = std::io::stdout();
    if let Ok(bytes) = std::fs::read(&frames_path) {
        // Unnumbered fixtures are legacy single-turn fixtures and already use
        // the protocol coordinates expected by their caller. Only the REPL's
        // numbered multi-turn fixtures need rebasing to BrainInit's scope.
        if !numbered_fixture {
            let _ = stdout.write_all(&bytes);
            let _ = stdout.flush();
        } else {
            // Frame fixtures contain envelopes stamped with the first run because
            // they are written before the brain is launched. Rewrite their run
            // coordinate to the one supplied in BrainInit so the normal lifecycle
            // validator sees the mock's events as part of this turn.
            let mut cursor = std::io::Cursor::new(bytes.as_slice());
            let mut rewritten = Vec::new();
            while let Some(frame) = read_one_frame(&mut cursor) {
                if let Some(signal::Body::Append(mut append)) = frame.body {
                    if let Some(event) = append.event.as_mut() {
                        event.run = Some(run);
                        event.turn = Some(turn);
                    }
                    let signal = Signal {
                        corr_id: frame.corr_id,
                        body: Some(signal::Body::Append(append)),
                    };
                    let encoded = signal.encode_to_vec();
                    rewritten.push(1);
                    rewritten.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
                    rewritten.extend_from_slice(&encoded);
                } else {
                    let encoded = frame.encode_to_vec();
                    rewritten.push(1);
                    rewritten.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
                    rewritten.extend_from_slice(&encoded);
                }
            }
            let _ = stdout.write_all(&rewritten);
            let _ = stdout.flush();
        }
    }

    #[cfg(unix)]
    if frames_on_term {
        let mut signal = 0;
        unsafe {
            // SAFETY: signals is initialized and signal is writable storage.
            // SAFETY: SIGALRM is not blocked and its default action ends the mock, so an unstopped mock cannot live on; this is the same 120 s used by mock_hang_ms fixtures.
            libc::alarm(120);
            libc::sigwait(&signals, &mut signal);
        }
        if let Ok(bytes) = std::fs::read(dir.join("mock_frames_on_term.bin")) {
            stdout
                .write_all(&bytes)
                .expect("mock_brain: could not write the on-term frames");
            stdout
                .flush()
                .expect("mock_brain: could not flush the on-term frames");
        }
        return;
    }

    // mock_tool_after_stop: after the test writes mock_go, request one tool and
    // record the answer. mock_tool.bin can provide the impulse, and
    // mock_frames_after_tool.bin can provide frames to write after the answer.
    if dir.join("mock_tool_after_stop").exists() {
        tool_after_stop(&dir, &mut stdin, &mut stdout);
    }
    // mock_hang_ms: sleep AFTER sending frames (brain sends output then hangs).
    // Use this to arm the watchdog then go silent.
    if let Ok(ms) = std::fs::read_to_string(dir.join("mock_hang_ms")) {
        if let Ok(ms) = ms.trim().parse::<u64>() {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
    end(&dir);
}

/// Waits for `mock_go`, then requests one tool after the stop and publishes the
/// Feedback text the spine answered with to `mock_feedback`. An optional
/// `mock_tool.bin` supplies the impulse, and an optional
/// `mock_frames_after_tool.bin` is written after the feedback is published.
fn tool_after_stop(dir: &std::path::Path, stdin: &mut impl Read, stdout: &mut impl Write) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !dir.join("mock_go").exists() {
        if std::time::Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let tool_path = dir.join("mock_tool.bin");
    let (encoded, corr_id) = if tool_path.exists() {
        let bytes = std::fs::read(&tool_path)
            .unwrap_or_else(|error| panic!("mock_brain: could not read mock_tool.bin: {error}"));
        let mut cursor = std::io::Cursor::new(bytes.as_slice());
        let impulse = read_one_frame(&mut cursor)
            .unwrap_or_else(|| panic!("mock_brain: could not decode mock_tool.bin"));
        if cursor.position() as usize != bytes.len()
            || !matches!(impulse.body, Some(signal::Body::Impulse(_)))
        {
            panic!("mock_brain: mock_tool.bin does not contain an Impulse");
        }
        (bytes, impulse.corr_id)
    } else {
        let corr_id = 1;
        let impulse = Signal {
            corr_id,
            body: Some(signal::Body::Impulse(Impulse {
                tool: "shell".into(),
                args: Some(pbjson_types::Struct {
                    fields: [(
                        "command".to_string(),
                        pbjson_types::Value {
                            kind: Some(pbjson_types::value::Kind::StringValue("true".into())),
                        },
                    )]
                    .into_iter()
                    .collect(),
                }),
                ..Default::default()
            })),
        };
        let encoded = impulse.encode_to_vec();
        let mut framed = vec![1u8];
        framed.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
        framed.extend_from_slice(&encoded);
        (framed, corr_id)
    };
    stdout
        .write_all(&encoded)
        .expect("mock_brain: could not write the impulse");
    stdout
        .flush()
        .expect("mock_brain: could not write the impulse");
    while let Some(frame) = read_one_frame(stdin) {
        if frame.corr_id != corr_id {
            continue;
        }
        if let Some(signal::Body::Feedback(feedback)) = frame.body {
            let text = match feedback.result.and_then(|value| value.kind) {
                Some(pbjson_types::value::Kind::StringValue(text)) => text,
                _ => String::new(),
            };
            let tmp = dir.join("mock_feedback.tmp");
            std::fs::write(&tmp, text).expect("mock_brain: could not write feedback");
            std::fs::rename(tmp, dir.join("mock_feedback"))
                .expect("mock_brain: could not publish feedback");
            if let Ok(bytes) = std::fs::read(dir.join("mock_frames_after_tool.bin")) {
                stdout
                    .write_all(&bytes)
                    .expect("mock_brain: could not write frames after tool");
                stdout
                    .flush()
                    .expect("mock_brain: could not flush frames after tool");
            }
            return;
        }
    }
}

/// Ends the brain the way the `mock_stderr` and `mock_exit` files say.
fn end(dir: &std::path::Path) {
    // mock_stderr: text the brain writes to its own stderr before it ends.
    if let Ok(text) = std::fs::read(dir.join("mock_stderr")) {
        std::io::stderr()
            .write_all(&text)
            .expect("write mock stderr");
    }
    // mock_exit: how the brain ends, "abort" (a signal) or an exit status.
    if let Ok(how) = std::fs::read_to_string(dir.join("mock_exit")) {
        if how.trim() == "abort" {
            std::process::abort();
        }
        if let Ok(code) = how.trim().parse() {
            std::process::exit(code);
        }
    }
}
