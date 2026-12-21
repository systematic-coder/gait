//! Named inference operations shared by CLI and REPL. Selection resolution is
//! pure: frontends submit the returned event through core's session-update
//! port. These functions deliberately perform no terminal I/O.
use crate::OpError;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct InferenceInfo {
    pub name: String,
    pub model: String,
}

/// A fully resolved, immutable session selection. Frontends submit
/// `event_body` to core's session-update port; this operation performs no
/// session initialization or log writes.
#[derive(Debug, Clone)]
pub struct ResolvedInferenceSelection {
    pub info: InferenceInfo,
    pub inference: gait_proto::gait::log::v1::Inference,
    pub event_body: gait_proto::gait::log::v1::event::Body,
}

pub fn list(gait_dir: &Path) -> Vec<String> {
    gait_state::inferences::list_inferences(gait_dir)
}

pub fn show(gait_dir: &Path, name: &str) -> anyhow::Result<InferenceInfo> {
    let dir = gait_dir.join("inferences").join(name);
    if name != "default"
        && !dir.join("inference.textproto").exists()
        && !dir.join("INFERENCE.yaml").exists()
    {
        return Err(coded_error::into_anyhow(OpError::NotFound(format!(
            "inference '{name}' not found"
        ))));
    }
    let i = gait_state::inferences::load_inference(gait_dir, name)?;
    Ok(InferenceInfo {
        name: i.name,
        model: i.model,
    })
}

pub fn resolve_selection(
    gait_dir: &Path,
    name: &str,
) -> anyhow::Result<ResolvedInferenceSelection> {
    let inference = if name == "default" {
        gait_state::inferences::clear_inference()
    } else {
        gait_state::inferences::load_inference(gait_dir, name)?
    };
    let info = InferenceInfo {
        name: if inference.name.is_empty() {
            "default".into()
        } else {
            inference.name.clone()
        },
        model: inference.model.clone(),
    };
    Ok(ResolvedInferenceSelection {
        info,
        event_body: gait_state::proto::events::inference(inference.clone()),
        inference,
    })
}

/// Author a new named inference at `<gait_dir>/inferences/<name>/inference.textproto`
/// as textproto: the `model`, the given `compaction_threshold_tokens` and, when
/// given, the `llm_params` block. Nothing is chosen from the model name: what
/// the profile declares is what a request carries. Returns the
/// `InferenceInfo { name, model }` it just wrote so callers can echo it back.
///
/// Refuses overwrite — see `gait_state::inferences::write_inference`. To tune
/// anything else after creation, edit the textproto in place.
pub fn add(
    gait_dir: &Path,
    name: &str,
    model: &str,
    compaction_threshold_tokens: u64,
    llm_params: Option<&gait_state::config::LlmParamsConfig>,
) -> anyhow::Result<InferenceInfo> {
    gait_state::inferences::write_inference(
        gait_dir,
        name,
        model,
        compaction_threshold_tokens,
        llm_params.map(gait_state::proto::events::llm_params_to_proto),
    )?;
    Ok(InferenceInfo {
        name: name.to_string(),
        model: model.to_string(),
    })
}

/// Author Gait's first built-in profile, Qwen2.5 Coder 7B Q4_K_M. This is a
/// setup operation only; model ownership and downloading stay with the user.
pub fn add_local_qwen(
    gait_dir: &Path,
    name: &str,
    model_path: &Path,
    context_tokens: u32,
    gpu_layers: u32,
    compaction_threshold_tokens: u64,
) -> anyhow::Result<InferenceInfo> {
    gait_state::inferences::write_local_qwen_inference(
        gait_dir,
        name,
        model_path,
        context_tokens,
        gpu_layers,
        compaction_threshold_tokens,
    )?;
    Ok(InferenceInfo {
        name: name.to_owned(),
        model: "local/qwen2.5-coder-7b-instruct-q4-k-m".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gait_proto::gait::log::v1::{event, payload};

    #[test]
    fn resolve_selection_returns_snapshot_without_session_write() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("inferences/codex")).unwrap();
        std::fs::write(
            dir.path().join("inferences/codex/inference.textproto"),
            "model: \"openai-codex/gpt-test\"\ncompaction_threshold_tokens: 128000\nllm_params { openai { reasoning_effort: \"high\" } }\n",
        )
        .unwrap();

        let selection = resolve_selection(dir.path(), "codex").unwrap();
        assert_eq!(selection.info.name, "codex");
        assert_eq!(selection.info.model, "openai-codex/gpt-test");
        let event::Body::Payload(payload) = selection.event_body else {
            panic!("expected payload")
        };
        let Some(payload::Kind::Inference(inference)) = payload.kind else {
            panic!("expected inference")
        };
        assert!(
            inference.llm_params.is_some(),
            "snapshot retains llm_params"
        );
        assert!(
            !dir.path().join(".active").exists(),
            "resolution must not initialize or write a session"
        );
    }

    #[test]
    fn default_resolves_to_clear_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let selection = resolve_selection(dir.path(), "default").unwrap();
        assert_eq!(selection.info.name, "default");
        let event::Body::Payload(payload) = selection.event_body else {
            panic!("expected payload")
        };
        let Some(payload::Kind::Inference(inference)) = payload.kind else {
            panic!("expected inference")
        };
        assert!(inference.name.is_empty());
        assert!(inference.model.is_empty());
    }

    #[test]
    fn add_local_qwen_authors_a_selectable_local_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("qwen.gguf");
        let added = add_local_qwen(dir.path(), "local-qwen", &model, 8192, 0, 6000).unwrap();
        assert_eq!(added.model, "local/qwen2.5-coder-7b-instruct-q4-k-m");
        let selected = resolve_selection(dir.path(), "local-qwen").unwrap();
        let params = gait_state::proto::events::llm_params_from_proto(
            selected.inference.llm_params.as_ref().unwrap(),
        )
        .unwrap();
        let local = params.local.unwrap();
        assert_eq!(local.model_path, model.to_string_lossy());
        assert_eq!(local.gpu_layers, Some(0));
    }
}
