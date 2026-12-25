//! Context-to-env conversion for hooks. Hook commands themselves run through a
//! `CommandRunner` (see `config_hook.rs`), not here.

use std::collections::HashMap;

use crate::types::HookContext;

/// Build the full GAIT_* env-var set from a `HookContext`.
/// Every hook invocation gets every variable — unset fields appear as empty strings or "0".
/// Tool args are expanded as `GAIT_ARG_<KEY>` (key uppercased, hyphens → underscores).
pub fn build_env(ctx: &HookContext) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("GAIT_EVENT".into(), ctx.event.clone());
    env.insert("GAIT_SESSION_ID".into(), ctx.session_id.clone());
    env.insert("GAIT_DIR".into(), ctx.gait_dir.display().to_string());
    env.insert("GAIT_CODEBASE".into(), ctx.codebase.display().to_string());
    env.insert("GAIT_SYSTEM_PROMPT".into(), ctx.system_prompt.clone());
    env.insert("GAIT_STEP_INDEX".into(), ctx.step_index.to_string());
    env.insert("GAIT_STEP_COUNT".into(), ctx.step_count.to_string());
    env.insert("GAIT_MESSAGE_COUNT".into(), ctx.message_count.to_string());
    env.insert("GAIT_LAST_ROLE".into(), ctx.last_role.clone());
    env.insert("GAIT_RESPONSE_TEXT".into(), ctx.response_text.clone());
    env.insert("GAIT_TOOL_COUNT".into(), ctx.tool_count.to_string());
    env.insert("GAIT_TOOL_NAMES".into(), ctx.tool_names.join(","));
    env.insert("GAIT_TOOL_NAME".into(), ctx.tool_name.clone());
    env.insert("GAIT_TOOL_CALL_ID".into(), ctx.tool_call_id.clone());
    env.insert("GAIT_TOOL_RESULT".into(), ctx.tool_result.clone());
    env.insert("GAIT_TURN_OUTCOME".into(), ctx.turn_outcome.clone());
    env.insert("GAIT_FINAL_RESPONSE".into(), ctx.final_response.clone());
    if let Some(obj) = ctx.tool_args.as_object() {
        for (k, v) in obj {
            let key = format!("GAIT_ARG_{}", k.to_uppercase().replace('-', "_"));
            let val = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            env.insert(key, val);
        }
    }
    env
}

/// True only for a key on the exact hook allowlist. A `GAIT_` prefix alone is
/// not enough: `GAIT_BRAIN_EXE` names the binary run as the brain.
pub fn is_hook_env_key(key: &str) -> bool {
    key.starts_with("GAIT_ARG_")
        || matches!(
            key,
            "GAIT_EVENT"
                | "GAIT_SESSION_ID"
                | "GAIT_DIR"
                | "GAIT_CODEBASE"
                | "GAIT_SYSTEM_PROMPT"
                | "GAIT_STEP_INDEX"
                | "GAIT_STEP_COUNT"
                | "GAIT_MESSAGE_COUNT"
                | "GAIT_LAST_ROLE"
                | "GAIT_RESPONSE_TEXT"
                | "GAIT_TOOL_COUNT"
                | "GAIT_TOOL_NAMES"
                | "GAIT_TOOL_NAME"
                | "GAIT_TOOL_CALL_ID"
                | "GAIT_TOOL_RESULT"
                | "GAIT_TURN_OUTCOME"
                | "GAIT_FINAL_RESPONSE"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ctx(event: &str) -> HookContext {
        HookContext {
            event: event.into(),
            session_id: "test-session".into(),
            gait_dir: PathBuf::from("/tmp/gait"),
            codebase: PathBuf::from("/tmp/code"),
            ..Default::default()
        }
    }

    #[test]
    fn build_env_universal_vars_always_present() {
        let ctx = ctx("pre_turn");
        let env = build_env(&ctx);
        assert_eq!(env.get("GAIT_EVENT").map(String::as_str), Some("pre_turn"));
        assert_eq!(
            env.get("GAIT_SESSION_ID").map(String::as_str),
            Some("test-session")
        );
        assert_eq!(env.get("GAIT_DIR").map(String::as_str), Some("/tmp/gait"));
        assert_eq!(
            env.get("GAIT_CODEBASE").map(String::as_str),
            Some("/tmp/code")
        );
        assert_eq!(env.get("GAIT_STEP_INDEX").map(String::as_str), Some("0"));
        assert_eq!(env.get("GAIT_TOOL_NAME").map(String::as_str), Some(""));
        assert_eq!(env.get("GAIT_TURN_OUTCOME").map(String::as_str), Some(""));
    }

    #[test]
    fn build_env_tool_args_expanded_as_gait_arg() {
        let mut ctx = ctx("pre_tool");
        ctx.tool_args = serde_json::json!({"file_path": "src/main.rs", "count": 5});
        let env = build_env(&ctx);
        assert_eq!(
            env.get("GAIT_ARG_FILE_PATH").map(String::as_str),
            Some("src/main.rs")
        );
        assert_eq!(env.get("GAIT_ARG_COUNT").map(String::as_str), Some("5"));
    }

    #[test]
    fn build_env_tool_args_hyphen_to_underscore() {
        let mut ctx = ctx("pre_tool");
        ctx.tool_args = serde_json::json!({"file-path": "/foo"});
        let env = build_env(&ctx);
        assert_eq!(
            env.get("GAIT_ARG_FILE_PATH").map(String::as_str),
            Some("/foo")
        );
    }

    #[test]
    fn build_env_tool_names_comma_joined() {
        let mut ctx = ctx("post_step");
        ctx.tool_names = vec!["bash".into(), "read".into()];
        let env = build_env(&ctx);
        assert_eq!(
            env.get("GAIT_TOOL_NAMES").map(String::as_str),
            Some("bash,read")
        );
    }

    #[test]
    fn every_built_env_key_is_a_hook_env_key() {
        let mut ctx = ctx("pre_tool");
        ctx.tool_args = serde_json::json!({"file_path": "src/main.rs", "count": 5});
        let env = build_env(&ctx);
        assert!(!env.is_empty());
        for key in env.keys() {
            assert!(
                is_hook_env_key(key),
                "{key} built by build_env is not accepted"
            );
        }
        assert!(!is_hook_env_key("GAIT_BRAIN_EXE"));
        assert!(!is_hook_env_key("PATH"));
    }
}
