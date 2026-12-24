//! A call that takes the session lock must not run on an async runtime
//! thread: `SessionLock::acquire` retries a busy lock with a blocking sleep.
//! Such a call, made from an `async fn` or an `async` block, must sit inside
//! the arguments of `in_blocking(`, `spawn_blocking(`, `undo_off_thread(` or
//! `block_in_place(`, or in the closure of `thread::spawn(`.
//!
//! A source check, because a test of one site cannot notice that another site
//! was reverted. It follows braces and parentheses, not lines. It cannot
//! follow a call through another function, so `LOCKING_CALLS` lists the
//! functions that reach the lock; add a new one there when it is written.
use std::fs;
use std::path::{Path, PathBuf};

const LOCKING_CALLS: &[&str] = &[
    "reply_for_items",
    "reply_auto",
    "unlock_auto",
    "undo",
    "bulk_act",
    "act_on_one",
    "SessionLock::acquire",
    "lock_run_dir",
    "stop_and_lock",
    "close_session",
    "delete_session",
    "remove_then",
    "finish_close",
    "finish_delete",
    "record_session_update",
    "record_cancellation",
];
const OFF_THREAD: &[&str] = &[
    "in_blocking",
    "off_runtime",
    "spawn_blocking",
    "undo_off_thread",
    "block_in_place",
];

/// `source` with comments, string and char literals blanked (same length, same
/// newlines), so that a name in a comment or a string is not a call.
fn blank_noise(source: &str) -> String {
    let b = source.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
            for k in from..to {
                if out[k] != b'\n' {
                    out[k] = b' ';
                }
            }
        };
        if b[i] == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = source[i..].find('\n').map_or(b.len(), |n| i + n);
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = source[i + 2..]
                .find("*/")
                .map_or(b.len(), |n| i + 2 + n + 2);
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'"' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(b.len());
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'\'' && b.get(i + 2) == Some(&b'\'') {
            blank(&mut out, i, i + 3);
            i += 3;
        } else if b[i] == b'\'' && b.get(i + 1) == Some(&b'\\') && b.get(i + 3) == Some(&b'\'') {
            blank(&mut out, i, i + 4);
            i += 4;
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// `code` with every `#[cfg(test)] mod … { … }` blanked. Code after it stays.
fn without_test_modules(code: &str) -> String {
    let mut out = code.as_bytes().to_vec();
    let mut from = 0;
    while let Some(at) = code[from..].find("#[cfg(test)]") {
        let start = from + at;
        let rest = &code[start + "#[cfg(test)]".len()..];
        let after_attr = rest.trim_start();
        from = start + "#[cfg(test)]".len();
        if !(after_attr.starts_with("mod ") || after_attr.starts_with("pub mod ")) {
            continue;
        }
        let Some(open) = rest.find('{') else { break };
        let mut depth = 0usize;
        let mut end = code.len();
        for (k, ch) in rest[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = start + "#[cfg(test)]".len() + open + k + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        for byte in &mut out[start..end] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
        from = end;
    }
    String::from_utf8(out).unwrap()
}

#[derive(Clone, Copy, PartialEq)]
enum Block {
    AsyncFn,
    Fn,
    AsyncBlock,
    Other,
}

fn ident_before(code: &str, at: usize) -> &str {
    let mut head = code[..at].trim_end();
    // `name::<T>(`: step back over the generic arguments to the name.
    if head.ends_with('>') {
        let mut depth = 0usize;
        for (k, ch) in head.char_indices().rev() {
            match ch {
                '>' => depth += 1,
                '<' => {
                    depth -= 1;
                    if depth == 0 {
                        head = head[..k].trim_end().trim_end_matches("::");
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let start = head
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
        .map_or(0, |n| n + 1);
    &head[start..]
}

/// Locking calls made on a runtime thread: (1-based line, the call).
fn violations(source: &str) -> Vec<(usize, String)> {
    let code = without_test_modules(&blank_noise(source));
    let mut found = Vec::new();
    // (kind, position of its `{`) and (callee name, position of its `(`).
    let mut blocks: Vec<(Block, usize)> = Vec::new();
    let mut parens: Vec<(String, String, usize)> = Vec::new();
    let mut header_start = 0;
    let mut brackets = 0usize;
    for (i, ch) in code.char_indices() {
        match ch {
            '{' => {
                let header = code[header_start..i].trim();
                let kind = if header.contains("fn ") {
                    if header.contains("async fn ") {
                        Block::AsyncFn
                    } else {
                        Block::Fn
                    }
                } else if header.ends_with("async move") || header.ends_with("async") {
                    Block::AsyncBlock
                } else {
                    Block::Other
                };
                blocks.push((kind, i));
                header_start = i + 1;
            }
            '}' => {
                blocks.pop();
                header_start = i + 1;
            }
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            // A `;` ends a statement only outside brackets and outside the parentheses
            // that were opened after the innermost block (`[u8; 4]`, a call's arguments).
            ';' if brackets == 0
                && match (parens.last(), blocks.last()) {
                    (Some((_, _, paren_at)), Some((_, block_at))) => block_at > paren_at,
                    (Some(_), None) => false,
                    (None, _) => true,
                } =>
            {
                header_start = i + 1
            }
            '(' => {
                let callee = ident_before(&code, i);
                parens.push((
                    callee.rsplit("::").next().unwrap_or(callee).to_string(),
                    callee.to_string(),
                    i,
                ));
            }
            ')' => {
                parens.pop();
            }
            _ => {}
        }
        if ch != '(' {
            continue;
        }
        let name = ident_before(&code, i);
        let short = name.rsplit("::").next().unwrap_or(name);
        let is_call = LOCKING_CALLS
            .iter()
            .any(|c| name == *c || name.ends_with(&format!("::{c}")) || short == *c);
        let is_definition = code[..i - name.len()].trim_end().ends_with("fn");
        if !is_call || is_definition {
            continue;
        }
        let Some(&(kind, open)) = blocks.iter().rev().find(|(k, _)| *k != Block::Other) else {
            continue;
        };
        if kind == Block::Fn {
            continue;
        }
        // `thread::spawn(` starts an OS thread: not a runtime thread either.
        let wrapped = parens.iter().any(|(short, full, at)| {
            *at > open && (OFF_THREAD.contains(&short.as_str()) || full.ends_with("thread::spawn"))
        });
        if !wrapped {
            let line = code[..i].matches('\n').count() + 1;
            found.push((
                line,
                source
                    .lines()
                    .nth(line - 1)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            ));
        }
    }
    found
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_locking_call_runs_on_a_runtime_thread() {
    let root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let mut files = Vec::new();
    for dir in [
        "src",
        "crates/gait-acp/src",
        "crates/gait-workflow/src",
        "crates/gait-bin/src",
        "crates/gait-repl/src",
    ] {
        rust_files(&root.join(dir), &mut files);
    }
    assert!(files.len() > 50, "the scan must find the sources");
    let mut report = String::new();
    for file in files {
        for (line, text) in violations(&fs::read_to_string(&file).unwrap()) {
            report.push_str(&format!("{}:{line}: {text}\n", file.display()));
        }
    }
    assert!(
        report.is_empty(),
        "a locking call on a runtime thread:\n{report}"
    );
}

#[test]
fn the_check_flags_a_bare_call_and_accepts_a_wrapped_one() {
    let bare = "async fn f() {\n    gait_ops::session::undo(p);\n}\n";
    assert_eq!(violations(bare).len(), 1);
    let wrapped =
        "async fn f() {\n    tokio::task::spawn_blocking(move || gait_ops::session::undo(p)).await;\n}\n";
    assert!(violations(wrapped).is_empty());
    let sync = "fn f() {\n    gait_ops::session::undo(p);\n}\n";
    assert!(violations(sync).is_empty());
}

#[test]
fn a_wrapper_elsewhere_in_the_function_does_not_hide_a_bare_call() {
    let source = "async fn f() {\n    spawn_blocking(move || a());\n    bulk_act(x);\n}\n";
    assert_eq!(violations(source), vec![(3, "bulk_act(x);".to_string())]);
}

#[test]
fn an_async_block_in_a_sync_fn_is_on_the_runtime() {
    let bare = "fn register() {\n    handler(async move { close_session(m, r) });\n}\n";
    assert_eq!(violations(bare).len(), 1);
    let wrapped = "fn register() {\n    handler(async move { spawn_blocking(move || close_session(m, r)).await });\n}\n";
    assert!(violations(wrapped).is_empty());
}

#[test]
fn code_after_a_test_module_is_still_scanned_and_noise_is_not() {
    let source = "#[cfg(test)]\nmod tests {\n    async fn t() { bulk_act(x); }\n}\nasync fn f() {\n    // bulk_act(x)\n    let s = \"bulk_act(x)\";\n    bulk_act(y);\n}\n";
    assert_eq!(violations(source), vec![(8, "bulk_act(y);".to_string())]);
}

#[test]
fn a_definition_is_not_a_call() {
    assert!(violations("async fn bulk_act(x: u8) {}\nfn undo(p: P) {}\n").is_empty());
}

#[test]
fn a_semicolon_in_a_signature_does_not_hide_an_async_fn() {
    let source = "async fn f(key: [u8; 4]) {\n    bulk_act(x);\n}\n";
    assert_eq!(violations(source), vec![(2, "bulk_act(x);".to_string())]);
}

#[test]
fn a_call_with_generic_arguments_is_still_a_call() {
    let bare = "async fn f() {\n    bulk_act::<u8>(x);\n}\n";
    assert_eq!(violations(bare).len(), 1);
    let wrapped = "async fn f() {\n    spawn_blocking::<_, u8>(move || bulk_act(x));\n}\n";
    assert!(violations(wrapped).is_empty());
}

#[test]
fn a_call_in_an_os_thread_closure_is_not_on_the_runtime() {
    let source = "async fn f() {\n    let join = std::thread::spawn(move || {\n        bulk_act(x);\n    });\n}\n";
    assert!(violations(source).is_empty());
}
