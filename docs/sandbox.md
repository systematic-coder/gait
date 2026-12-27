# Sandbox

Two things called "sandbox" in gait, doing different jobs:

- **Permissions** gate what the *agent chooses* to do. A tool call matching a `deny[]` pattern is never executed; one matching an `allow[]` pattern runs immediately; everything else is queued for the user to approve. (See [Permissions](#permissions) below.)
- **The kernel sandbox** gates what the *process is physically able* to do. Configured in `gait.jsonc`'s `sandbox` block; enforced by Seatbelt on macOS, Landlock on Linux. Independent of permissions — `--auto-approve` skips the human approval prompt, but the kernel seal still applies.

The threat model and the brain/spine/hand process layout that makes the kernel seal work are in [`gait-rs/docs/sandbox-security.md`](../gait-rs/docs/sandbox-security.md). This doc is the config reference.

## Three-layer config model

A call blocked by one of gait's own deny rules or file-tool scope checks gets a `SandboxDenied` event naming the cause. A failed sealed `shell` command gets no cause, no hint and no unlock pause. When it exits non-zero, gait appends to its output the limits it ran under (can write, can read, network, local ports) and says it cannot tell whether the sandbox was the cause. The three layers below are the config that decides what a sealed call may do:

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

  // Layer 3 — shell-only overrides: widen shell's floor for one simple
  // command. A grant never covers a second command: pipes, `;`, `&&`, `&`,
  // newlines, $(..), backticks, <(..), >(..), a leading VAR=x, a redirect to
  // or from a file, and text that does not lex all run without it (`2>&1` and
  // `>/dev/null` are fine). Use the shell tool's cwd param instead of `cd &&`.
  "shell_whitelist": [
    { "pattern": "flutter test *",    "grants": ["network"] },
    { "pattern": "flutter pub get *", "grants": ["network"] }
  ]
}
```

A whitelist match never pauses the turn — it auto-grants the listed dimension and emits a `SandboxWhitelistMatch` event recording which command, which pattern, and which dimension was granted. Distinct from a human-driven `gait unlock` decision; the two paths never conflate in the log.

## Unlock (CLI / REPL) — granting more at runtime

`--unlock <path>` (repeatable, top-level flag) pre-grants sandbox access for one task run: the path (absolute, `~/...` or `$CODEBASE/...`) is readable and writable in that run only. Deny rules still win. The grant is not kept after a pause is resumed, and `--unlock` is refused with `-i` and `-e`.

A turn can also pause in `awaiting-unlock` state when a file tool (`read`, `write`, `apply_patch` and friends) targets a path outside the sandbox scope; that pause carries a `SandboxUnlock` event. A failed sealed `shell` command does not pause. The CLI form:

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
- **Denied paths.** A directory that has a denied path beneath it gets a list-only rule (`ReadDir`): the `ls` and `glob` tools and shell directory listings work, and the names inside it, including the names of a denied subtree, are visible. Content stays denied: a list-only rule grants no read or write of file contents, and a denied file or directory gets no file rule. `stat` is not controlled, so a denied path is distinguishable from a missing one (only macOS hides it). Files created in an ancestor after the seal are not readable.
- **Deny paths.** A deny entry is an exact file or directory path; a denied directory covers everything under it. The config refuses wildcards, so there is no glob expansion. Denies are enforced at the kernel level (Landlock carves the denied paths out of the grants before the seal), so `shell` is covered as well as the `read`, `write` and `apply_patch` tools (checked before any disk I/O). Details:
  - Missing denies: a deny path that does not exist still takes effect — every existing ancestor of it becomes list-only (see below), so a denied path cannot be created into existence. With a writable `~`, any `~/...` deny therefore makes `~` list-only.
  - Timing: the carve is computed before the seal, so a secret created during one shell call is read in that call and denied from the next call on.
  - Hard links: Landlock keys on the inode. A hard link made before the seal is an ordinary file in the granted tree, so the same inode is readable under every name, including the denied one. A hard link created inside a sealed call is refused (`ln` fails). Pinned by `a_hard_link_made_before_the_call_exposes_the_denied_inode_under_all_its_names`.
  - Symlinks: a symlink whose own path matches a deny is denied; a symlink to a denied file is not usable to reach it, because the kernel resolves the real inode.
  - `grep`: a denied file inside the search root is skipped, and the fallback engine reports how many files it skipped; a denied directory inside the search root makes the search fail, because its contents cannot be listed.
  - macOS: the Seatbelt profile emits one `deny` rule per deny path (a `subpath` rule for each exact file or directory), checked at open time; the listing model above is Linux-only.
- **Network.** TCP only, by port (ABI 4+). `Hosts` allows ports 80 and 443 with no host filtering. UDP is not covered.
- **`no_new_privs`.** Sealing sets it, so setuid helpers (such as `sudo`) stop working inside the sandbox.
- **Ordering.** The hand seals before starting telemetry, so exporter threads are confined too; the seal must happen before any other thread exists.

When a sealed `shell` command exits non-zero, its result ends with the limits it ran under (what it can write, what it can read, denied paths, network, and whether it can listen on local ports) and the note `The command failed. Gait can't tell whether the sandbox was the cause.`; detached commands, hooks and workflow command steps do not get this note. The log holds the same limits as fields of `SandboxApplied`, which `ToolResult.process.sandboxEventId` points at, and code mode scripts get them as `sandbox_limits` and `sandbox_note`; the values are what the kernel enforces, so they differ by platform.

Log format changes for readers of the log (the proto fields, not the text above):
- `ProcessResult` gained `optional string sandbox_event_id = 2`, set only on a failed sandboxed command.
- `SandboxApplied` renamed `scope_paths` to `writable_paths` (field 2) and added `readable_paths` (7), `read_all` (8), `network` (9, `SandboxNetwork`), `listen` (10, `SandboxListen`) and `deny_ancestors_list_only` (11).
- `SandboxDenied` reserved fields 4 and 5 (`matched_signature`, `hint`) and 6 and 7 (`config_key`, `config_value`). Its records come only from gait's own deny rules and file-tool scope checks.
- `sandbox.proto` reserved `shell_whitelist_patterns` (6) and `denied` (3) from the sandbox feedback message.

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

## Config-defined tools

Config-defined tools (`tools` in `gait.jsonc`) run in a sealed per-call process with `shell`'s scope and `shellWhitelist`; network only as for `shell`; only the variables a shell command gets; and `cwd: "workspace"` cannot write the gait dir. An embedder using `embed::resolve_profile` runs them in its own process.

Hooks have their own `sandbox.hooks` section — see [docs/hooks.md](hooks.md).

## Extending gait

Four ways to add capability without changing gait's source:

| Mechanism | What it adds | Where it lives | Managed with |
|---|---|---|---|
| **MCP servers** | New tools, proxied from an external MCP server. | `<gait-dir>/mcp/<name>.json` | `gait register/enable/disable/unregister mcp` |
| **Skills** | Prompt fragments appended to the system prompt. | `<gait-dir>/skills/<name>/SKILL.md` (frontmatter: `name`, `description`; body = markdown injected verbatim) | Auto-loaded from disk. The `gait register skill` / inline `gait.jsonc` `skills` array path still works but is deprecated. |
| **Hooks** | Shell-command side effects at fixed points in the turn loop. | `hooks` array in `gait.jsonc` or agent frontmatter | See [docs/hooks.md](hooks.md). |
| **WASM plugins** | Scaffolding only — manifest is loaded, but there is no execution path yet. | `<gait-dir>/plugins/<name>/PLUGIN.md` | `gait register/enable/disable/unregister plugin` writes the manifest. An enabled plugin currently has no runtime effect. |

For deeper custom logic than a hook or skill can express, `spawn_agent` (a builtin tool) lets a running turn delegate work to a whole new gait session with its own agent/model/tool config. See [docs/workflows.md](workflows.md) for the higher-level orchestration layer on top of that.
