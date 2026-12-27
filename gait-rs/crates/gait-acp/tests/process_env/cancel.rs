//! Phase 4 integration tests: session/cancel in both turn phases resolves the
//! in-flight prompt with StopReason::Cancelled.
use agent_client_protocol::schema::v1::{
    CancelNotification, CloseSessionRequest, DeleteSessionRequest, ListSessionsRequest,
    LoadSessionRequest, NewSessionRequest, PermissionOptionKind, PromptRequest,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    ResumeSessionRequest, SelectedPermissionOutcome, SessionId, SetSessionModeRequest, StopReason,
};
use agent_client_protocol::{Client, ConnectTo, Responder};
use gait_acp::session_map::SessionMap;
use gait_core::proto::gait::log::v1::PermissionItem;
use gait_proto::gait::sandbox::v1::{Append, Signal, StreamForward, Terminated, signal};
use prost::Message;
use serial_test::serial;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

async fn wait_for_file(path: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if path.exists() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {path:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_markers(dir: &Path, count: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let found = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("mock_ignoring_term.")
            })
            .count();
        if found >= count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for brain markers"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(target_os = "linux")]
async fn assert_exits_soon(pid: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
    loop {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let state = stat
            .rsplit_once(") ")
            .and_then(|(_, rest)| rest.chars().next());
        if state.is_none() || state == Some('Z') {
            return;
        }
        // Keep this deadline well below the 300 ms stop grace, so a missing wait still fails the test.
        assert!(
            tokio::time::Instant::now() < deadline,
            "process {pid} is alive"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
#[serial]
async fn a_cancel_returns_before_the_stop_grace() {
    let (_t, gait_dir, repo) = workspace();
    write_frames(
        &gait_dir,
        0,
        &[forward_event(gait_core::proto::events::assistant_text(
            "working".into(),
        ))],
    );
    std::fs::write(gait_dir.join("mock_hang_ms"), "10000").unwrap();
    let (channel, server) = gait_acp::build_agent(SessionMap::with_gait_dir(gait_dir.clone()))
        .into_channel_and_future();
    tokio::spawn(server);
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        Client.builder().connect_with(channel, async |cx| {
            let sid = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await?
                .session_id;
            let prompt = cx.send_request(PromptRequest::new(sid.clone(), vec!["run".into()]));
            let prompt = tokio::spawn(async move { prompt.block_task().await });
            wait_for_file(&gait_dir.join("mock_pid")).await;
            let started = Instant::now();
            cx.send_notification(CancelNotification::new(sid.clone()))
                .unwrap();
            let listed = cx
                .send_request(ListSessionsRequest::new().cwd(None))
                .block_task()
                .await?;
            let elapsed = started.elapsed();
            let prompt = prompt.await.unwrap()?;
            Ok((listed, prompt.stop_reason, elapsed))
        }),
    )
    .await
    .expect("client run timed out")
    .expect("connection stays alive");
    assert!(
        result.2 < Duration::from_millis(200),
        "list took {:?}",
        result.2
    );
    assert_eq!(result.1, StopReason::Cancelled);
}

#[tokio::test]
#[serial]
async fn a_delete_during_a_turn_does_not_hold_the_dispatch_loop() {
    let (_t, gait_dir, repo) = workspace();
    write_frames(
        &gait_dir,
        0,
        &[forward_event(gait_core::proto::events::assistant_text(
            "working".into(),
        ))],
    );
    std::fs::write(gait_dir.join("mock_hang_ms"), "10000").unwrap();
    let (channel, server) = gait_acp::build_agent(SessionMap::with_gait_dir(gait_dir.clone()))
        .into_channel_and_future();
    tokio::spawn(server);
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        Client.builder().connect_with(channel, async |cx| {
            let sid = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await?
                .session_id;
            let prompt = tokio::spawn({
                let cx = cx.clone();
                let sid = sid.clone();
                async move {
                    cx.send_request(PromptRequest::new(sid, vec!["run".into()]))
                        .block_task()
                        .await
                }
            });
            wait_for_file(&gait_dir.join("mock_pid")).await;
            let before_delete = cx
                .send_request(ListSessionsRequest::new().cwd(Some(repo.clone())))
                .block_task()
                .await?;
            assert!(
                before_delete.sessions.iter().any(|s| s.session_id == sid),
                "session should be listed before delete"
            );
            let started = Instant::now();
            let delete = cx.send_request(DeleteSessionRequest::new(sid.clone()));
            let delete = tokio::spawn(async move { delete.block_task().await });
            let listed = cx
                .send_request(ListSessionsRequest::new().cwd(Some(repo.clone())))
                .block_task()
                .await?;
            let elapsed = started.elapsed();
            let deleted = delete.await.unwrap();
            assert!(deleted.is_ok(), "delete response should be Ok");
            let later = cx
                .send_request(ListSessionsRequest::new().cwd(Some(repo.clone())))
                .block_task()
                .await?;
            let _ = prompt.await;
            Ok((sid, listed, deleted, later, elapsed))
        }),
    )
    .await
    .expect("client run timed out")
    .expect("connection stays alive");
    assert!(
        result.4 < Duration::from_millis(200),
        "list took {:?}",
        result.4
    );
    assert!(!result.3.sessions.iter().any(|s| s.session_id == result.0));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[serial]
async fn a_session_being_deleted_rejects_other_requests() {
    let (_t, gait_dir, repo) = workspace();
    write_frames(
        &gait_dir,
        0,
        &[forward_event(gait_core::proto::events::assistant_text(
            "working".into(),
        ))],
    );
    std::fs::write(gait_dir.join("mock_hang_ms"), "60000").unwrap();
    let (channel, server) = gait_acp::build_agent(SessionMap::with_gait_dir(gait_dir.clone()))
        .into_channel_and_future();
    tokio::spawn(server);
    tokio::time::timeout(
        Duration::from_secs(60),
        Client.builder().connect_with(channel, async |cx| {
            let sid = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await?
                .session_id;
            let prompt = cx.send_request(PromptRequest::new(sid.clone(), vec!["run".into()]));
            wait_for_file(&gait_dir.join("mock_pid")).await;

            let delete = cx.send_request(DeleteSessionRequest::new(sid.clone()));
            let load = cx.send_request(LoadSessionRequest::new(sid.clone(), repo.clone()));
            let resume = cx.send_request(ResumeSessionRequest::new(sid.clone(), repo.clone()));
            let queued_prompt =
                cx.send_request(PromptRequest::new(sid.clone(), vec!["again".into()]));
            let mode = cx.send_request(SetSessionModeRequest::new(sid.clone(), "default"));
            let close = cx.send_request(CloseSessionRequest::new(sid.clone()));
            let second_delete = cx.send_request(DeleteSessionRequest::new(sid.clone()));
            let list = cx.send_request(ListSessionsRequest::new().cwd(Some(repo.clone())));

            let delete = delete.block_task().await;
            let load = load.block_task().await;
            let resume = resume.block_task().await;
            let queued_prompt = queued_prompt.block_task().await;
            let mode = mode.block_task().await;
            let close = close.block_task().await;
            let second_delete = second_delete.block_task().await;
            let list = list.block_task().await?;
            assert!(delete.is_ok(), "first delete response should be Ok");
            macro_rules! assert_closing {
                ($response:expr) => {{
                    let error = $response.expect_err("request should be rejected while closing");
                    let code = error
                        .data
                        .as_ref()
                        .and_then(|data| data.get("code"))
                        .and_then(|code| code.as_str())
                        .expect("closing error should contain a string code");
                    assert!(
                        code.ends_with("session_busy"),
                        "unexpected error code: {code}"
                    );
                }};
            }
            assert_closing!(load);
            assert_closing!(resume);
            assert_closing!(queued_prompt);
            assert_closing!(mode);
            assert_closing!(close);
            assert_closing!(second_delete);
            assert!(
                !list
                    .sessions
                    .iter()
                    .any(|session| session.session_id == sid)
            );
            drop(prompt);
            Ok(())
        }),
    )
    .await
    .expect("client run timed out")
    .expect("connection stays alive");
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[serial]
async fn a_session_being_closed_rejects_a_load() {
    let (_t, gait_dir, repo) = workspace();
    write_frames(
        &gait_dir,
        0,
        &[forward_event(gait_core::proto::events::assistant_text(
            "working".into(),
        ))],
    );
    std::fs::write(gait_dir.join("mock_hang_ms"), "60000").unwrap();
    let (channel, server) = gait_acp::build_agent(SessionMap::with_gait_dir(gait_dir.clone()))
        .into_channel_and_future();
    tokio::spawn(server);
    tokio::time::timeout(
        Duration::from_secs(60),
        Client.builder().connect_with(channel, async |cx| {
            let sid = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await?
                .session_id;
            let prompt = cx.send_request(PromptRequest::new(sid.clone(), vec!["run".into()]));
            wait_for_file(&gait_dir.join("mock_pid")).await;
            let close = cx.send_request(CloseSessionRequest::new(sid.clone()));
            let load = cx.send_request(LoadSessionRequest::new(sid.clone(), repo.clone()));
            let close = close.block_task().await;
            let load = load.block_task().await;
            assert!(close.is_ok(), "close response should be Ok");
            let error = load.expect_err("load should be rejected while closing");
            let code = error
                .data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(|code| code.as_str())
                .expect("closing error should contain a string code");
            assert!(
                code.ends_with("session_busy"),
                "unexpected error code: {code}"
            );
            drop(prompt);
            Ok(())
        }),
    )
    .await
    .expect("client run timed out")
    .expect("connection stays alive");
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[serial]
async fn drain_stops_all_sessions_together_and_kills_brains_that_ignore_sigterm() {
    let (_t, gait_dir, repo) = workspace();
    std::fs::write(gait_dir.join("mock_ignore_term"), b"").unwrap();
    write_frames(
        &gait_dir,
        0,
        &[forward_event(gait_core::proto::events::assistant_text(
            "working".into(),
        ))],
    );
    std::fs::write(gait_dir.join("mock_hang_ms"), "60000").unwrap();
    let map = SessionMap::with_gait_dir(gait_dir.clone());
    let (channel, server) = gait_acp::build_agent(map.clone()).into_channel_and_future();
    tokio::spawn(server);
    tokio::time::timeout(
        Duration::from_secs(60),
        Client.builder().connect_with(channel, async |cx| {
            let mut prompts = Vec::new();
            for n in 1..=6 {
                let sid = cx
                    .send_request(NewSessionRequest::new(repo.clone()))
                    .block_task()
                    .await?
                    .session_id;
                prompts.push(tokio::spawn({
                    let cx = cx.clone();
                    async move {
                        cx.send_request(PromptRequest::new(sid, vec!["run".into()]))
                            .block_task()
                            .await
                    }
                }));
                wait_for_markers(&gait_dir, n).await;
            }
            let started = Instant::now();
            tokio::task::spawn_blocking({
                let map = map.clone();
                move || map.drain()
            })
            .await
            .unwrap();
            assert!(started.elapsed() < Duration::from_millis(1500));
            let mut checked = 0;
            for entry in std::fs::read_dir(&gait_dir).unwrap().filter_map(Result::ok) {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(pid) = name.strip_prefix("mock_ignoring_term.") {
                    checked += 1;
                    assert_exits_soon(pid).await;
                }
            }
            assert_eq!(checked, 6, "expected 6 brain pids to be checked");
            for prompt in prompts {
                let res = prompt.await.expect("prompt task");
                drop(res);
            }
            Ok(())
        }),
    )
    .await
    .expect("client run timed out")
    .expect("connection stays alive");
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[serial]
async fn dropping_the_settle_guard_kills_a_cancelled_brain_that_ignores_sigterm() {
    let (_t, gait_dir, repo) = workspace();
    std::fs::write(gait_dir.join("mock_ignore_term"), b"").unwrap();
    write_frames(
        &gait_dir,
        0,
        &[forward_event(gait_core::proto::events::assistant_text(
            "working".into(),
        ))],
    );
    std::fs::write(gait_dir.join("mock_hang_ms"), "60000").unwrap();
    let map = SessionMap::with_gait_dir(gait_dir.clone());
    let (channel, server) = gait_acp::build_agent(map.clone()).into_channel_and_future();
    tokio::spawn(server);
    tokio::time::timeout(
        Duration::from_secs(60),
        Client.builder().connect_with(channel, async |cx| {
            let sid = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await?
                .session_id;
            let prompt = cx.send_request(PromptRequest::new(sid.clone(), vec!["run".into()]));
            let _prompt = tokio::spawn(async move { prompt.block_task().await });
            wait_for_markers(&gait_dir, 1).await;
            let pid = std::fs::read_dir(&gait_dir)
                .unwrap()
                .filter_map(Result::ok)
                .find_map(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .strip_prefix("mock_ignoring_term.")
                        .and_then(|pid| pid.parse::<u32>().ok())
                })
                .expect("mock brain marker pid");
            cx.send_notification(CancelNotification::new(sid.clone()))
                .unwrap();
            cx.send_request(ListSessionsRequest::new().cwd(None))
                .block_task()
                .await?;
            tokio::task::spawn_blocking({
                let map = map.clone();
                move || drop(map.settle_on_drop())
            })
            .await
            .unwrap();
            assert_exits_soon(&pid.to_string()).await;
            Ok(())
        }),
    )
    .await
    .expect("client run timed out")
    .expect("connection stays alive");
}

fn frame(sig: &Signal) -> Vec<u8> {
    let b = sig.encode_to_vec();
    let mut f = vec![1u8];
    f.extend_from_slice(&(b.len() as u32).to_be_bytes());
    f.extend_from_slice(&b);
    f
}

fn set_brain_exe() {
    unsafe { std::env::set_var("GAIT_BRAIN_EXE", env!("CARGO_BIN_EXE_mock_brain_acp")) };
}

fn init_git_repo(dir: &Path) {
    use std::process::Command;
    let run = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t.com")
            .output()
            .unwrap();
    };
    run(&["init"]);
    run(&["commit", "--allow-empty", "-m", "init"]);
    let _ = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["branch", "-m", "master", "main"])
        .output();
}

fn append_event(body: gait_core::proto::gait::log::v1::event::Body) -> Signal {
    Signal {
        corr_id: 0,
        body: Some(signal::Body::Append(Append {
            event: Some(gait_core::proto::envelope::mint(
                body,
                None,
                gait_core::proto::envelope::EventScope::Step {
                    run: 0,
                    turn: 0,
                    step: 0,
                },
            )),
        })),
    }
}

fn forward_event(body: gait_core::proto::gait::log::v1::event::Body) -> Signal {
    use gait_core::proto::gait::log::v1::{Event, StreamItem, stream_item};
    Signal {
        corr_id: 0,
        body: Some(signal::Body::StreamForward(StreamForward {
            item: Some(StreamItem {
                item: Some(stream_item::Item::Event(Event {
                    body: Some(body),
                    ..Default::default()
                })),
            }),
        })),
    }
}

fn terminated(run_result_json: &str) -> Signal {
    let outcome = if run_result_json.contains("permissions") {
        gait_core::proto::gait::sandbox::v1::FinalizedTurnOutcome::Permissions
    } else {
        gait_core::proto::gait::sandbox::v1::FinalizedTurnOutcome::TextDone
    };
    Signal {
        corr_id: 0,
        body: Some(signal::Body::Terminated(Terminated {
            turn: Some(gait_core::proto::gait::sandbox::v1::FinalizedTurn {
                outcome: outcome as i32,
                message: "ok".into(),
                ..Default::default()
            }),
            failed: false,
        })),
    }
}

fn write_frames(gait_dir: &Path, step: u32, sigs: &[Signal]) {
    let mut blob = Vec::new();
    for s in sigs {
        blob.extend_from_slice(&frame(s));
    }
    std::fs::write(gait_dir.join(format!("mock_frames.{step}.bin")), blob).unwrap();
}

fn perm_item(id: &str, cmd: &str, patterns: &[&str]) -> PermissionItem {
    PermissionItem {
        id: id.to_string(),
        cmd: cmd.to_string(),
        reason: "shell requires permission".to_string(),
        patterns: patterns.iter().map(|s| s.to_string()).collect(),
        tool_name: "shell".to_string(),
        tool_args: None,
        preview: None,
    }
}

fn workspace() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    set_brain_exe();
    let t = tempfile::TempDir::new().unwrap();
    let gait_dir = t.path().join("home");
    std::fs::create_dir_all(&gait_dir).unwrap();
    unsafe { std::env::set_var("GAIT_HOME", &gait_dir) };
    init_git_repo(&gait_dir);
    let repo = t.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    std::fs::create_dir_all(gait_dir.join("inferences/mock")).unwrap();
    std::fs::write(
        gait_dir.join("inferences/mock/inference.textproto"),
        "model: \"mock/model\"\ncompaction_threshold_tokens: 128000\n",
    )
    .unwrap();
    std::fs::write(gait_dir.join("gait.jsonc"), r#"{ "inference": "mock" }"#).unwrap();
    (t, gait_dir, repo)
}

#[tokio::test]
#[serial]
async fn cancel_while_awaiting_permission_overrides_allow() {
    let (_t, gait_dir, repo) = workspace();
    // brain#0 -> AwaitingPermission (one item), then terminate Permissions.
    write_frames(
        &gait_dir,
        0,
        &[
            append_event(gait_core::proto::events::permissions(&[perm_item(
                "tc1",
                "ls",
                &["ls"],
            )])),
            terminated(r#"{"permissions":{}}"#),
        ],
    );
    // No step-1 frames: if the token FAILED and the allow were processed, brain#1
    // would run with no frames and the turn would end EndTurn (or hang) -> the
    // Cancelled assertion would fail. A working token abandons before the allow.

    let map = SessionMap::with_gait_dir(gait_dir.clone());
    let (channel, server) = gait_acp::build_agent(map).into_channel_and_future();
    tokio::spawn(server);

    let (stop, sid) = Client
        .builder()
        .on_receive_request(
            move |req: RequestPermissionRequest,
                  responder: Responder<RequestPermissionResponse>,
                  cx: agent_client_protocol::ConnectionTo<agent_client_protocol::Agent>| {
                async move {
                    // Cancel first (fire-and-forget), then answer Allow-once. The
                    // brief sleep guarantees the adapter processes the notification
                    // (trips the token) before the allow reaches the source's select!.
                    // send_notification returns a #[must_use] Result; discard it.
                    let _ = cx.send_notification(CancelNotification::new(req.session_id.clone()));
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let once = req.options.iter()
                        .find(|o| o.kind == PermissionOptionKind::AllowOnce).unwrap();
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(
                            SelectedPermissionOutcome::new(once.option_id.clone()),
                        ),
                    ))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(channel, async |cx| {
            let sid = cx.send_request(NewSessionRequest::new(repo.clone()))
                .block_task().await?.session_id;
            let sid_str = sid.0.to_string();
            let resp = cx.send_request(PromptRequest::new(sid, vec!["run it".to_string().into()]))
                .block_task().await?;
            Ok((resp.stop_reason, sid_str))
        })
        .await
        .expect("connection stays alive");

    // `stop` is a bare StopReason here: this test's own connect_with uses `?` and
    // returns Ok(resp.stop_reason). After Task 2 the cancel resolves as a normal
    // PromptResponse(Cancelled), so `?` succeeds (no panic at `.expect`).
    assert_eq!(
        stop,
        StopReason::Cancelled,
        "cancel overrides the subsequent allow"
    );
    // The on-disk log is pbjson-serialized: the PermissionsReply oneof field is the
    // lowerCamelCase proto-JSON name "permissionsReply" (matches permission.rs's
    // own assertion — NOT the snake_case/PascalCase spellings).
    let log = std::fs::read_to_string(gait_core::session::live::log_path(&gait_dir, &sid))
        .unwrap_or_default();
    assert!(
        !log.contains("permissionsReply"),
        "cancel must not write a PermissionsReply; got: {log:?}"
    );
}

#[tokio::test]
#[serial]
async fn cancel_running_brain_resolves_cancelled() {
    let (_t, gait_dir, repo) = workspace();
    // brain#0 sends one forwarded event, then hangs (no Terminated). The cascade
    // kill tears it down; completion sees was_cancelled -> Cancelled, regardless
    // of how the severed subprocess finalized.
    write_frames(
        &gait_dir,
        0,
        &[forward_event(gait_core::proto::events::assistant_text(
            "working".into(),
        ))],
    );
    std::fs::write(gait_dir.join("mock_hang_ms"), "10000").unwrap();

    let map = SessionMap::with_gait_dir(gait_dir.clone());
    let (channel, server) = gait_acp::build_agent(map).into_channel_and_future();
    tokio::spawn(server);

    let stop = Client
        .builder()
        .connect_with(channel, async |cx| {
            let sid = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await?
                .session_id;
            // Cancel ~300ms in: the brain is spawned and enrolled in the cascade
            // group by then (kill() lands), but nowhere near the 10s hang deadline.
            // `tokio::spawn` (not spawn_local): connect_with does not establish a
            // LocalSet, and the send future is Send.
            let cx2 = cx.clone();
            let sid2 = sid.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = cx2.send_notification(CancelNotification::new(sid2));
            });
            let resp = cx
                .send_request(PromptRequest::new(sid, vec!["run it".to_string().into()]))
                .block_task()
                .await?;
            Ok(resp.stop_reason)
        })
        .await
        .expect("connection stays alive");

    assert_eq!(stop, StopReason::Cancelled);
}

#[tokio::test]
#[serial]
async fn cancel_unknown_session_is_noop() {
    let (_t, gait_dir, repo) = workspace();
    let map = SessionMap::with_gait_dir(gait_dir.clone());
    let (channel, server) = gait_acp::build_agent(map).into_channel_and_future();
    tokio::spawn(server);

    // A real NewSession, a cancel for a GHOST id, then another NewSession: two
    // successful round-trips bracketing the ghost cancel prove it was a harmless
    // no-op that neither panicked nor tore down the connection.
    Client
        .builder()
        .connect_with(channel, async |cx| {
            let _ = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await?;
            let _ = cx.send_notification(CancelNotification::new(SessionId::new(
                "ghost-never-minted",
            )));
            let ok = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await;
            assert!(
                ok.is_ok(),
                "server survives a cancel for an unknown session"
            );
            Ok(())
        })
        .await
        .expect("connection stays alive");
}

/// Deleting a session mid-turn must kill the brain cascade promptly, not join
/// the turn thread. The brain hangs 10s; if the cascade is not killed, delete
/// waits ~10s for the turn to wind down. Guards SessionMap::remove killing
/// the cascade, as cancel does.
#[tokio::test]
#[serial]
async fn delete_during_a_running_turn_kills_the_brain_cascade() {
    use agent_client_protocol::schema::v1::DeleteSessionRequest;
    use std::time::Instant;

    let (_t, gait_dir, repo) = workspace();
    // Same hanging-brain setup as cancel_running_brain_resolves_cancelled:
    // one forwarded event, then no Terminated (mock hangs 10s).
    write_frames(
        &gait_dir,
        0,
        &[forward_event(gait_core::proto::events::assistant_text(
            "working".into(),
        ))],
    );
    std::fs::write(gait_dir.join("mock_hang_ms"), "10000").unwrap();

    let map = SessionMap::with_gait_dir(gait_dir.clone());
    let (channel, server) = gait_acp::build_agent(map).into_channel_and_future();
    tokio::spawn(server);

    Client
        .builder()
        .connect_with(channel, async |cx| {
            let sid = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await?
                .session_id;

            // Fire the delete ~300ms in: the brain is spawned and enrolled in
            // the cascade group by then, nowhere near its 10s hang deadline.
            let cx2 = cx.clone();
            let sid2 = sid.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                // The result may be anything; only the timing matters.
                let _ = cx2
                    .send_request(DeleteSessionRequest::new(sid2))
                    .block_task()
                    .await;
            });

            let started = Instant::now();
            // The prompt result may be anything (Ok or Err after the delete).
            let _prompt = cx
                .send_request(PromptRequest::new(
                    sid.clone(),
                    vec!["run it".to_string().into()],
                ))
                .block_task()
                .await;
            let elapsed = started.elapsed();

            assert!(
                elapsed < Duration::from_secs(5),
                "delete during a running turn must kill the cascade promptly; \
                 prompt resolved after {elapsed:?} (brain hangs 10s — a ~10s \
                 wait means delete joined the turn thread instead)"
            );
            Ok(())
        })
        .await
        .expect("connection stays alive");
}

fn meta(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    v.as_object().unwrap().clone()
}

/// The session's CancellationSignals and the retrace text of its last message.
fn cancel_record(
    gait_dir: &Path,
    sid: &str,
) -> (
    Vec<gait_core::proto::gait::log::v1::CancellationSignal>,
    String,
) {
    use gait_core::proto::gait::log::v1::payload::Kind;
    let events =
        gait_core::session::log::read_events(&gait_core::session::live::log_path(gait_dir, sid))
            .expect("read log");
    let signals = events
        .iter()
        .filter_map(|e| match gait_core::proto::event_kind(e) {
            Some(Kind::CancellationSignal(s)) => Some(s.clone()),
            _ => None,
        })
        .collect();
    let text = match gait_state::session::retrace::transcript(&events)
        .expect("retrace")
        .last()
    {
        Some(gait_core::types::Message::User {
            content: gait_core::types::MessageContent::Text(t),
            ..
        }) => t.clone(),
        other => panic!("expected a trailing user message, got {other:?}"),
    };
    (signals, text)
}

/// Runs a prompt against a hanging brain and cancels it with `cancel_meta`.
async fn cancel_hanging_turn(
    cancel_meta: Option<serde_json::Map<String, serde_json::Value>>,
) -> (std::path::PathBuf, String, tempfile::TempDir) {
    let (t, gait_dir, repo) = workspace();
    write_frames(
        &gait_dir,
        0,
        &[forward_event(gait_core::proto::events::assistant_text(
            "working".into(),
        ))],
    );
    std::fs::write(gait_dir.join("mock_hang_ms"), "10000").unwrap();
    let (channel, server) = gait_acp::build_agent(SessionMap::with_gait_dir(gait_dir.clone()))
        .into_channel_and_future();
    tokio::spawn(server);
    let (stop, sid) = Client
        .builder()
        .connect_with(channel, async |cx| {
            let sid = cx
                .send_request(NewSessionRequest::new(repo.clone()))
                .block_task()
                .await?
                .session_id;
            let (cx2, sid2) = (cx.clone(), sid.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let mut n = CancelNotification::new(sid2);
                n.meta = cancel_meta;
                let _ = cx2.send_notification(n);
            });
            let resp = cx
                .send_request(PromptRequest::new(
                    sid.clone(),
                    vec!["run it".to_string().into()],
                ))
                .block_task()
                .await?;
            Ok((resp.stop_reason, sid.0.to_string()))
        })
        .await
        .expect("connection stays alive");
    assert_eq!(stop, StopReason::Cancelled);
    (gait_dir, sid, t)
}

#[tokio::test]
#[serial]
async fn initialize_advertises_session_notices() {
    use agent_client_protocol::schema::ProtocolVersion;
    use agent_client_protocol::schema::v1::InitializeRequest;
    let (channel, server) = gait_acp::build_agent(SessionMap::new()).into_channel_and_future();
    tokio::spawn(server);
    let resp = Client
        .builder()
        .connect_with(channel, async |cx| {
            cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await
        })
        .await
        .expect("initialize");
    assert_eq!(
        resp.meta
            .as_ref()
            .and_then(|m| m.get("qtpi.app/sessionNotices")),
        Some(&serde_json::Value::Bool(true))
    );
}

#[tokio::test]
#[serial]
async fn a_cancel_with_actor_meta_records_who_and_why() {
    let m = meta(serde_json::json!({"qtpi.app/actor":
        {"kind": "orchestrator", "id": "svc", "reason": "Action 7: x"}}));
    let (gait_dir, sid, _t) = cancel_hanging_turn(Some(m)).await;
    let (signals, text) = cancel_record(&gait_dir, &sid);
    assert_eq!(signals.len(), 1, "exactly one CancellationSignal");
    let s = &signals[0];
    assert_eq!(
        s.actor_kind,
        gait_core::proto::gait::log::v1::CancelActorKind::Orchestrator as i32
    );
    assert_eq!(s.actor_id, "svc");
    assert_eq!(s.reason.as_deref(), Some("Action 7: x"));
    assert_eq!(text, "[turn cancelled by orchestrator: Action 7: x]");
}

#[tokio::test]
#[serial]
async fn a_cancel_without_meta_records_no_cause() {
    let (gait_dir, sid, _t) = cancel_hanging_turn(None).await;
    let (signals, text) = cancel_record(&gait_dir, &sid);
    assert_eq!(signals.len(), 1, "exactly one CancellationSignal");
    assert_eq!(
        signals[0].actor_kind,
        gait_core::proto::gait::log::v1::CancelActorKind::Unspecified as i32
    );
    assert_eq!(text, "[turn interrupted by user]");
}

#[tokio::test]
#[serial]
async fn a_permission_cancelled_by_policy_records_the_policy_cause() {
    let (_t, gait_dir, repo) = workspace();
    write_frames(
        &gait_dir,
        0,
        &[
            append_event(gait_core::proto::events::permissions(&[perm_item(
                "tc1",
                "ls",
                &["ls"],
            )])),
            terminated(r#"{"permissions":{}}"#),
        ],
    );
    let (channel, server) = gait_acp::build_agent(SessionMap::with_gait_dir(gait_dir.clone()))
        .into_channel_and_future();
    tokio::spawn(server);
    let (stop, sid) = Client
        .builder()
        .on_receive_request(
            move |_req: RequestPermissionRequest,
                  responder: Responder<RequestPermissionResponse>,
                  _cx: agent_client_protocol::ConnectionTo<agent_client_protocol::Agent>| async move {
                let mut resp = RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled);
                resp.meta = Some(meta(serde_json::json!({
                    "qtpi.app/actor": {"kind": "policy", "id": "lib"},
                    "qtpi.app/notice": {"kind": "permission_denied_by_policy", "tool": "Bash"},
                })));
                responder.respond(resp)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(channel, async |cx| {
            let sid = cx.send_request(NewSessionRequest::new(repo.clone())).block_task().await?.session_id;
            let resp = cx
                .send_request(PromptRequest::new(sid.clone(), vec!["run it".to_string().into()]))
                .block_task()
                .await?;
            Ok((resp.stop_reason, sid.0.to_string()))
        })
        .await
        .expect("connection stays alive");
    assert_eq!(stop, StopReason::Cancelled);
    let (signals, text) = cancel_record(&gait_dir, &sid);
    assert_eq!(signals.len(), 1);
    assert_eq!(
        signals[0].reason.as_deref(),
        Some("a rule refused permission for `Bash`")
    );
    assert_eq!(
        text,
        "[turn cancelled by policy: a rule refused permission for `Bash`]"
    );
}
