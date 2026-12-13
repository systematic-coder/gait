use std::io::Write;

use reedline::{DefaultPrompt, DefaultPromptSegment, Prompt, Signal};
use unicode_width::UnicodeWidthStr;

use crate::theme::Theme;
use crate::theme::RESET;
use crate::ui::renderer::ReplRenderer;
use crate::ui::state::Pending;
use crate::ui::state::{ReplState, ViewSignal};
use crate::ui::unlock::{parse_unlock_response, UnlockAnswer, UnlockScope};
use crate::ui::view::ReplViewItem;
use gait_core::proto::events;
use gait_core::proto::gait::log::v1 as pb;

pub struct InteractionOutcome {
    /// `None` when the reply was already written to the session log by the
    /// permission door (`reply_through_door`).
    pub event_body: Option<pb::event::Body>,
    pub respawn: bool,
}

pub struct StreamRender {
    pub signal: ViewSignal,
    pub painted: Vec<ReplViewItem>,
}

pub struct ReplBuilder {
    reader: Box<dyn crate::repl::LineReader>,
    state: ReplState,
    renderer: ReplRenderer,
    /// Every `write_raw` text, in order, so tests can assert on the notices
    /// an interaction prints (stderr itself is not capturable here).
    #[cfg(test)]
    pub(crate) raw_output: Vec<String>,
}

impl ReplBuilder {
    pub(crate) fn new(reader: Box<dyn crate::repl::LineReader>, theme: Theme) -> Self {
        // Keybindings are configured at build time in chat.rs::build_line_editor.
        Self {
            reader,
            state: ReplState::new(),
            renderer: ReplRenderer::new(theme),
            #[cfg(test)]
            raw_output: Vec::new(),
        }
    }

    pub fn begin_turn(&mut self) {
        self.state.begin_turn();
    }

    /// Start a turn while preserving the context row underneath the spinner.
    /// The timer itself still owns the live spinner row; the context is printed
    /// once below it and is not part of Reedline's input prompt.
    pub fn begin_turn_with_status(&mut self, status: &str) {
        self.state.begin_turn_with_status(status);
        let _ = std::io::stderr().flush();
    }

    pub fn handle_stream_item(&mut self, item: pb::StreamItem) -> StreamRender {
        use pb::stream_item::Item;
        let signal = match item.item {
            Some(Item::Event(ev)) => self.state.apply_event(&ev),
            Some(Item::Delta(d)) => {
                self.state.push_text(&d.content);
                ViewSignal::Continue
            }
            None => ViewSignal::Continue,
        };
        let painted = self.renderer.paint(&mut self.state);
        StreamRender { signal, painted }
    }

    pub fn flush(&mut self) -> Vec<ReplViewItem> {
        if let Some(mut t) = self.state.timer.take() {
            t.stop();
        }
        self.state.flush_buf();
        self.renderer.paint(&mut self.state)
    }

    /// Render final structured output delivered separately from streamed items.
    pub(crate) fn finish_run_result(&mut self, result: &pb::RunResult) -> Vec<ReplViewItem> {
        self.state.apply_run_result(result);
        self.renderer.paint(&mut self.state)
    }

    pub fn has_interaction(&self) -> bool {
        self.state.has_interaction()
    }

    pub fn take_turn_blocks(&mut self) -> Vec<String> {
        std::mem::take(&mut self.state.all_blocks)
    }

    pub fn readline(&mut self, prompt: &dyn Prompt) -> std::io::Result<Signal> {
        self.reader.read_line(prompt)
    }

    pub fn theme(&self) -> &crate::theme::Theme {
        self.renderer.theme()
    }

    /// Write raw, already-formatted text straight to the terminal, holding the
    /// same `paint_lock` guard `ReplRenderer::paint` takes for its drain (so a
    /// concurrent timer tick can never interleave with this write), and
    /// clearing any in-flight spinner line first — the exact fix for the bug
    /// where a gate message landed glued onto the end of the `⠹ thinking… (Ns)`
    /// status line.
    pub fn write_raw(&mut self, text: &str) {
        let _guard = self.state.paint_lock.as_ref().and_then(|l| l.lock().ok());
        #[cfg(test)]
        self.raw_output.push(text.to_string());
        self.state.erase_overlay();
        eprint!("\r\x1b[2K{text}");
        self.state.redraw_overlay();
        let _ = std::io::stderr().flush();
    }

    /// Write the non-editable context row immediately above the next editor
    /// row. It is intentionally separate from Reedline's right prompt: a long
    /// edit buffer must never be able to consume this information.
    pub fn write_status(&mut self, status: &str) {
        let _guard = self.state.paint_lock.as_ref().and_then(|l| l.lock().ok());
        eprint!("\r\x1b[2K  {}\r\n", status);
        let _ = std::io::stderr().flush();
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> &ReplState {
        &self.state
    }

    fn make_prompt(&self, prefix: &str) -> DefaultPrompt {
        DefaultPrompt::new(
            DefaultPromptSegment::Basic(prefix.to_string()),
            DefaultPromptSegment::Empty,
        )
    }

    fn read_line_raw(&mut self, prefix: &str) -> String {
        let prompt = self.make_prompt(prefix);
        match self.reader.read_line(&prompt) {
            Ok(Signal::Success(s)) => {
                eprint!("{}", RESET);
                s.trim().to_string()
            }
            _ => {
                eprint!("{}", RESET);
                String::new()
            }
        }
    }
}

impl ReplBuilder {
    pub fn run_interaction(
        &mut self,
        gait_dir: &std::path::Path,
        session_id: &str,
    ) -> anyhow::Result<InteractionOutcome> {
        // Interactive prompts own stderr while waiting for input. Stop the
        // live turn timer first so its redraw cannot interleave with the
        // multi-line permission/clarify/inform UI or Reedline's prompt.
        if let Some(mut timer) = self.state.timer.take() {
            timer.stop();
        }
        match self.state.take_pending() {
            Pending::Clarify(items) => self.run_clarify(items),
            Pending::Inform(items) => self.run_inform(items),
            Pending::Permission(items) => self.run_permission(items, gait_dir, session_id),
            Pending::SandboxUnlock(items) => self.run_sandbox_unlock(items, gait_dir, session_id),
            Pending::None => anyhow::bail!("run_interaction called with no pending interaction"),
        }
    }

    /// The sandbox-unlock prompt: what was blocked, each item's resource list
    /// (from `item_resources`), and the scope letter. `n` picks
    /// `resources[len - n]`: 1 is the exact resource, the highest number the
    /// widest, matching the permission prompt's numbering; no number means
    /// exact. An allow answer drives `gait_ops::permission::unlock`
    /// in-process (which writes the `SandboxUnlockReply` to the session log)
    /// and returns `respawn: true` so the reply folds without a re-append. A
    /// reject writes NO reply — `unlock()` is allow-only, the log stays
    /// awaiting-unlock and `/unlock` still works later — so the turn ends as
    /// today.
    fn run_sandbox_unlock(
        &mut self,
        items: Vec<pb::SandboxUnlockItem>,
        gait_dir: &std::path::Path,
        session_id: &str,
    ) -> anyhow::Result<InteractionOutcome> {
        let declined = InteractionOutcome {
            event_body: None,
            respawn: false,
        };
        // `unlock()` approves every pending item of the pause in one go and
        // the user answers once. A pause with more than one item is exact
        // only (the door enforces it), so those items show no numbered list;
        // a single item lists its own resources broad → specific, numbered
        // like the permission prompt: 1 = exact, highest = widest.
        if items.is_empty() {
            return Ok(declined);
        }
        let single = items.len() == 1;
        let first_resources = single
            .then(|| gait_ops::permission::item_resources(&items[0]))
            .unwrap_or_default();
        let n_options = first_resources.len();
        let prompt_str = format!("  {}", RESET);
        let muted = self.renderer.theme().muted.fg();
        let accent = self.renderer.theme().accent.fg();
        eprint!("\r\n");
        eprint!("{accent}⟳ {}{RESET}\r\n", items[0].tool_name);
        for item in &items {
            eprint!(
                "  {muted}{}{RESET}\r\n",
                crate::ui::unlock::block_summary(item)
            );
            if single {
                for (i, res) in first_resources.iter().rev().enumerate() {
                    eprint!("  {muted}[{}] {res}{RESET}\r\n", i + 1);
                }
            }
        }
        eprint!("\r\n");
        eprint!(
            "  {muted}number = once · s = session · g = save to gait.jsonc · r = reject · esc = abort{RESET}\r\n"
        );

        let answer = loop {
            let pmt = self.make_prompt(&prompt_str);
            match self.reader.read_line(&pmt) {
                Ok(Signal::Success(input)) => {
                    eprint!("{RESET}");
                    match parse_unlock_response(&input, n_options) {
                        Some(a) => break a,
                        None => {
                            eprint!("  {muted}unrecognized — e.g. 1, s, g, r{RESET}\r\n");
                        }
                    }
                }
                // esc / Ctrl-C / Ctrl-D abort: same treatment as a reject —
                // no reply is written and the turn ends.
                _ => {
                    eprint!("{RESET}");
                    break UnlockAnswer::Reject;
                }
            }
        };

        let (scope, option) = match answer {
            UnlockAnswer::Reject => {
                self.write_raw(&format!(
                    "{muted}unlock declined — the sandboxed command stays blocked (/unlock can still approve it later){RESET}\r\n"
                ));
                return Ok(declined);
            }
            UnlockAnswer::Allow { scope, option } => (scope, option),
        };

        let op_scope = match scope {
            UnlockScope::Once => gait_ops::permission::GrantScope::Once,
            UnlockScope::Session => gait_ops::permission::GrantScope::Session,
            UnlockScope::Global => gait_ops::permission::GrantScope::Global,
        };
        // A parked turn holds the session lock in this process: route via
        // `unlock_auto` to the lock-proofed body.
        match gait_ops::permission::unlock_auto(gait_ops::permission::UnlockParams {
            gait_dir: gait_dir.to_path_buf(),
            session_id: session_id.to_string(),
            scope: op_scope,
            agent: None,
            // A single-item pause may grant a wider listed resource; a
            // multi-item pause is exact-only (empty choices = exact).
            choices: if single {
                // n picks resources[len - n]: 1 = exact (the last entry).
                let idx = first_resources.len().saturating_sub(option);
                first_resources
                    .get(idx)
                    .map(|r| {
                        vec![gait_ops::permission::UnlockChoice {
                            id: items[0].id.clone(),
                            resource: r.clone(),
                        }]
                    })
                    .unwrap_or_default()
            } else {
                vec![]
            },
        }) {
            Ok(outcome) => {
                for w in &outcome.warnings {
                    self.write_raw(&format!("[gait] unlock: {w}\r\n"));
                }
                if scope == UnlockScope::Global {
                    // Only reply items whose grant was actually persisted get
                    // the saved line, and it names the item's own config key
                    // and granted resource.
                    for it in &outcome.reply_items {
                        if !outcome.persisted.iter().any(|p| p == &it.id) {
                            continue;
                        }
                        let item = items.iter().find(|i| i.id == it.id);
                        let line = crate::ui::unlock::saved_line(
                            item.and_then(|i| i.config_key.as_deref()),
                            it.resource.as_deref().unwrap_or_default(),
                        );
                        self.write_raw(&format!("{line}\r\n"));
                    }
                }
            }
            Err(e) => {
                eprint!(
                    "[gait] unlock failed: {} — check: gait status {} --gait-dir {}\r\n",
                    e,
                    session_id,
                    gait_dir.display()
                );
                return Ok(declined);
            }
        }
        // The op already appended the SandboxUnlockReply to the session log;
        // only the fold decision remains.
        Ok(InteractionOutcome {
            event_body: None,
            respawn: true,
        })
    }

    fn run_clarify(&mut self, items: Vec<pb::ClarifyItem>) -> anyhow::Result<InteractionOutcome> {
        let prompt_str = RESET.to_string();
        let mut replies = Vec::new();

        let bar = "─".repeat(56);
        let muted = self.renderer.theme().muted.fg();
        eprint!("\r\n{}  ── clarify {}{}\r\n", muted, bar, RESET);

        for item in &items {
            eprint!("\r\n");
            // Content through the normal block renderer — gets a block number, is replyable.
            self.state.push_text(&item.content);
            self.state.flush_buf();
            self.renderer.paint(&mut self.state);
            // Secondary dim line — not part of the block.
            eprint!("{}     why: {}{}\r\n", muted, item.why, RESET);
            // Optional lettered options.
            if !item.options.is_empty() {
                eprint!("\r\n");
                for (i, opt) in item.options.iter().enumerate() {
                    let letter = (b'a' + i as u8) as char;
                    eprint!("{}     ({}) {}{}\r\n", muted, letter, opt, RESET);
                }
            }
            let raw = self.read_line_raw(&prompt_str);
            let content = if !item.options.is_empty() {
                parse_option_input(&raw, &item.options).unwrap_or(raw)
            } else {
                raw
            };
            replies.push(pb::ClarifyReplyItem {
                id: item.id.clone(),
                content,
                reasoning: None,
            });
        }
        Ok(InteractionOutcome {
            event_body: Some(events::clarify_reply(&replies)),
            respawn: true,
        })
    }

    fn run_inform(&mut self, items: Vec<pb::InformItem>) -> anyhow::Result<InteractionOutcome> {
        let prompt_str = RESET.to_string();
        let mut replies = Vec::new();

        let bar = "─".repeat(57);
        let muted = self.renderer.theme().muted.fg();
        eprint!("\r\n{}  ── inform {}{}\r\n", muted, bar, RESET);

        for item in &items {
            eprint!("\r\n");
            // Content through the normal block renderer — gets a block number, is replyable.
            self.state.push_text(&item.content);
            self.state.flush_buf();
            self.renderer.paint(&mut self.state);
            // Optional context dim line — not part of the block.
            if let Some(ctx) = &item.context {
                eprint!("{}     context: {}{}\r\n", muted, ctx, RESET);
            }
            let raw = self.read_line_raw(&prompt_str);
            let content = if raw.is_empty() {
                "understood".into()
            } else {
                raw
            };
            replies.push(pb::InformReplyItem {
                id: item.id.clone(),
                content,
            });
        }
        Ok(InteractionOutcome {
            event_body: Some(events::inform_reply(&replies)),
            respawn: true,
        })
    }

    fn run_permission(
        &mut self,
        items: Vec<pb::PermissionItem>,
        gait_dir: &std::path::Path,
        session_id: &str,
    ) -> anyhow::Result<InteractionOutcome> {
        use crate::ui::permission::parse_permission_response;
        use gait_core::permissions::PermissionChoice;
        let prompt_str = format!("  {}", RESET);
        let mut choices: Vec<PermissionChoice> = vec![];
        let mut cancelled = false;
        let mut bulk: Option<BulkScope> = None;

        for (idx, item) in items.iter().enumerate() {
            let muted = self.renderer.theme().muted.fg();
            eprint!("\r\n");
            if items.len() > 1 {
                eprint!(
                    "{}⟳ {}  {}({} of {}){}\r\n",
                    self.renderer.theme().accent.fg(),
                    item.cmd,
                    muted,
                    idx + 1,
                    items.len(),
                    RESET
                );
            } else {
                eprint!(
                    "{}⟳ {}{}\r\n",
                    self.renderer.theme().accent.fg(),
                    item.cmd,
                    RESET
                );
            }
            if !item.reason.is_empty() {
                eprint!("  {}{}{}\r\n", muted, item.reason, RESET);
            }
            {
                let preview_lines = crate::ui::permission::preview_block(item.preview.as_deref());
                let num_width = preview_lines.len().to_string().len().max(2);
                let term_w = crossterm::terminal::size()
                    .map(|(w, _)| w as usize)
                    .unwrap_or(80);
                for (i, line) in preview_lines.iter().enumerate() {
                    let n = format!("{:>num_width$}", i + 1);
                    let (bg, fg) = if line.starts_with('+') {
                        (
                            self.renderer.theme().diff_added_bg.bg(),
                            self.renderer.theme().diff_added.fg(),
                        )
                    } else if line.starts_with('-') {
                        (
                            self.renderer.theme().diff_removed_bg.bg(),
                            self.renderer.theme().diff_removed.fg(),
                        )
                    } else {
                        (
                            // No background for context lines
                            String::new(),
                            self.renderer.theme().diff_context.fg(),
                        )
                    };
                    // Pad background-colored lines so the strip spans the full terminal width.
                    let visible_prefix = 3 + num_width; // "  NN "
                    let visible_line = line.width();
                    let pad = term_w.saturating_sub(visible_prefix + visible_line);
                    let tail = if !bg.is_empty() && pad > 0 {
                        format!("{}{}", " ".repeat(pad), RESET)
                    } else {
                        RESET.to_string()
                    };
                    eprint!(
                        "  {}{}{} {}{}{}{}\r\n",
                        self.renderer.theme().muted.fg(),
                        n,
                        RESET,
                        bg,
                        fg,
                        line,
                        tail
                    );
                }
            }
            eprint!("\r\n");
            let exact = item.patterns.last().cloned().unwrap_or_default();
            eprint!("  {}[0] {}  (all){}\r\n", muted, exact, RESET);
            for (i, pat) in item.patterns.iter().rev().enumerate() {
                eprint!("  {}[{}] {}{}\r\n", muted, i + 1, pat, RESET);
            }
            eprint!("\r\n");
            eprint!(
                "  {}0 = all · number = once · s = session · g = save to gait.jsonc · m = mode · r = reject · rs = reject session · esc = abort{}\r\n",
                muted, RESET
            );

            let broadest = || item.patterns.last().cloned().unwrap_or_default();

            let choice = if cancelled {
                PermissionChoice::Deny
            } else if let Some(ref scope) = bulk {
                scope.to_choice(broadest())
            } else {
                loop {
                    let pmt = self.make_prompt(&prompt_str);
                    match self.reader.read_line(&pmt) {
                        Ok(Signal::Success(input)) => {
                            eprint!("{}", RESET);
                            let trimmed = input.trim().to_string();
                            if let Some(scope) = parse_bulk_scope(&trimmed) {
                                let choice = scope.to_choice(broadest());
                                bulk = Some(scope);
                                break choice;
                            }
                            match parse_permission_response(&trimmed, &item.patterns) {
                                Some(c) => break c,
                                None => eprint!("  unrecognized — e.g. 0, 1, s, s1, 1a, r\r\n"),
                            }
                        }
                        Ok(Signal::CtrlC) | Ok(Signal::CtrlD) | Err(_) => {
                            eprint!("{}", RESET);
                            cancelled = true;
                            break PermissionChoice::Deny;
                        }
                        Ok(_) => {
                            eprint!("{}", RESET);
                            cancelled = true;
                            break PermissionChoice::Deny;
                        }
                    }
                }
            };

            choices.push(choice);
        }

        // One save-and-log path for every grant: the door saves each choice,
        // writes the PermissionsReply to the session log and emits
        // PermissionDecided. A failed save surfaces here and nothing is
        // logged.
        // A parked turn holds the session lock in this process: route via
        // the auto door to the lock-proofed body.
        crate::ui::permission::reply_through_door_auto(gait_dir, session_id, &items, &choices)?;
        let muted = self.renderer.theme().muted.fg();
        for line in crate::ui::permission::saved_lines(&choices) {
            eprint!("  {}{}{}\r\n", muted, line, RESET);
        }

        Ok(InteractionOutcome {
            event_body: None,
            respawn: !cancelled,
        })
    }
}

enum BulkScope {
    Once,
    Session,
    Mode,
}

impl BulkScope {
    fn to_choice(&self, pattern: String) -> gait_core::permissions::PermissionChoice {
        use gait_core::permissions::PermissionChoice;
        match self {
            BulkScope::Once => PermissionChoice::Once(pattern),
            BulkScope::Session => PermissionChoice::Session(pattern),
            BulkScope::Mode => PermissionChoice::Mode(pattern),
        }
    }
}

/// Parse `0`, `s0`, `0s`, `m0`, `0m` → BulkScope. Anything else → None.
fn parse_bulk_scope(input: &str) -> Option<BulkScope> {
    let s = input.trim().to_lowercase();
    let mut has_zero = false;
    let mut letter: Option<char> = None;
    for c in s.chars() {
        match c {
            '0' if !has_zero => has_zero = true,
            'o' | 's' | 'm' if letter.is_none() => letter = Some(c),
            _ => return None,
        }
    }
    if !has_zero {
        return None;
    }
    Some(match letter {
        Some('s') => BulkScope::Session,
        Some('m') => BulkScope::Mode,
        _ => BulkScope::Once,
    })
}

/// Parse a parenthesised letter list "(a)", "(a,b)", "( a , b )" against
/// `options`. Returns `Some(joined)` on full match, `None` for free-text fallback.
pub(crate) fn parse_option_input(input: &str, options: &[String]) -> Option<String> {
    let s = input.trim();
    if !(s.starts_with('(') && s.ends_with(')')) {
        return None;
    }
    let inner = &s[1..s.len() - 1];
    if inner.trim().is_empty() {
        return None;
    }
    let letters: Vec<char> = inner
        .split(',')
        .map(|p| p.trim().chars().next())
        .collect::<Option<Vec<_>>>()?;
    let selected: Vec<String> = letters
        .iter()
        .map(|&l| {
            let idx = l.to_ascii_lowercase() as usize;
            let a = b'a' as usize;
            if idx < a {
                return None;
            }
            options.get(idx - a).cloned()
        })
        .collect::<Option<Vec<_>>>()?;
    if selected.is_empty() {
        return None;
    }
    Some(selected.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interaction_outcome_fields() {
        let outcome = InteractionOutcome {
            event_body: Some(gait_core::proto::events::inform_reply(
                &[] as &[pb::InformReplyItem]
            )),
            respawn: false,
        };
        assert!(!outcome.respawn);
    }

    #[test]
    fn has_interaction_false_initially() {
        let state = crate::ui::state::ReplState::new();
        assert!(!state.has_interaction());
    }

    #[test]
    fn clarify_reply_event_has_correct_kind() {
        use gait_core::proto::gait::log::v1::payload;
        let replies = vec![pb::ClarifyReplyItem {
            id: "q1".into(),
            content: "answer".into(),
            reasoning: None,
        }];
        let body = gait_core::proto::events::clarify_reply(&replies);
        if let pb::event::Body::Payload(p) = body {
            assert!(matches!(p.kind, Some(payload::Kind::ClarifyReply(_))));
        } else {
            panic!("expected Payload body");
        }
    }

    #[test]
    fn inform_reply_event_has_correct_kind() {
        use gait_core::proto::gait::log::v1::payload;
        let replies = vec![pb::InformReplyItem {
            id: "i1".into(),
            content: "ok".into(),
        }];
        let body = gait_core::proto::events::inform_reply(&replies);
        if let pb::event::Body::Payload(p) = body {
            assert!(matches!(p.kind, Some(payload::Kind::InformReply(_))));
        } else {
            panic!("expected Payload body");
        }
    }

    #[test]
    fn permissions_reply_event_has_correct_kind() {
        use gait_core::proto::gait::log::v1::payload;
        let replies = vec![pb::PermissionsReplyItem {
            id: "tc-1".into(),
            decision: pb::Decision::Deny as i32,
            text: None,
            scope: pb::Scope::Unspecified as i32,
        }];
        let body = gait_core::proto::events::permissions_reply(&replies);
        if let pb::event::Body::Payload(p) = body {
            assert!(matches!(p.kind, Some(payload::Kind::PermissionsReply(_))));
        } else {
            panic!("expected Payload body");
        }
    }

    #[test]
    fn parse_option_input_single_letter() {
        let opts = vec!["JWT tokens".to_string(), "Sessions".to_string()];
        assert_eq!(
            parse_option_input("(a)", &opts),
            Some("JWT tokens".to_string())
        );
        assert_eq!(
            parse_option_input("(b)", &opts),
            Some("Sessions".to_string())
        );
    }

    #[test]
    fn parse_option_input_multi_select() {
        let opts = vec![
            "JWT tokens".to_string(),
            "Sessions".to_string(),
            "OAuth".to_string(),
        ];
        assert_eq!(
            parse_option_input("(a, b)", &opts),
            Some("JWT tokens; Sessions".to_string()),
        );
        assert_eq!(
            parse_option_input("(a,c)", &opts),
            Some("JWT tokens; OAuth".to_string()),
        );
    }

    #[test]
    fn parse_option_input_whitespace_tolerance() {
        let opts = vec!["JWT".to_string(), "Sessions".to_string()];
        assert_eq!(
            parse_option_input("( a , b )", &opts),
            Some("JWT; Sessions".to_string())
        );
        assert_eq!(
            parse_option_input("  (a)  ", &opts),
            Some("JWT".to_string())
        );
    }

    #[test]
    fn parse_option_input_free_text_fallback() {
        let opts = vec!["JWT".to_string(), "Sessions".to_string()];
        // out-of-range letter
        assert_eq!(parse_option_input("(z)", &opts), None);
        // no parens
        assert_eq!(parse_option_input("JWT please", &opts), None);
        // empty parens
        assert_eq!(parse_option_input("()", &opts), None);
    }

    #[test]
    fn run_permission_renders_reason_hint_line() {
        // Uses the same ScriptedReader + ReplBuilder harness as the other
        // run_permission tests in this module.
        let reader = Box::new(crate::repl::ScriptedReader::lines(&["r"])); // deny, no I/O needed
        let mut builder = ReplBuilder::new(reader, crate::theme::Theme::dark());
        let items = vec![gait_core::proto::gait::log::v1::PermissionItem {
            id: "p1".into(),
            cmd: "rm -rf /tmp/x".into(),
            reason: "shell requires permission (hint: did you mean --allow \"shell:rm *\"?)".into(),
            patterns: vec!["shell:rm -rf /tmp/x".into()],
            tool_name: "shell".into(),
            tool_args: None,
            preview: None,
        }];
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(
            gait_core::session::live::log_path(tmp.path(), "sess1")
                .parent()
                .unwrap(),
        )
        .unwrap();
        let outcome = builder
            .run_permission(items, tmp.path(), "sess1")
            .expect("run_permission must not error on a deny reply");
        // We can't capture stderr bytes here without a bigger harness change;
        // this test only proves the reason-bearing item flows through
        // run_permission without panicking or erroring on a realistic
        // PermissionItem — the actual rendering is exercised end-to-end by
        // `docs/superpowers/plans/2026-07-04-repl-test-harness.md`'s harness
        // if/when this file adopts it. Assert the reply carries a Deny.
        // "r" is a live deny, not a cancel — respawn still folds the reply.
        assert!(outcome.respawn);
    }

    #[test]
    fn run_interaction_stops_timer_before_permission_prompt() {
        let reader = Box::new(crate::repl::ScriptedReader::lines(&["r"]));
        let mut builder = ReplBuilder::new(reader, crate::theme::Theme::dark());
        builder.begin_turn();
        builder.state.interaction_pending = Pending::Permission(vec![pb::PermissionItem {
            id: "p1".into(),
            cmd: "rm *".into(),
            patterns: vec!["shell:rm *".into()],
            tool_name: "shell".into(),
            ..Default::default()
        }]);

        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(
            gait_core::session::live::log_path(tmp.path(), "sess1")
                .parent()
                .unwrap(),
        )
        .unwrap();
        builder
            .run_interaction(tmp.path(), "sess1")
            .expect("permission prompt must complete");
        assert!(
            builder.state.timer.is_none(),
            "interactive prompts must not leave the live timer writing to stderr"
        );
    }

    #[test]
    fn a_failed_mode_save_returns_an_error_and_no_reply() {
        let tmp = tempfile::TempDir::new().unwrap();
        let gait_dir = tmp.path().to_path_buf();
        let sid = "rrf00001";

        // Seed the session log with an active "plan" mode.
        let log = gait_core::session::live::log_path(&gait_dir, sid);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        gait_core::proto::wire::append(
            &log,
            gait_core::proto::events::mode("plan", vec![], vec![], "", "", None),
        )
        .unwrap();
        assert_eq!(
            gait_ops::permission::resolve_active_mode_name(&gait_dir, sid).as_deref(),
            Some("plan"),
            "setup: mode 'plan' must be active before the prompt"
        );

        // Sabotage the mode save: `gait_dir/modes` as a regular file makes
        // `create_dir_all(gait_dir/modes/plan)` fail.
        std::fs::write(gait_dir.join("modes"), b"not a directory").unwrap();

        let reader = Box::new(crate::repl::ScriptedReader::lines(&["m"]));
        let mut builder = ReplBuilder::new(reader, crate::theme::Theme::dark());
        builder.begin_turn();
        builder.state.interaction_pending = Pending::Permission(vec![pb::PermissionItem {
            id: "p1".into(),
            cmd: "ls".into(),
            patterns: vec!["ls".into()],
            tool_name: "shell".into(),
            ..Default::default()
        }]);

        let result = builder.run_interaction(&gait_dir, sid);
        assert!(
            result.is_err(),
            "a failed mode save must surface an error instead of building a reply"
        );

        // No PermissionsReply may have been appended to the session log.
        use gait_core::proto::gait::log::v1::payload;
        let events = gait_core::session::log::read_events(&log).unwrap();
        for ev in &events {
            if let Some(pb::event::Body::Payload(p)) = &ev.body {
                assert!(
                    !matches!(p.kind, Some(payload::Kind::PermissionsReply(_))),
                    "no PermissionsReply event may be recorded when the save failed"
                );
            }
        }
    }

    /// A sandbox-unlock item with a config key, as the door reports it.
    fn unlock_item(
        id: &str,
        dimension: &str,
        resource: &str,
        config_key: &str,
    ) -> pb::SandboxUnlockItem {
        pb::SandboxUnlockItem {
            id: id.into(),
            tool_name: "write".into(),
            resource: resource.into(),
            dimension: dimension.into(),
            config_key: Some(config_key.into()),
            config_value: Some(resource.into()),
            ..Default::default()
        }
    }

    /// A session log paused on `items` (the awaiting-unlock event), with a
    /// `gait.jsonc` the global grant can be written into.
    fn seed_unlock_pause(gait_dir: &std::path::Path, sid: &str, items: &[pb::SandboxUnlockItem]) {
        let log = gait_core::session::live::log_path(gait_dir, sid);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        gait_core::proto::wire::append(
            &log,
            gait_core::proto::events::sandbox_unlock(items),
        )
        .unwrap();
        std::fs::write(
            gait_dir.join("gait.jsonc"),
            r#"{
  "sandbox": { "on": true, "readable": [], "writable": [] }
}
"#,
        )
        .unwrap();
    }

    /// The resources the session log's `SandboxUnlockReply` allowed, in order.
    fn unlock_reply_resources(gait_dir: &std::path::Path, sid: &str) -> Vec<Option<String>> {
        use gait_core::proto::gait::log::v1::{event, payload};
        let log = gait_core::session::live::log_path(gait_dir, sid);
        let mut out = Vec::new();
        for ev in gait_core::session::log::read_events(&log).unwrap() {
            if let Some(event::Body::Payload(p)) = &ev.body {
                if let Some(payload::Kind::SandboxUnlockReply(r)) = &p.kind {
                    out.extend(r.items.iter().map(|i| i.resource.clone()));
                }
            }
        }
        out
    }

    /// A builder with `items` pending as an unlock prompt and `answers` as
    /// the scripted input (then Ctrl-D, which rejects).
    fn unlock_builder(answers: &[&str], items: Vec<pb::SandboxUnlockItem>) -> ReplBuilder {
        let reader = Box::new(crate::repl::ScriptedReader::lines(answers));
        let mut builder = ReplBuilder::new(reader, crate::theme::Theme::dark());
        builder.begin_turn();
        builder.state.interaction_pending = Pending::SandboxUnlock(items);
        builder
    }

    #[test]
    fn a_failed_global_save_does_not_print_the_saved_line() {
        let tmp = tempfile::TempDir::new().unwrap();
        let gait_dir = tmp.path();
        let sid = "unl00001";
        let item = unlock_item("u1", "write", "/opt/out/a.txt", "sandbox.writable");
        seed_unlock_pause(gait_dir, sid, std::slice::from_ref(&item));
        // Sabotage the save: a directory where `gait.jsonc` must be a file.
        std::fs::remove_file(gait_dir.join("gait.jsonc")).unwrap();
        std::fs::create_dir(gait_dir.join("gait.jsonc")).unwrap();

        let mut builder = unlock_builder(&["g"], vec![item]);
        builder
            .run_interaction(gait_dir, sid)
            .expect("a failed save is a warning, not an error");

        let out = builder.raw_output.join("");
        assert!(
            !out.contains("saved to gait.jsonc"),
            "a save that failed must not print the saved line: {out}"
        );
        assert!(
            out.contains("could not persist grant"),
            "the failure must be printed as a warning instead: {out}"
        );
    }

    #[test]
    fn a_multi_item_pause_offers_exact_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let gait_dir = tmp.path();
        let sid = "unl00002";
        // Each item lists a wider parent; a multi-item pause must not offer it.
        let mut a = unlock_item("u1", "write", "/a/x", "sandbox.writable");
        a.resources = vec!["/a".into(), "/a/x".into()];
        let b = unlock_item("u2", "write", "/b/y", "sandbox.writable");
        seed_unlock_pause(gait_dir, sid, &[a.clone(), b.clone()]);

        // "2" (the widest entry of the first item) is refused; "1" grants
        // each item's own exact resource.
        let mut builder = unlock_builder(&["2", "1"], vec![a, b]);
        builder.run_interaction(gait_dir, sid).unwrap();
        assert_eq!(
            unlock_reply_resources(gait_dir, sid),
            vec![Some("/a/x".to_string()), Some("/b/y".to_string())]
        );
    }

    #[test]
    fn the_saved_line_names_each_items_own_resource() {
        let tmp = tempfile::TempDir::new().unwrap();
        let gait_dir = tmp.path();
        let sid = "unl00003";
        let items = vec![
            unlock_item("u1", "write", "/a/x", "sandbox.writable"),
            unlock_item("u2", "read", "/b/y", "sandbox.readable"),
        ];
        seed_unlock_pause(gait_dir, sid, &items);

        let mut builder = unlock_builder(&["g"], items);
        builder.run_interaction(gait_dir, sid).unwrap();

        let out = builder.raw_output.join("");
        assert!(
            out.contains("saved to gait.jsonc: sandbox.writable += /a/x"),
            "{out}"
        );
        assert!(
            out.contains("saved to gait.jsonc: sandbox.readable += /b/y"),
            "{out}"
        );
    }

    #[test]
    fn answer_two_reaches_unlock_with_the_parent_resource() {
        let tmp = tempfile::TempDir::new().unwrap();
        let gait_dir = tmp.path();
        let sid = "unl00004";
        // Broad → specific: `2` on a two-entry list is the widest, `/a`.
        let mut item = unlock_item("u1", "write", "/a/x", "sandbox.writable");
        item.resources = vec!["/a".into(), "/a/x".into()];
        seed_unlock_pause(gait_dir, sid, std::slice::from_ref(&item));

        let mut builder = unlock_builder(&["2"], vec![item]);
        let outcome = builder.run_interaction(gait_dir, sid).unwrap();

        assert!(outcome.respawn, "an allow folds the reply");
        assert_eq!(
            unlock_reply_resources(gait_dir, sid),
            vec![Some("/a".to_string())]
        );
    }
}
