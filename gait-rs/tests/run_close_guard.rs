//! A structural guard over the whole workspace's sources (no harness state).
//!
//! The run-closing payload kinds — `RunComplete`, `RunCancelled`,
//! `RunFailed` — and their constructor fns (`run_complete`, `run_cancelled`,
//! `run_failed`) may only be BUILT from `close_run` (and `run_failed_event`)
//! in `src/turn/run_machine.rs`, or from the constructors' own definitions in
//! `crates/gait-state/src/proto/events.rs`. Reading one — a match arm, a
//! pattern, a type annotation — is fine anywhere.
//!
//! The scan is syntactic (syn 2): a closing kind appearing as an expression
//! (struct literal, call, path) is a build; every pattern and type position
//! is a read. Test code is decided by walking the module tree from each
//! crate's roots (`#[cfg(test)]` items transitively, `tests/` directories),
//! never by file-name guesses.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use syn::spanned::Spanned;

// -- scan (pure, over source text) -------------------------------------------

/// Closing payload kinds and their constructor fns, by final path segment.
fn closing_kind(segment: &str) -> bool {
    matches!(segment, "RunComplete" | "RunCancelled" | "RunFailed")
}

fn closing_ctor(segment: &str) -> bool {
    matches!(segment, "run_complete" | "run_cancelled" | "run_failed")
}

/// Resolve a written path's final segment through the file's `use` renames:
/// a bare identifier that a `use ... as ...` bound to a closing name counts.
fn segment_is_closing(imports: &HashMap<String, String>, segment: &str) -> bool {
    closing_kind(segment)
        || closing_ctor(segment)
        || imports
            .get(segment)
            .is_some_and(|canonical| closing_kind(canonical) || closing_ctor(canonical))
}

fn last_segment(path: &syn::Path) -> Option<String> {
    path.segments.last().map(|s| s.ident.to_string())
}

/// The 1-based line of a span, for violation reports.
fn line_of(span: proc_macro2::Span) -> usize {
    span.start().line
}

/// Inclusive (start_line, end_line) of each item whose attributes mark it as
/// a cfg(test)-shaped gate, recursively.
/// Whether a cfg body expression is a cfg(test)-shaped gate: `test`,
/// `all(test, ..)` or `all(.., test)` — but not `test_foo` or `testing`.
/// `all(test, ..)` parses as a CALL whose callee is the one-segment path
/// `all`, with `test` among its ARGUMENTS (not as a two-segment callee).
fn expr_is_cfg_test(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Paren(inner) => expr_is_cfg_test(&inner.expr),
        syn::Expr::Binary(bin) => {
            matches!(bin.op, syn::BinOp::And(_))
                && (expr_is_cfg_test(&bin.left) || expr_is_cfg_test(&bin.right))
        }
        syn::Expr::Call(call) => {
            let syn::Expr::Path(p) = &*call.func else {
                return false;
            };
            let segments: Vec<String> = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let callee_is_all = segments.last().map(String::as_str) == Some("all")
                && segments.len() <= 2;
            callee_is_all && call.args.iter().any(expr_is_cfg_test)
        }
        syn::Expr::Path(p) => p.path.is_ident("test"),
        _ => false,
    }
}

/// Whether one attribute declares a cfg(test)-shaped gate.
fn attr_is_cfg_test(attr: &syn::Attribute) -> bool {
    if !attr.path().is_ident("cfg") {
        return false;
    }
    let Ok(nested) = attr.parse_args_with(<syn::Expr as syn::parse::Parse>::parse) else {
        return false;
    };
    expr_is_cfg_test(&nested)
}

fn cfg_test_regions(items: &[syn::Item], lines: &[&str]) -> Vec<(usize, usize)> {
    fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
        match item {
            syn::Item::Const(i) => &i.attrs,
            syn::Item::Enum(i) => &i.attrs,
            syn::Item::Fn(i) => &i.attrs,
            syn::Item::Impl(i) => &i.attrs,
            syn::Item::Mod(i) => &i.attrs,
            syn::Item::Static(i) => &i.attrs,
            syn::Item::Struct(i) => &i.attrs,
            syn::Item::Trait(i) => &i.attrs,
            syn::Item::Type(i) => &i.attrs,
            syn::Item::Union(i) => &i.attrs,
            syn::Item::Use(i) => &i.attrs,
            syn::Item::Macro(i) => &i.attrs,
            _ => &[],
        }
    }
    fn walk(items: &[syn::Item], lines: &[&str], out: &mut Vec<(usize, usize)>) {
        for item in items {
            let test_attr = item_attrs(item)
                .iter()
                .any(|a| attr_is_cfg_test(a) || a.path().is_ident("test"));
            if test_attr {
                out.push(item_span(item, lines));
            }
            if let syn::Item::Mod(m) = item {
                if !test_attr {
                    if let Some((_, content)) = &m.content {
                        walk(content, lines, out);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(items, lines, &mut out);
    out
}

/// Inclusive (start, end) 1-based lines of an item. Fallback spans from
/// string parsing report start == end, so the end line is found by brace
/// counting from the start line.
fn item_span_end(start: usize, lines: &[&str]) -> usize {
    let mut depth: isize = 0;
    let mut seen_open = false;
    for (idx, line) in lines.iter().enumerate().skip(start.saturating_sub(1)) {
        depth += line.chars().filter(|c| *c == '{').count() as isize;
        depth -= line.chars().filter(|c| *c == '}').count() as isize;
        if line.contains('{') {
            seen_open = true;
        }
        if seen_open && depth <= 0 {
            return idx + 1;
        }
    }
    lines.len()
}

fn item_span(item: &syn::Item, lines: &[&str]) -> (usize, usize) {
    let span = syn::spanned::Spanned::span(item);
    let start = span.start().line;
    let end = span.end().line;
    if end >= start {
        (start, end)
    } else {
        (start, item_span_end(start, lines))
    }
}

/// The file's non-glob `use` bindings: local name -> canonical final segment.
fn collect_imports(file: &syn::File) -> HashMap<String, String> {
    let mut map = HashMap::new();
    fn walk_tree(map: &mut HashMap<String, String>, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(p) => walk_tree(map, &p.tree),
            syn::UseTree::Name(n) => {
                map.insert(n.ident.to_string(), n.ident.to_string());
            }
            syn::UseTree::Rename(r) => {
                map.insert(r.rename.to_string(), r.ident.to_string());
            }
            syn::UseTree::Glob(_) => {} // glob-free imports only
            syn::UseTree::Group(g) => {
                for inner in &g.items {
                    walk_tree(map, inner);
                }
            }
        }
    }
    fn walk_items(map: &mut HashMap<String, String>, items: &[syn::Item]) {
        for item in items {
            match item {
                syn::Item::Use(u) => walk_tree(map, &u.tree),
                syn::Item::Mod(m) => {
                    if let Some((_, content)) = &m.content {
                        walk_items(map, content);
                    }
                }
                _ => {}
            }
        }
    }
    walk_items(&mut map, &file.items);
    map
}

/// The whole scan over one file's source. `path_label` names the file in
/// reports; `is_test_file` comes from the module walk (never from the name).
fn violations_in(path_label: &str, source: &str, is_test_file: bool) -> Vec<String> {
    // Pure test snippets are wrapped as a fn body so syn sees items; the
    // wrap adds ONE leading line, which reporting offsets back out.
    let is_snippet = syn::parse_str::<syn::File>(source).is_err();
    let file_source = if is_snippet {
        format!("fn __wrap() {{ {source}\n}}")
    } else {
        source.to_string()
    };
    let line_offset = if is_snippet { 1 } else { 0 };
    let parsed: syn::File = match syn::parse_str(&file_source) {
        Ok(f) => f,
        Err(e) => {
            // Fail closed: ANY source — snippet-wrapped or not — that syn
            // cannot parse is not silently skipped.
            panic!("{path_label}: source does not parse: {e}");
        }
    };
    let in_events = path_label.ends_with("crates/gait-state/src/proto/events.rs");
    let in_run_machine = path_label.ends_with("src/turn/run_machine.rs");
    let lines: Vec<&str> = file_source.lines().collect();

    // Allowed regions in run_machine.rs: the TOP-LEVEL `fn close_run` and
    // `fn run_failed_event` only — a nested module's same-named fn is not an
    // allowed place.
    let mut allowed: Vec<(usize, usize)> = Vec::new();
    if in_run_machine {
        for item in &parsed.items {
            if let syn::Item::Fn(f) = item {
                if f.sig.ident == "close_run" || f.sig.ident == "run_failed_event" {
                    let (s, e) = item_span(item, &lines);
                    allowed.push((s - line_offset, e - line_offset));
                }
            }
        }
    }

    // Constructor definitions in events.rs: their own bodies are allowed.
    let mut ctor_bodies: Vec<(usize, usize)> = Vec::new();
    if in_events {
        for item in &parsed.items {
            if let syn::Item::Fn(f) = item {
                if closing_ctor(&f.sig.ident.to_string()) {
                    let (s, e) = item_span(item, &lines);
                    ctor_bodies.push((s - line_offset, e - line_offset));
                }
            }
        }
    }

    let test_regions: Vec<(usize, usize)> = cfg_test_regions(&parsed.items, &lines)
        .into_iter()
        .map(|(s, e)| (s - line_offset, e - line_offset))
        .collect();
    let imports = collect_imports(&parsed);

    use syn::visit::{self, Visit};
    struct Scan<'a> {
        label: &'a str,
        imports: &'a HashMap<String, String>,
        is_test_file: bool,
        test_regions: &'a [(usize, usize)],
        allowed: &'a [(usize, usize)],
        ctor_bodies: &'a [(usize, usize)],
        // (No state field: the narrow `RunResult` allowance is decided per
        // direct argument, see the `State::{Complete,Cancelled,Failed}`
        // call handling in visit_expr_call.)
        // Lines reported are 1-based over the ORIGINAL source; syn's spans
        // include any synthetic wrap line.
        line_offset: usize,
        bad: Vec<String>,
    }

    impl<'a> Scan<'a> {
        /// Is this expression, ITSELF, a closing-kind build? Such an
        /// expression as the direct argument of a
        /// `run_result::State::{Complete,Cancelled,Failed}` call is the
        /// narrow `RunResult` allowance.
        fn direct_closing_build(&self, arg: &syn::Expr) -> bool {
            match arg {
                syn::Expr::Struct(e) => segment_is_closing(self.imports, &last_segment(&e.path).unwrap_or_default()),
                syn::Expr::Path(p) => segment_is_closing(self.imports, &last_segment(&p.path).unwrap_or_default()),
                syn::Expr::Call(c) => {
                    let syn::Expr::Path(p) = &*c.func else {
                        return false;
                    };
                    let segments: Vec<String> = p
                        .path
                        .segments
                        .iter()
                        .map(|s| s.ident.to_string())
                        .collect();
                    let last = segments.last().map(String::as_str).unwrap_or("");
                    let last_is_closing = closing_kind(last) || closing_ctor(last);
                    let prev_is_closing = segments.len() >= 2
                        && segment_is_closing(self.imports, &segments[segments.len() - 2]);
                    last_is_closing || (prev_is_closing && last.chars().next().is_some_and(|c| c.is_lowercase()))
                }
                _ => false,
            }
        }
        /// Visit the children of a DIRECT closing-build argument of a
        /// `run_result::State::{Complete,Cancelled,Failed}` call. The node
        /// itself is exempt, but everything inside it is scanned normally
        /// (a nested build is flagged).
        fn visit_direct_arg(&mut self, arg: &syn::Expr) {
            match arg {
                syn::Expr::Struct(e) => {
                    for field in e.fields.iter() {
                        self.visit_expr(&field.expr);
                    }
                    if let Some(rest) = &e.rest {
                        self.visit_expr(rest);
                    }
                }
                syn::Expr::Call(c) => {
                    self.visit_expr(&c.func);
                    for inner in &c.args {
                        self.visit_expr(inner);
                    }
                }
                syn::Expr::Path(_) => {} // a bare path has no children
                _ => self.visit_expr(arg),
            }
        }
        fn line_is_test(&self, line: usize) -> bool {
            self.is_test_file
                || self
                    .test_regions
                    .iter()
                    .any(|(s, e)| line >= *s && line <= *e)
        }
        fn in_allowed(&self, line: usize, regions: &[(usize, usize)]) -> bool {
            regions.iter().any(|(s, e)| line >= *s && line <= *e)
        }
        fn flag(&mut self, name: &str, span: proc_macro2::Span) {
            let line = line_of(span).saturating_sub(self.line_offset);
            if self.line_is_test(line)
                || self.in_allowed(line, self.allowed)
                || self.in_allowed(line, self.ctor_bodies)
            {
                return;
            }
            let head = format!("{}:{}:", self.label, line);
            if self.bad.iter().any(|b| b.starts_with(&head)) {
                return;
            }
            self.bad.push(format!(
                "{}:{}: run-closing `{}` built outside `close_run`",
                self.label, line, name
            ));
        }
        fn check_closing_path(&mut self, path: &syn::Path) {
            if let Some(seg) = last_segment(path) {
                if segment_is_closing(self.imports, &seg) {
                    let span = path.segments.last().unwrap().ident.span();
                    self.flag(&seg, span);
                }
            }
        }
        /// A fn returning `CloseRun` outside run_machine.rs is a closer,
        /// whichever kind of fn it is (item, impl method, trait method,
        /// closure).
        fn returns_close_run(&mut self, ret: &syn::ReturnType, span: proc_macro2::Span) {
            if let syn::ReturnType::Type(_, ty) = ret {
                if let syn::Type::Path(tp) = ty.as_ref() {
                    if last_segment(&tp.path).as_deref() == Some("CloseRun") {
                        self.flag_close_run("fn returns `CloseRun`", span);
                    }
                }
            }
        }
        fn flag_close_run(&mut self, what: &str, span: proc_macro2::Span) {
            let line = line_of(span).saturating_sub(self.line_offset);
            if self.label.ends_with("src/turn/run_machine.rs") || self.line_is_test(line) {
                return;
            }
            self.bad
                .push(format!("{}:{}: `{}` outside `close_run`", self.label, line, what));
        }
        fn is_state_ctor_call(func: &syn::Expr) -> bool {
            let syn::Expr::Path(p) = func else {
                return false;
            };
            // Path segments only — never generic arguments.
            let segments: Vec<String> = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            segments.len() >= 3
                && segments[segments.len() - 3] == "run_result"
                && segments[segments.len() - 2] == "State"
                && matches!(
                    segments[segments.len() - 1].as_str(),
                    "Complete" | "Cancelled" | "Failed"
                )
        }
        /// Raw-token scan for a closing name: fail closed.
        fn tokens_mention_closing(tokens: &proc_macro2::TokenStream) -> Option<String> {
            for token in tokens.clone() {
                if let proc_macro2::TokenTree::Ident(ident) = token {
                    let name = ident.to_string();
                    if closing_kind(&name) || closing_ctor(&name) {
                        return Some(name);
                    }
                }
            }
            None
        }
        /// Scan a macro invocation body. `macro_rules` bodies are tokens;
        /// `matches!` parses as expr, `,`, multi-pattern, optional guard;
        /// other macros parse as a comma-separated expression list; a body
        /// that does not parse and whose tokens mention a closing name is
        /// FLAGGED (fail closed).
        fn visit_macro_body(&mut self, mac: &syn::Macro, span: proc_macro2::Span) {
            if mac.path.is_ident("macro_rules") {
                if let Some(name) = Self::tokens_mention_closing(&mac.tokens) {
                    self.flag(&name, span);
                }
                return;
            }
            if mac.path.is_ident("matches") {
                let parsed = mac.parse_body_with(|input: syn::parse::ParseStream| {
                    let expr: syn::Expr = input.parse()?;
                    input.parse::<syn::Token![,]>()?;
                    let _pats = syn::Pat::parse_multi_with_leading_vert(input)?;
                    if input.peek(syn::Token![if]) {
                        input.parse::<syn::Token![if]>()?;
                        let guard: syn::Expr = input.parse()?;
                        // A guard expression is scanned too: a closing build
                        // hidden in `matches!(.., .. if guard)` is flagged.
                        self.visit_expr(&guard);
                    }
                    Ok(expr)
                });
                match parsed {
                    Ok(scrutinee) => self.visit_expr(&scrutinee),
                    Err(_) => {
                        if let Some(name) = Self::tokens_mention_closing(&mac.tokens) {
                            self.flag(&name, span);
                        }
                    }
                }
                return;
            }
            let parsed = mac.parse_body_with(|input: syn::parse::ParseStream| {
                syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated(input)
            });
            match parsed {
                Ok(exprs) => {
                    for e in exprs {
                        self.visit_expr(&e);
                    }
                }
                Err(_) => {
                    if let Some(name) = Self::tokens_mention_closing(&mac.tokens) {
                        self.flag(&name, span);
                    }
                }
            }
        }
    }

    impl<'a, 'ast> Visit<'ast> for Scan<'a> {
        fn visit_expr_path(&mut self, i: &syn::ExprPath) {
            self.check_closing_path(&i.path);
            visit::visit_expr_path(self, i);
        }
        fn visit_expr_struct(&mut self, i: &syn::ExprStruct) {
            if last_segment(&i.path).as_deref() == Some("CloseRun") {
                self.flag_close_run("CloseRun { .. }", i.path.span());
            }
            self.check_closing_path(&i.path);
            visit::visit_expr_struct(self, i);
        }
        fn visit_expr_call(&mut self, i: &syn::ExprCall) {
            // A constructor path like `pb::RunComplete::default()` is a
            // call whose callee path carries the closing name one segment
            // up — visit_expr_path only sees the LAST segment, so the
            // penultimate one is checked here (and only when the last
            // segment is not itself closing, which would double-report).
            if let syn::Expr::Path(p) = &*i.func {
                let segments: Vec<String> = p
                    .path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect();
                if segments.len() >= 2 {
                    let last = &segments[segments.len() - 1];
                    let prev = &segments[segments.len() - 2];
                    let last_is_closing = closing_kind(last) || closing_ctor(last);
                    let prev_is_closing = segment_is_closing(self.imports, prev);
                    if !last_is_closing && prev_is_closing {
                        let span = p.path.segments[segments.len() - 2].ident.span();
                        self.flag(prev, span);
                    }
                }
            }
            if Self::is_state_ctor_call(&i.func) {
                // The narrow `RunResult` allowance: a closing-kind build is
                // allowed only as the DIRECT argument — and only that ONE
                // node is exempt. Its children are scanned normally, so a
                // build hidden inside it (e.g. `State::Complete(
                // run_complete(g(pb::RunFailed { .. })))`) is still flagged.
                self.visit_expr(&i.func);
                for arg in &i.args {
                    if self.direct_closing_build(arg) {
                        self.visit_direct_arg(arg);
                    } else {
                        self.visit_expr(arg);
                    }
                }
                return;
            }
            visit::visit_expr_call(self, i);
        }
        fn visit_expr_macro(&mut self, i: &syn::ExprMacro) {
            self.visit_macro_body(&i.mac, syn::spanned::Spanned::span(i));
        }
        fn visit_stmt_macro(&mut self, i: &syn::StmtMacro) {
            self.visit_macro_body(&i.mac, syn::spanned::Spanned::span(i));
        }
        fn visit_item_macro(&mut self, i: &syn::ItemMacro) {
            self.visit_macro_body(&i.mac, syn::spanned::Spanned::span(i));
        }
        fn visit_item_fn(&mut self, i: &syn::ItemFn) {
            self.returns_close_run(&i.sig.output, i.sig.fn_token.span());
            visit::visit_item_fn(self, i);
        }
        fn visit_impl_item_fn(&mut self, i: &syn::ImplItemFn) {
            // `impl` methods returning `CloseRun` are closers too.
            self.returns_close_run(&i.sig.output, i.sig.fn_token.span());
            visit::visit_impl_item_fn(self, i);
        }
        fn visit_trait_item_fn(&mut self, i: &syn::TraitItemFn) {
            if !matches!(i.sig.output, syn::ReturnType::Default) {
                self.returns_close_run(&i.sig.output, i.sig.fn_token.span());
            }
            visit::visit_trait_item_fn(self, i);
        }
        fn visit_expr_closure(&mut self, i: &syn::ExprClosure) {
            if let syn::ReturnType::Type(_, _) = &i.output {
                self.returns_close_run(&i.output, i.output.span());
            }
            visit::visit_expr_closure(self, i);
        }
    }

    let mut scan = Scan {
        label: path_label,
        imports: &imports,
        is_test_file,
        test_regions: &test_regions,
        allowed: &allowed,
        ctor_bodies: &ctor_bodies,
        line_offset,
        bad: Vec::new(),
    };
    scan.visit_file(&parsed);
    scan.bad
}

// -- module walk: which files are test code ----------------------------------

/// Every crate directory (the gait workspace root plus crates/*).
fn crate_dirs() -> Vec<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut dirs = vec![root.clone()];
    let crates = root.join("crates");
    if let Ok(entries) = fs::read_dir(&crates) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    dirs
}

/// Module-walk roots: lib.rs, main.rs, src/bin/*.rs and the `[[test]]` paths
/// declared in each Cargo.toml.
fn walk_roots(crate_dir: &Path) -> Vec<(PathBuf, bool)> {
    let src = crate_dir.join("src");
    let mut roots = Vec::new();
    for name in ["lib.rs", "main.rs"] {
        let p = src.join(name);
        if p.is_file() {
            roots.push((p, false));
        }
    }
    let bin_dir = src.join("bin");
    if let Ok(entries) = fs::read_dir(&bin_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                roots.push((p, false));
            }
        }
    }
    // `[[test]]` paths from Cargo.toml — test targets.
    if let Ok(manifest) = fs::read_to_string(crate_dir.join("Cargo.toml")) {
        let mut rest = manifest.as_str();
        while let Some(at) = rest.find("[[test]]") {
            let chunk = &rest[at..];
            let chunk = chunk.split("[[").next().unwrap_or(chunk);
            for line in chunk.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("path") {
                    if let Some(value) = trimmed
                        .split('=')
                        .nth(1)
                        .and_then(|v| v.trim().strip_prefix('"'))
                        .and_then(|v| v.strip_suffix('"'))
                    {
                        let p = crate_dir.join(value);
                        if p.is_file() {
                            roots.push((p, true));
                        }
                    }
                }
            }
            rest = &rest[at + 8..];
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

/// Is this path test code by location: anything under a `tests/` directory
/// (`tests/` at a crate root or `crates/*/tests/`).
fn path_is_in_tests_dir(path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .any(|a| a.file_name().and_then(|n| n.to_str()) == Some("tests"))
}

/// Whether an attribute list declares a cfg(test)-shaped gate.
fn attrs_are_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(attr_is_cfg_test)
}

/// Walk the module tree from `file`. Every `.rs` file reached is recorded as
/// test or non-test. Unreached `.rs` files default to NON-test (fail closed).
/// A `*_tests.rs` / `tests.rs` file declared with a plain `mod` is NOT test
/// code — only `#[cfg(test)]` makes it so.
fn classify_from(file: &Path, is_test: bool, out: &mut HashMap<PathBuf, bool>) {
    if out.contains_key(file) {
        return;
    }
    let Ok(source) = fs::read_to_string(file) else {
        return;
    };
    out.insert(file.to_path_buf(), is_test);
    let parsed: syn::File = match syn::parse_str(&source) {
        Ok(f) => f,
        Err(_) => return,
    };
    let dir = file.parent().unwrap_or(Path::new(".")).to_path_buf();
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    // A `mod.rs` / `lib.rs` / `main.rs` owns its directory; a named module
    // file `foo.rs` hosts submodules under `foo/`.
    let owns_dir = matches!(stem, "mod" | "lib" | "main");

    /// Resolve a `mod name;` child of the file at `dir` with stem `stem`.
    /// A `mod.rs` / `lib.rs` / `main.rs` owns its directory: children live
    /// in `dir`. A named module file `foo.rs` hosts its submodules under
    /// `dir/foo/` — that is what the parent's STEM is for.
    fn resolve(mod_name: &str, dir: &Path, owns_dir: bool, stem: &str) -> Option<PathBuf> {
        let base = if owns_dir {
            dir.to_path_buf()
        } else {
            dir.join(stem)
        };
        let direct = base.join(format!("{mod_name}.rs"));
        if direct.is_file() {
            return Some(direct);
        }
        let nested = base.join(mod_name).join("mod.rs");
        nested.is_file().then_some(nested)
    }

    fn walk_items(
        items: &[syn::Item],
        dir: &Path,
        owns_dir: bool,
        stem: &str,
        is_test: bool,
        out: &mut HashMap<PathBuf, bool>,
    ) {
        for item in items {
            let syn::Item::Mod(m) = item else { continue };
            let mod_is_test = is_test || attrs_are_cfg_test(&m.attrs);
            let path_attr = m.attrs.iter().find_map(|a| {
                if a.path().is_ident("path") {
                    if let syn::Meta::NameValue(nv) = &a.meta {
                        if let syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(s),
                            ..
                        }) = &nv.value
                        {
                            return Some(s.value());
                        }
                    }
                }
                None
            });
            match &m.content {
                Some((_, inner)) => {
                    // An inline module is a named module: it hosts its own
                    // submodules under `<owning dir>/<name>/`, where the
                    // owning dir is `dir` for a mod.rs-style file and
                    // `dir/<stem>/` for a named module file. The parent
                    // stem is therefore passed down so a `mod y;` inside
                    // the inline module resolves under the hosting file's
                    // own directory. The cfg(test)-ness passes down to
                    // those files; cfg(test) line regions inside the file
                    // are handled in violations_in.
                    let base = if owns_dir {
                        dir.to_path_buf()
                    } else {
                        dir.join(stem)
                    };
                    walk_items(
                        inner,
                        &base,
                        true,
                        &m.ident.to_string(),
                        mod_is_test,
                        out,
                    );
                }
                None => {
                    let name = m.ident.to_string();
                    let resolved = if let Some(p) = path_attr {
                        // `#[path]` is relative to the owning directory: the
                        // module's own directory for mod.rs-style files, the
                        // parent module file's own directory (`dir` when it
                        // owns the directory, `dir/<stem>/` otherwise).
                        let base = if owns_dir {
                            dir.to_path_buf()
                        } else {
                            dir.join(stem)
                        };
                        let p = base.join(p);
                        p.is_file().then_some(p)
                    } else {
                        resolve(&name, &dir, owns_dir, stem)
                    };
                    if let Some(path) = resolved {
                        classify_from(&path, mod_is_test, out);
                    }
                }
            }
        }
    }

    walk_items(&parsed.items, &dir, owns_dir, stem, is_test, out);
}

/// Classify every `.rs` source the walk reaches; unreached files are NON-test
/// (fail closed) because violations_in is only called with a walked answer
/// here and defaults to false.
fn classify_workspace() -> HashMap<PathBuf, bool> {
    let mut map = HashMap::new();
    for crate_dir in crate_dirs() {
        for (root, is_test_target) in walk_roots(&crate_dir) {
            classify_from(&root, is_test_target, &mut map);
        }
    }
    map
}

// -- the real-tree guard -----------------------------------------------------

fn violations() -> Vec<String> {
    let classified = classify_workspace();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut roots: Vec<PathBuf> = vec![
        root.join("src"),
        root.join("crates"),
        root.join("examples"),
        root.join("xtask"),
    ];
    let mut files = Vec::new();
    while let Some(dir) = roots.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                roots.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                files.push(path);
            }
        }
    }
    let mut bad = Vec::new();
    for file in files {
        let Ok(source) = fs::read_to_string(&file) else {
            continue;
        };
        // A file the module walk did not reach is scanned as NON-test
        // (fail closed). `crates/*/tests/` and `tests/` contents are reached
        // through `[[test]]` roots; anything else there stays non-test.
        // `crates/*/tests/` and `tests/` are test code regardless of whether
        // the module walk reaches them through a `[[test]]` root.
        let is_test = classified.get(&file).copied().unwrap_or(false)
            || path_is_in_tests_dir(&file);
        bad.extend(violations_in(&file.to_string_lossy(), &source, is_test));
    }
    bad.sort();
    bad
}

#[test]
fn run_closing_event_builds_are_only_made_in_close_run() {
    let bad = violations();
    assert!(
        bad.is_empty(),
        "run-closing event builds must only be made from `close_run` \
         (the events module's own definitions and test callers are allowed):\n{}",
        bad.join("\n")
    );
}

// -- planted-bypass tests, each named for its hole ---------------------------

#[test]
fn a_default_built_closing_kind_is_flagged() {
    let source = "    let x = pb::RunComplete::default();";
    let bad = violations_in("src/turn/elsewhere.rs", source, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
}

#[test]
fn a_split_across_lines_literal_is_flagged() {
    let source = "    let x = pb::payload::Kind::RunFailed(\n        pb::RunFailed { message: None },\n    );";
    let bad = violations_in("src/turn/elsewhere.rs", source, false);
    assert_eq!(bad.len(), 2, "{bad:?}");
}

#[test]
fn a_bare_type_after_use_is_flagged() {
    // `use` brings the kind in bare; a literal spelled without the prefix is
    // still a build, even though the file also mentions it as a type.
    let source = "use pb::RunComplete;\nfn f() -> pb::RunComplete { let _ = RunComplete { }; todo!() }";
    let bad = violations_in("src/turn/elsewhere.rs", source, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
}

#[test]
fn a_renamed_constructor_import_is_flagged() {
    let source = "use crate::proto::events::run_complete as finish;\nfn f() { let _ = finish(Default::default()); }";
    let bad = violations_in("src/turn/elsewhere.rs", source, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
}

#[test]
fn a_wire_body_build_is_flagged_but_a_match_arm_is_not() {
    // The build (events.rs ~412 shape) — flagged outside the machine.
    let build = "fn f() { wire::body(pb::payload::Kind::RunComplete(result)) }";
    let bad = violations_in("src/turn/elsewhere.rs", build, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
    // The reader (run_lifecycle.rs ~410 shape) — never flagged.
    let reader = r#"
fn read(event: &Event) {
    match crate::turn::event_kind(event) {
        Some(payload::Kind::RunComplete(result)) => Some(result),
        Some(payload::Kind::RunCancelled(result)) => Some(result),
        Some(payload::Kind::RunFailed(result)) => Some(result),
        _ => None,
    }
}
"#;
    assert!(
        violations_in("src/turn/run_lifecycle.rs", reader, false).is_empty(),
        "match arms are readers"
    );
    // Multi-line `|` arms are readers too.
    let multi = r#"
fn read(event: &Event) -> usize {
    match crate::turn::event_kind(event) {
        Some(payload::Kind::RunComplete(_))
            | Some(payload::Kind::RunCancelled(_))
            | Some(payload::Kind::RunFailed(_)) => 1,
        _ => 0,
    }
}
"#;
    assert!(
        violations_in("src/turn/run_lifecycle.rs", multi, false).is_empty(),
        "multi-line or-arms are readers"
    );
}

#[test]
fn a_close_run_in_a_nested_module_is_not_allowed() {
    let source = r#"
mod helpers {
    pub fn close_run(ctx: &Ctx) -> anyhow::Result<()> {
        ctx.log.append_body(
            crate::proto::events::run_complete(pb::RunComplete::default()),
        )
    }
}
"#;
    let bad = violations_in("src/turn/run_machine.rs", source, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
}

#[test]
fn a_close_run_token_literal_outside_the_machine_is_flagged() {
    let source = "fn f(cmd: CloseRun) { let _ = CloseRun { }; }";
    let bad = violations_in("src/turn/elsewhere.rs", source, false);
    assert!(!bad.is_empty(), "{bad:?}");
    // …but inside run_machine.rs it is the machine's own token.
    assert!(
        violations_in("src/turn/run_machine.rs", source, false).is_empty(),
        "{bad:?}"
    );
}

#[test]
fn a_run_result_state_value_is_not_flagged() {
    // `pb::run_result::State` is a DIFFERENT enum; its Complete/Cancelled/
    // Failed values are reads, and a closing kind may appear only as the
    // direct argument of such a call.
    let source = r#"
fn fold(result: pb::RunComplete) -> pb::run_result::State {
    pb::run_result::State::Complete(result)
}
fn fold_all(events: &[Event]) -> Vec<pb::run_result::State> {
    events.iter().filter_map(|e| match crate::turn::event_kind(e) {
        Some(payload::Kind::RunComplete(r)) =>
            Some(pb::run_result::State::Complete(r)),
        Some(payload::Kind::RunCancelled(r)) =>
            Some(pb::run_result::State::Cancelled(r)),
        Some(payload::Kind::RunFailed(r)) =>
            Some(pb::run_result::State::Failed(r)),
        _ => None,
    }).collect()
}
"#;
    let bad = violations_in("src/turn/run_lifecycle.rs", source, false);
    assert!(bad.is_empty(), "{bad:?}");
    // Outside the narrow allowance, a closing build is still flagged.
    let loose = "fn f() { let _ = pb::run_result::State::Complete(g(pb::RunComplete::default())); }";
    let bad = violations_in("src/turn/run_lifecycle.rs", loose, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
}

#[test]
fn a_tests_file_declared_with_a_plain_mod_is_not_exempt() {
    // The file's NAME says "tests" but its parent declares it with a plain
    // `mod`, so it is ordinary code — its builds are flagged.
    let source = "fn f() { let _ = pb::RunFailed::default(); }";
    let bad = violations_in("src/permissions_invariant_tests.rs", source, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
}

#[test]
fn a_closer_inside_a_cfg_test_module_block_is_not_flagged() {
    let source = r#"
fn ordinary() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closes() {
        let _ = crate::proto::events::run_complete(Default::default());
    }
}
"#;
    assert!(violations_in("src/turn/elsewhere.rs", source, false).is_empty());
}

#[test]
fn a_closer_in_a_cfg_all_test_block_is_not_flagged() {
    let source = r#"
#[cfg(all(test, feature = "telemetry"))]
mod tests {
    use super::*;

    #[test]
    fn closes() {
        let _ = crate::proto::events::run_failed(Default::default());
    }
}
"#;
    assert!(violations_in("src/turn/elsewhere.rs", source, false).is_empty());
}

#[test]
fn a_test_file_from_the_module_walk_is_not_flagged() {
    let source = "fn f() { let _ = crate::proto::events::run_complete(Default::default()); }";
    assert!(violations_in("crates/gait-state/src/session/log/tests.rs", source, true).is_empty());
}

#[test]
fn a_macro_body_that_hides_a_build_is_flagged() {
    // An unparseable macro body whose tokens mention a closing name fails
    // closed.
    let opaque = "opaque!(pb::RunComplete::default());";
    let bad = violations_in("src/turn/elsewhere.rs", opaque, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
    // A parseable macro body is scanned as expressions.
    let vec_build = "let v = vec![pb::RunCancelled::default()];";
    let bad = violations_in("src/turn/elsewhere.rs", vec_build, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
    let matches_reader = "assert!(matches!(kind, Some(payload::Kind::RunComplete(_))));";
    assert!(
        violations_in("src/turn/elsewhere.rs", matches_reader, false).is_empty(),
        "a matches! pattern is a reader"
    );
}

#[test]
fn a_second_closer_in_an_ordinary_function_is_flagged() {
    let source = r#"
fn close_run(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.log.append_body(
        crate::proto::events::run_complete(pb::RunComplete { ..Default::default() }),
        scope,
    )?;
    Ok(())
}
fn elsewhere(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.log.append_body(
        crate::proto::events::run_cancelled(pb::RunCancelled { ..Default::default() }),
        scope,
    )?;
    Ok(())
}
"#;
    let bad = violations_in("src/turn/elsewhere.rs", source, false);
    // A `close_run` in another file is NOT an allowed place: both builds are
    // flagged — in particular the second closer.
    assert_eq!(bad.len(), 2, "{bad:?}");
    assert!(bad.iter().any(|v| v.contains("elsewhere.rs:11")), "{bad:?}");
    // Under the run_machine.rs label, the top-level `close_run` body itself
    // is allowed — only the second closer is flagged.
    let ok = violations_in("src/turn/run_machine.rs", source, false);
    assert_eq!(ok.len(), 1, "{ok:?}");
    assert!(ok[0].contains("run_machine.rs:11"), "{ok:?}");
}

#[test]
fn a_second_run_failed_call_in_run_machine_outside_close_run_is_flagged() {
    let source = r#"
pub(crate) fn close_run(ctx: &CloseRunCtx<'_>, command: CloseRun) -> anyhow::Result<()> {
    ctx.log.append_body(
        crate::proto::events::run_failed(run_failed_event(
            Default::default(), &failed,
        )),
        scope,
    )?;
    Ok(())
}

fn run_failed_event(final_state: pb::RunEndState, failed: &pb::TurnFailed) -> pb::RunFailed {
    pb::RunFailed {
        final_state: Some(final_state),
        message: Some(failed.message.clone()),
    }
}

pub(crate) fn sneaky(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.log.append_body(
        crate::proto::events::run_failed(run_failed_event(
            Default::default(), &failed,
        )),
        scope,
    )?;
    Ok(())
}
"#;
    let bad = violations_in("src/turn/run_machine.rs", source, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert_eq!(
        bad[0],
        "src/turn/run_machine.rs:21: run-closing `run_failed` built outside `close_run`"
    );
}

#[test]
fn a_nested_build_inside_a_run_result_state_value_is_flagged() {
    // The RunResult allowance exempts only the DIRECT argument node; a
    // closing build nested inside it is still flagged.
    let nested_ctor =
        "fn f() { let _ = pb::run_result::State::Complete(run_complete(g(pb::RunFailed { }))); }";
    let bad = violations_in("src/turn/run_lifecycle.rs", nested_ctor, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
    let nested_field =
        "fn f() { let _ = pb::run_result::State::Cancelled(pb::RunComplete { x: pb::RunFailed::default() }); }";
    let bad = violations_in("src/turn/run_lifecycle.rs", nested_field, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
}

#[test]
fn a_closing_build_in_a_matches_guard_is_flagged() {
    // The guard of a matches! arm is scanned, not discarded.
    let source = "fn f(kind: Option<pb::payload::Kind>) { assert!(matches!(kind, Some(_) if flag_set == pb::RunComplete::default())); }";
    let bad = violations_in("src/turn/elsewhere.rs", source, false);
    assert_eq!(bad.len(), 1, "{bad:?}");
}

#[test]
fn an_impl_method_returning_close_run_is_flagged() {
    let source = r#"
impl Builder {
    fn close(&self) -> CloseRun { CloseRun { } }
}
"#;
    let bad = violations_in("src/turn/elsewhere.rs", source, false);
    assert!(
        bad.iter().any(|v| v.contains("fn returns `CloseRun`")),
        "{bad:?}"
    );
}

#[test]
fn a_cfg_all_test_item_is_recognised_as_test() {
    // `cfg(all(test, ..))` items and mods are test code — the callee is the
    // one-segment path `all` with `test` as an ARGUMENT.
    let source = r#"
#[cfg(all(test, feature = "x"))]
fn helper() { let _ = pb::RunFailed::default(); }

#[cfg(all(feature = "x", test))]
mod m {
    fn g() { let _ = crate::proto::events::run_complete(Default::default()); }
}

#[cfg(not(all(test, feature = "x")))]
fn not_test() { let _ = pb::RunFailed::default(); }
"#;
    let bad = violations_in("src/turn/elsewhere.rs", source, false);
    // Only the `not(...)` item is non-test code and flagged.
    assert_eq!(bad.len(), 1, "{bad:?}");
    // …and it is the `not_test` item (line 11), not the cfg(all(test, ..))
    // items above.
    assert!(bad[0].contains("elsewhere.rs:11"), "{bad:?}");
}

#[test]
fn the_module_walk_classifies_plain_mod_tests_files_as_non_test() {
    // `classify_from`/`walk_roots` decide test code, not file names: a plain
    // `mod foo_tests;` is NON-test, `#[cfg(test)] mod bar;` is test, a
    // `#[path]` child of a cfg(test) module is test, a cfg(test) mod inside
    // a named-module file is test transitively, and an unreached file
    // defaults to non-test.
    let dir = std::env::temp_dir().join(format!(
        "gait-close-guard-walk-{}",
        std::process::id()
    ));
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("lib.rs"), "mod foo_tests;\n#[cfg(test)] mod bar;\nmod host;\n").unwrap();
    fs::write(src.join("foo_tests.rs"), "").unwrap();
    fs::write(src.join("bar.rs"), "").unwrap();
    fs::write(src.join("unreached.rs"), "").unwrap();
    // `host.rs` declares a cfg(test) submodule AND a plain submodule;
    // children of a named-module file live under `host/`.
    fs::create_dir_all(src.join("host")).unwrap();
    fs::write(
        src.join("host.rs"),
        "#[cfg(test)] mod inner;\nmod plain;\n",
    )
    .unwrap();
    fs::write(src.join("host").join("inner.rs"), "").unwrap();
    fs::write(src.join("host").join("plain.rs"), "").unwrap();

    let mut classified = HashMap::new();
    classify_from(&src.join("lib.rs"), false, &mut classified);
    let is_test = |name: &str| {
        classified
            .get(&src.join(name))
            .copied()
            .unwrap_or(false)
    };
    assert!(!is_test("foo_tests.rs"), "plain mod is not test");
    assert!(is_test("bar.rs"), "cfg(test) mod is test");
    assert!(is_test("host/inner.rs"), "cfg(test) inside named file is test");
    assert!(
        !is_test("host/plain.rs"),
        "plain mod inside named file is not test"
    );
    assert!(
        !classified.contains_key(&src.join("unreached.rs")),
        "unreached files are not classified (they default to non-test)"
    );
    let _ = fs::remove_dir_all(&dir);
}

