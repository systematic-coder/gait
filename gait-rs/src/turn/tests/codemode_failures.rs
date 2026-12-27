use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::time::timeout;

use crate::embed::FsDelegate;
use crate::tools::{builtin_tools, CodeTool, ToolCtx};
use crate::turn::capabilities::CapabilityDispatcher;
use crate::turn::nerve;
use crate::types::Tool;

const SESSION: &str = "codemode-failures";

struct Delegate {
    read: Result<Option<String>, String>,
    writes: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl FsDelegate for Delegate {
    async fn read_text_file(&self, _path: &Path) -> anyhow::Result<Option<String>> {
        match &self.read {
            Ok(value) => Ok(value.clone()),
            Err(message) => Err(anyhow::anyhow!(message.clone())),
        }
    }

    async fn write_text_file(&self, _path: &Path, _content: &str) -> anyhow::Result<()> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

struct Spine {
    writer: nerve::NerveWriter,
    task: tokio::task::JoinHandle<()>,
}

async fn setup(
    read: Result<Option<String>, String>,
) -> (
    tempfile::TempDir,
    Spine,
    Arc<std::sync::atomic::AtomicUsize>,
    crate::Recorder,
) {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), SESSION)).unwrap();
    std::fs::write(ws.path().join("a.txt"), "local\n").unwrap();
    std::fs::create_dir_all(
        crate::session::live::log_path(ws.path(), SESSION)
            .parent()
            .unwrap(),
    )
    .unwrap();

    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let delegate = Arc::new(Delegate {
        read,
        writes: writes.clone(),
    });
    let (brain_read, spine_write) = tokio::io::duplex(64 * 1024);
    let (spine_read, brain_write) = tokio::io::duplex(64 * 1024);
    let (writer, _nerve_reader) = nerve::start_nerve(brain_read, brain_write);
    let gait_dir = ws.path().to_path_buf();
    let codebase = gait_dir.clone();
    let task = tokio::spawn(async move {
        let mut reader = spine_read;
        let mut output = spine_write;
        while let Ok(signal) = nerve::read_signal(&mut reader).await {
            let Some(gait_proto::gait::sandbox::v1::signal::Body::Impulse(impulse)) = signal.body
            else {
                continue;
            };
            let feedback = crate::turn::spine::run_tool_as_spine(
                impulse,
                &crate::config::SandboxConfig::default(),
                &[],
                &gait_dir,
                &codebase,
                SESSION,
                false,
                false,
                Path::new("/nonexistent-exe"),
                crate::process::establish(None),
                Some(delegate.clone() as Arc<dyn FsDelegate>),
            )
            .await;
            let response = gait_proto::gait::sandbox::v1::Signal {
                corr_id: signal.corr_id,
                body: Some(gait_proto::gait::sandbox::v1::signal::Body::Feedback(
                    feedback,
                )),
            };
            if nerve::write_signal(&mut output, &response).await.is_err() {
                break;
            }
        }
    });

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let recorder = crate::Recorder::for_session(ws.path(), SESSION, tx);
    (ws, Spine { writer, task }, writes, recorder)
}

fn dispatcher(ws: &Path, writer: nerve::NerveWriter) -> Arc<CapabilityDispatcher> {
    Arc::new(CapabilityDispatcher::new(
        builtin_tools(
            ToolCtx::new(ws.to_path_buf(), ws.to_path_buf(), SESSION.into()),
            vec![],
            vec![],
            vec![],
            crate::git::Repos::production(),
        ),
        vec![],
        std::collections::HashMap::new(),
        vec![],
        Some(writer),
        vec![],
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_gets_a_failed_delegated_read_as_an_error_and_writes_nothing() {
    let (ws, spine, writes, recorder) = setup(Err("editor said no".into())).await;
    let code = CodeTool::new();
    code.install_dispatcher(dispatcher(ws.path(), spine.writer));
    let result = timeout(
        Duration::from_secs(60),
        code.execute(
            json!({"source": "const v = await gait.gait.read({file_path: 'a.txt'}); await gait.gait.write({file_path: 'a.txt', content: v + 'changed'}); return 'wrote';"}),
            &recorder,
        ),
    )
    .await
    .unwrap();
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("fs delegate read failed"));
    assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).unwrap(),
        "local\n"
    );
    spine.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_can_catch_a_failed_call_and_continue() {
    let (ws, spine, _writes, recorder) = setup(Err("editor said no".into())).await;
    let code = CodeTool::new();
    code.install_dispatcher(dispatcher(ws.path(), spine.writer));
    let result = timeout(
        Duration::from_secs(60),
        code.execute(
            json!({"source": "let caught; try { await gait.gait.read({file_path: 'a.txt'}); } catch (e) { caught = e.message; } return {caught, after: 'continued'};"}),
            &recorder,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result["caught"]
        .as_str()
        .unwrap()
        .contains("fs delegate read failed"));
    assert_eq!(result["after"], "continued");
    spine.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_gets_a_failed_write_as_an_error() {
    let (ws, spine, writes, recorder) = setup(Ok(Some("x".into()))).await;
    let code = CodeTool::new();
    code.install_dispatcher(dispatcher(ws.path(), spine.writer));
    let result = timeout(
        Duration::from_secs(60),
        code.execute(
            json!({"source": "try { await gait.gait.write({file_path: 'a.txt', content: 'changed'}); return 'resolved'; } catch (e) { return 'rejected: ' + e.message; }"}),
            &recorder,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let text = result.as_str().unwrap();
    assert!(text.starts_with("rejected: "));
    assert!(text.contains("failed to spawn __run-tool"), "{text}");
    assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), 0);
    spine.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_models_own_call_still_gets_the_failure_text() {
    let (ws, spine, _writes, recorder) = setup(Err("editor said no".into())).await;
    let read = crate::tools::ReadTool::new(ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        SESSION.into(),
    ));
    let tc = crate::types::ToolCall {
        tool_call_id: "model-read".into(),
        tool_name: "read".into(),
        args: json!({"file_path": "a.txt"}),
    };
    let error = crate::turn::exec::execute_tool_call(
        &tc,
        &[Arc::new(read) as Arc<dyn Tool>],
        &recorder,
        None,
        ws.path(),
        ws.path(),
        SESSION,
        Some(&spine.writer),
    )
    .await
    .err()
    .unwrap();
    let result = crate::turn::exec::error_tool_result(&tc, error, &recorder).unwrap();
    assert_eq!(
        result.result.result,
        "error: relayed tool result missing a valid full-output reference: fs delegate read failed: editor said no"
    );
    spine.task.abort();
}
