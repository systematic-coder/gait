# Sandbox

Two things called "sandbox" in gait, doing different jobs:

- **Permissions** gate what the *agent chooses* to do. A tool call matching a `deny[]` pattern is never executed; one matching an `allow[]` pattern runs immediately; everything else is queued for the user to approve. (See [Permissions](#permissions) below.)
- **The kernel sandbox** gates what the *process is physically able* to do. Configured in `gait.jsonc`'s `sandbox` block; enforced by Seatbelt on macOS, Landlock on Linux. Independent of permissions — `--auto-approve` skips the human approval prompt, but the kernel seal still applies.

The threat model and the brain/spine/hand process layout that makes the kernel seal work are in [`gait-rs/docs/sandbox-security.md`](../gait-rs/docs/sandbox-security.md). This doc is the config reference.

## Three-layer config model

A tool call is denied for exactly one of three reasons, and whichever it is, the transcript gets a `SandboxDenied` event naming it instead of a bare "operation not permitted" from the tool:

1. **The global ceiling is closed** (`sandbox.on = false` or the dimension not granted by `readable` / `writable` / `network`).
2. **The per-tool floor is `false`** for that dimension (`sandbox.tools.<tool>.<dim>`).
3. **(For `shell` only)** no `sandbox.shell_whitelist` entry matched.

```jsonc
"sandbox": {
  "on": true,

  // Layer 1 — global ceiling: the outer bound nothing below can exceed.
  "readable": ["~/.pub-cache"],
  "writable":  ["/tmp"],
  "network": "off",             // "off" | "*" | ["host1", "host2"]
                                 // Only "*" means all-hosts; any other bare
                                 // string is a config error.

  // Layer 2 — per-tool floor: what each builtin tool gets before any
  // shell_whitelist grant. Omit a tool to keep its built-in default.
  "tools": {
    "shell":    { "reads": true, "writes": true, "network": false },
    "webfetch": { "network": true }
  },

  // Layer 3 — shell-only overrides: widen shell's floor for one exact
  // single-segment command shape. Compound commands (cd &&, |, ;) never
  // match on purpose — use the shell tool's cwd param instead of `cd &&`.
  "shell_whitelist": [
    { "pattern": "flutter test *",    "grants": ["network"] },
    { "pattern": "flutter pub get *", "grants": ["network"] }
  ]
}
```

A whitelist match never pauses the turn — it auto-grants the listed dimension and emits a `SandboxWhitelistMatch` event recording which command, which pattern, and which dimension was granted. Distinct from a human-driven `gait unlock` decision; the two paths never conflate in the log.

## `--unlock` (CLI / REPL) — granting more at runtime

A turn can pause in `awaiting-unlock` state if a tool call exceeds the granted scope. The CLI form:

```bash
gait unlock <session-id> [--scope once|session|global|agent] [--agent <name>] [--resource <entry>] --gait-dir <path> [--json]
```

`--scope` controls how broadly the grant is saved:

| Scope | Effect |
|---|---|
| `once` (default) | Logged in the session, doesn't persist beyond it. |
| `session` | Logged in the session, doesn't persist beyond it. (Same as `once` today; reserved for a future per-session target.) |
| `global` | Writes the grant into `gait.jsonc`. |
| `agent` | Writes the grant into the named agent's frontmatter (requires `--agent`). |

In the REPL, `/unlock` does the same thing with the current session pre-filled.

You can also pre-grant scope at the start of a turn with `--unlock <path>` (repeatable) on the top-level flags — those paths are added to the writable/readable list for the whole turn.

## `--sandbox` and `--no-sandbox`

Force the sandbox on or off for a single turn, overriding `gait.jsonc`'s `sandbox.on` default:

```bash
gait --sandbox    "<task>"     # force on, regardless of config
gait --no-sandbox "<task>"     # force off
```

`--sandbox-locked` is set by parent processes (subagent spawns) and forces the sandbox on in a way the child cannot override — even a child's own `--no-sandbox` is a no-op when the parent set `--sandbox-locked`.

## Linux (Landlock) limits

The Linux seal uses Landlock and has these limits:

- **Kernel.** Landlock ABI 3 or newer is required; otherwise the seal is `Unavailable` and the hand runs unsealed. Set `sandbox.require` (local config only, never taken from the brain) to fail the tool call instead.
- **Denied paths.** A directory that has a denied path beneath it gets a list-only rule (`ReadDir`): `ls` and directory walks work, and the names inside it, including the names of a denied subtree, are visible. Content stays denied: a list-only rule grants no read or write of file contents, and a denied file or directory gets no file rule. `stat` is not controlled, so a denied path is distinguishable from a missing one (only macOS hides it). Files created in an ancestor after the seal are not readable.
- **Creating files in a carved directory.** A list-only directory has no create right, so nothing new can be made directly in it: `touch` there fails with EACCES, and so does a rename, an unlink or an editor's temp-file save in it. Writing an existing sibling file that has its own file rule still works. Landlock rules apply to everything beneath a directory and cannot subtract, so this cannot be narrowed to the denied name. Example: a repo root with a name-denied file somewhere below it cannot take a new top-level file, and `~` with a denied `~/.ssh` cannot take a new `~/.gitconfig.lock`.
- **Name denies (globs).** On Linux, a pre-seal walk of the granted trees turns each deny glob into exact paths, which Landlock then denies, so `shell` is covered as well as the `read`, `write` and `apply_patch` tools (checked before any disk I/O). Details:
  - Supported shapes: a leading `**/` (any depth), a trailing `/**`, `*` and `?` inside a segment, and an anchored path that starts with a literal prefix (such as `~/.ssh/**`), which is expanded segment by segment without a tree walk. A glob with no literal leading path (such as `*/name`) emits no rule and is reported as unsupported.
  - Walk roots: the granted readable and writable roots (the codebase and the gait dir), never `$HOME` unless it is granted. With `read_all` (a bare `/` grant), a `**/name` under `$HOME` is not denied by name, because `$HOME` is not a walk root; an anchored `~/...` glob still is.
  - Skipped directories: `.git`, `target` and `node_modules` are not walked, so a name-deny match inside them is not collected.
  - Unlistable directory: a directory the walk cannot list is denied whole, and the warning `gait.sandbox.name_deny_dir_unlistable` names it. A directory that contains a granted root instead fails the call with `gait.sandbox.name_deny_unlistable_root`.
  - Walk cap: a walk of one root that reaches 5,000,000 entries or 30 seconds fails the call with `gait.sandbox.name_deny_walk_capped`. Both errors are raised before the command runs; the call never runs unsealed.
  - Timing: the walk runs before the seal, so a secret created during one shell call is read in that call and denied from the next call on.
  - Hard links: Landlock keys on the inode. A hard link made before the seal is an ordinary file in the granted tree, so the same inode is readable under every name, including the denied one. A hard link created inside a sealed call is refused (`ln` fails). Pinned by `a_hard_link_made_before_the_call_exposes_the_denied_inode_under_all_its_names`.
  - Symlinks: the walk never follows a symlink. A symlink whose own name matches a deny is denied by name; a symlink to a denied file is not usable to reach it, because the kernel resolves the real inode.
  - Case: matching is case-sensitive.
  - macOS: the Seatbelt profile emits regex `deny` rules that are checked at open time; the listing model above is Linux-only.
- **Network.** TCP only, by port (ABI 4+). `Hosts` allows ports 80 and 443 with no host filtering. UDP is not covered.
- **`no_new_privs`.** Sealing sets it, so setuid helpers (such as `sudo`) stop working inside the sandbox.
- **Ordering.** The hand seals before starting telemetry, so exporter threads are confined too; the seal must happen before any other thread exists.

## Permissions

Permissions are orthogonal to the sandbox — they gate tool calls before the kernel ever sees them, based on the `<tool>:<cmd>` pattern. Three tiers:

| Tier | How set | Effect |
|---|---|---|
| **Deny** | `deny[]` in `gait.jsonc` or agent frontmatter | Always blocked — never prompted. Emits a `PermissionDenied` event. |
| **Allow** | `allow[]` in `gait.jsonc` or agent frontmatter | Runs immediately without prompting. |
| **Ask** | Everything else | Queued and presented to the user (or auto-approved with `--auto-approve`). |

Patterns are matched against `<tool>:<cmd>` — e.g. `shell:rm *`, `shell:git push *`, `read:/etc/*`. The pattern is anchored at the prefix; `shell:rm *` matches `rm anything`.

## Approving or denying a pending request from outside the session

The REPL prompts inline; the CLI form for non-interactive / scripted use:

```bash
gait allow <id> [--pattern <pat>] [--scope <once|agent|global|session>] [--agent <name>] --gait-dir <path> [--json]
gait deny  <id> --gait-dir <path> [--json]
```

`gait ps --gait-dir <path> --json` gives you the session id and live state of every mounted session, so a script can poll, see which are `awaiting-permission`, and reply to them.

## Extending gait

Four ways to add capability without changing gait's source:

| Mechanism | What it adds | Where it lives | Managed with |
|---|---|---|---|
| **MCP servers** | New tools, proxied from an external MCP server. | `<gait-dir>/mcp/<name>.json` | `gait register/enable/disable/unregister mcp` |
| **Skills** | Prompt fragments appended to the system prompt. | `<gait-dir>/skills/<name>/SKILL.md` (frontmatter: `name`, `description`; body = markdown injected verbatim) | Auto-loaded from disk. The `gait register skill` / inline `gait.jsonc` `skills` array path still works but is deprecated. |
| **Hooks** | Shell-command side effects at fixed points in the turn loop. | `hooks` array in `gait.jsonc` or agent frontmatter | See [docs/hooks.md](hooks.md). |
| **WASM plugins** | Scaffolding only — manifest is loaded, but there is no execution path yet. | `<gait-dir>/plugins/<name>/PLUGIN.md` | `gait register/enable/disable/unregister plugin` writes the manifest. An enabled plugin currently has no runtime effect. |

For deeper custom logic than a hook or skill can express, `spawn_agent` (a builtin tool) lets a running turn delegate work to a whole new gait session with its own agent/model/tool config. See [docs/workflows.md](workflows.md) for the higher-level orchestration layer on top of that.
