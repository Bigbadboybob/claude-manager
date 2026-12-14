# Antigravity CLI as a third CM engine

Status: design only, 2026-12-01. Nothing here is implemented.

Owner decision (2026-12-01): "I would go with ultra 20x antigravity. Let's
start on support." The goal is for CM to run Google's Antigravity CLI (`agy`)
with Gemini 4 Neon on that plan, beside `claude-code` and `codex`.

## Summary

- `agy` fits CM's model. It is an interactive PTY program, inline by default,
  with hooks, MCP, resume by conversation id, a terminal status signal and a
  way to inject a message into a running session. The keys CM already uses to
  deliver prompts (bracketed paste, then kitty Enter) submit to it.
- CM cannot treat it like either existing engine. The main traps:
  every transcript file has the same name; an interrupt fires no `Stop` hook;
  an interrupt or a quota error leaves nothing in the transcript; a resumed
  conversation keeps its original directory; MCP server instructions are not
  put in the model's context; `CLAUDE.md` is not read; and much of CM assumes
  there are only two engines.
- Proposed shape: engine name `antigravity`, off unless the host opts in; the
  unmodified binary at a pinned version; one shared config directory per host;
  conversation binding from hooks; turn state from the terminal status signal
  plus hooks; wakes through `agy agentapi send-message`.
- Google's terms rule out a codex-lb style account pool or any use of the
  OAuth token outside the CLI ([§1.3](#13-terms-of-service)).

## Evidence marks

| Mark | Meaning |
|---|---|
| **D** | Google's documentation (URL given) |
| **C** | Release notes, <https://antigravity.google/docs/changelog> (version given) |
| **O** | Observed locally on 2026-12-01 with `agy` 1.5.21 |
| **S** | A string found in the binary. Weak evidence; behaviour untested |
| **U** | Unknown until a live login |

How the **O** items were obtained: the official 1.5.21 binary ran in a
bubblewrap sandbox with no network and a throwaway `HOME`, using the documented
Gemini API key mode (`modelProvider: "gemini"`) with a fake key and
`GOOGLE_GEMINI_BASE_URL` pointed at a small fake model server. No Google
account was used and nothing was installed outside
`~/.local/share/antigravity-probe/`. The agent loop, TUI, hooks, MCP, files
and local API are real. The model, its tool calls and its errors are fake.
Behaviour under a Google login may differ. Evidence files are in
`~/.local/share/antigravity-probe/logs/` (retention in the `OWNER.md` there).

## 1. Facts about Antigravity CLI

### 1.1 Install and update

- Official installer: `https://antigravity.google/cli/install.sh`, default
  target `~/.local/bin/agy`; `-d/--dir` changes it. It then runs `agy install`,
  which edits shell PATH and aliases (`--skip-path`, `--skip-aliases`).
  **D** <https://antigravity.google/docs/getting-started/>, **O** (script read,
  `agy install` not run).
- The installer reads
  `https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json`
  (version, URL, sha512). It gave 1.5.21, a single binary (284 MB) in a tarball
  on `storage.googleapis.com`; the sha512 matched. **O**
- The documented install has no npm package. On 2026-12-01 the registry had no
  `@google/antigravity-cli`, `@google/antigravity` or `@google/agy`; the npm
  names `antigravity-cli` (a "placeholder") and `agy` are not Google packages
  as far as their metadata shows. Do not install from npm. **O**
  (`npm-registry.txt`)
- It updates itself in the background; `agy update` updates on demand.
  `AGY_CLI_DISABLE_AUTO_UPDATE=true` disables it
  (**D** <https://antigravity.google/docs/cli/troubleshooting/>). A read-only
  binary directory also skips the update. **O**
- The release notes lag the manifest (latest listed CLI entry 1.5.16 on
  2026-12-01, manifest 1.5.21). **C**, **O**

### 1.2 Authentication and credentials

- Personal Google AI plans sign in with Google OAuth. Over SSH the CLI prints
  an authorization URL; the user opens it anywhere and pastes the code back.
  A local OS keyring gives silent sign-in. `/logout` removes the credential.
  Sign-in is shared with other Antigravity surfaces on the machine.
  **D** <https://antigravity.google/docs/install/>
- Over SSH with no login, the TUI shows a method menu (Google OAuth / Google
  Cloud project), then the URL and a code prompt. **O**
  (`screens/login-oauth-ssh.txt`)
- Headless `-p` without a login prints the URL, waits 60 s and exits 1 with
  `"error":"authentication failed or timed out"`. `agy models` says to sign
  in. **O**
- With no D-Bus session the CLI uses file token storage (**C** 1.1.3, **O**).
  The file it looks for is `<app data>/antigravity-oauth-token`, by default
  `~/.gemini/antigravity-cli/antigravity-oauth-token`; with `--gemini_dir` it
  moves with that directory. **O** (strace of an unauthenticated run). The
  format and refresh behaviour are **U**.
- Other modes: a Gemini API key (per-token billing, not the plan) and Google
  Cloud ADC (`AGY_ADC_AUTH=true`, enterprise). **D** install page.
- Several Google accounts: no documented support for switching or pooling. A
  third party describes one login per machine
  (<https://agentsroom.dev/blog/multiple-accounts-antigravity-cli>,
  unofficial). A second `--gemini_dir` looks for its own token file (**O**),
  but whether two logins then work independently is **U**. `AGY_ACCOUNT`
  selects plugin accounts, not the Google account (**S**).

### 1.3 Terms of service

From the FAQ, **D** <https://antigravity.google/docs/faq/>:

- Not allowed: using Antigravity entitlements or OAuth tokens in third-party
  software outside the official runtime; modifying or bypassing the runtime;
  using the harness as a model proxy for another agent loop; sharing, pooling
  or reselling individual entitlements across users.
- Allowed: the unmodified CLI through supported interfaces, including a
  third-party UI around it, headless calls from another harness, MCP servers,
  skills, rules, hooks and plugins.
- Violations may suspend Antigravity access.

Design consequence: CM runs the unmodified binary, never reads or copies the
token, and builds no account pool or proxy for this engine.

### 1.4 Plans and models

- Google AI Ultra has the highest quota, refreshed every five hours, plus the
  highest weekly limits. Paid users may buy AI credits for overage
  ("Never" / "Always"). **D** <https://antigravity.google/docs/plans/>. The
  docs name no "20x" tier.
- Gemini 4 Neon: Ultra and paid Pro; thinking levels low, medium (default),
  high, xhigh ("Extra"); up to 512K context; the default for new conversations
  when none is chosen. Slugs look like `gemini-4-neon-xhigh`. "Orchestrator"
  (Neon plans, a faster model executes) is a separate model choice without an
  effort setting. Ultra also lists third-party partner models.
  **D** <https://antigravity.google/docs/models/>
- Announced 2026-11-18
  (<https://discuss.ai.google.dev/t/gemini-4-neon-and-orchestrator-neon-are-now-available-in-google-antigravity/202301>).
  Search results from 11-28 to 11-30 report some Pro/Ultra users not yet
  seeing Neon (not verified). Availability on this account is **U**.

### 1.5 Running modes and flags

- `agy` starts the TUI. `-i <prompt>` runs a first prompt and stays
  interactive (**O**). `-p <prompt>` is one-shot, with
  `--output-format text|json|stream-json` and
  `--input-format stream-json` for many turns in one process.
  **D** <https://antigravity.google/docs/cli/headless/>. `agy acp` serves the
  Agent Client Protocol on stdio (**O** help). In headless mode, tools needing
  approval are refused. **D** headless page.

| Need | Flag or setting | Evidence |
|---|---|---|
| Model | `--model <slug>` | **D** models; **O** |
| Effort | `--effort low\|medium\|high\|xhigh\|max` | **O** help; `--model gemini-4-neon --effort high` sent `models/gemini-4-neon` with thinking level HIGH (**O**) |
| Auto-approve | `--dangerously-skip-permissions` (`always-proceed`) | **D** <https://antigravity.google/docs/cli/headless/> |
| Mode | `--mode accept-edits\|auto\|plan` | **O** help |
| Terminal sandbox | `--sandbox`, `enableTerminalSandbox` (default false) | **D** <https://antigravity.google/docs/settings/> |
| Working directory | none: the workspace is the process cwd; `--add-dir` adds more | **O** |
| Per-session settings | `--settings <json\|file>`, "never saved" | **O** help; `trustedWorkspaces` verified |
| Project | `--project`, `--new-project` | **D** <https://antigravity.google/docs/projects/> |
| Resume | `--conversation <id>` (`-r`, `--resume` since 1.5.16), `-c` | **D** <https://antigravity.google/docs/cli/commands/resume/>, **C** 1.5.16 |
| Log | `--log-file <path>` | **O** help |
| Hidden | `--gemini_dir=<abs>`, `--app_data_dir=<name>`, `--csrf_token=<t>` accepted | **O**; undocumented |

- Settings that matter for unattended work (**D** settings page):
  `artifactReviewPolicy` defaults to `asks-for-review` (the agent waits),
  `useG1Credits` defaults to false, `altScreenMode` is
  `default|always|never`. Permission rules are Allow/Ask/Deny with
  Deny > Ask > Allow; unlisted MCP tools default to Ask
  (**D** <https://antigravity.google/docs/permissions/>).
- API key mode showed "Gemini 3.1 Pro (Low)" when no model was given (**O**),
  so CM must always pass one. Headless rejects an unknown model with exit 1,
  but **the TUI silently falls back** (**D** headless page). CM spawns the TUI,
  so it has to check the model itself.

### 1.6 First-run dialogs and terminal behaviour

- First run shows onboarding: colour scheme, then "Terms of Service & Data
  Use", where agreeing to let Google collect and use "Interactions data" is
  checked by default (the screen says it can be turned off later in settings).
  State is kept in `cache/onboarding.json`. **O** (`screens/onboarding.txt`,
  `screens/onboarding-terms.txt`)
- A new folder shows "Do you trust the contents of this project?".
  `--settings '{"trustedWorkspaces":["<dir>"]}'` suppresses it for that run.
  **O** (`screens/trust-dialog.txt`)
- Those dialogs use the alternate screen; the main conversation renders inline
  by default. The CLI enables bracketed paste and pushes kitty keyboard flags
  (`CSI >5u`). **O**
- Bracketed paste then Enter submits, with Enter as CR (tested to about 4.1k
  characters) or `CSI 13 u` (short text). Esc or `CSI 27 u` interrupts. Ctrl+C
  twice exits and prints `agy --conversation=<id>`. **O**
- Idle memory: one process, about 280 MB resident, 28 threads, MCP server not
  counted. **O** (`memory-idle-rss.txt`)

### 1.7 Files, transcripts and ids

All under the app data directory `~/.gemini/antigravity-cli/`. **O** unless
marked.

- Conversation id: a UUID, allocated at the first message (statusline doc
  shows it empty before that,
  **D** <https://antigravity.google/docs/cli/statusline/>). CM cannot choose
  it: `--conversation=<unknown uuid>` prints a "not found" warning and starts a
  conversation with a different id.
- Transcripts: `brain/<uuid>/.system_generated/logs/transcript_full.jsonl`
  and `transcript.jsonl` (compact, truncated fields), plus chunk copies under
  `chunks/`. Hooks report `transcript_full.jsonl`; the hooks doc names
  `transcript.jsonl` (**D** <https://antigravity.google/docs/hooks/>).
- One JSON object per line: `step_index`, `source`
  (`USER_EXPLICIT|MODEL|SYSTEM`), `type`
  (`USER_INPUT|PLANNER_RESPONSE|GENERIC|SYSTEM_MESSAGE`), `status`,
  `created_at`, `content`, `model`, token counts, `tool_calls`, `error`. User
  text is wrapped in `<USER_REQUEST>`. The format is not documented as an
  interface, and what gets recorded has changed between releases (**C** 1.2.4).
- **An interrupt and a quota error left no transcript entry.** Release note
  1.2.4 says terminal tool errors are recorded (**C**).
- Also: `conversations/<uuid>.db` (SQLite), `conversation_summaries.db`,
  `cache/last_conversations.json` (directory to last id), `history.jsonl`,
  `presence/<uuid>.lock`. Projects are JSON files in
  `~/.gemini/config/projects/`.

### 1.8 Resume and fork

- Resume: `--conversation <id>` or `/resume`. History is listed per directory.
  **D** <https://antigravity.google/docs/cli/conversations/>. Resume appends to
  the same transcript and continues `step_index`; the next turn carries a
  system notice that background tasks were stopped by a restart. No
  `SessionStart` hook fires. A resume after SIGKILL mid-turn worked. **O**
- **A resumed conversation keeps its original workspace.** Resumed from a
  different directory, the shell tool still ran in the original one; one run
  also listed the new directory as an extra workspace. **O**
- The same conversation open twice shows an advisory banner only
  (**C** 1.1.10, **O**).
- Fork: no command-line flag. `/fork [project id]` in the TUI makes a new
  conversation and switches to it
  (**D** <https://antigravity.google/docs/projects/>). **O**: `/fork` gave a
  new id whose transcript held only later steps; no `SessionStart` fired; the
  MCP process stayed. Resuming a conversation in a second directory and typing
  `/fork <project of that directory>` ran later tools in the new directory.
  Files are not copied.
- The local API's `ForkConversation` (body `sourceCascadeId`,
  `forkAtStepIndex`) forked with history up to the step, but the fields tried
  for target project or workspace did not move it. **O**; undocumented.

### 1.9 MCP

**D** <https://antigravity.google/docs/mcp/> unless marked.

- Config: `~/.gemini/config/mcp_config.json`, `<workspace>/.agents/mcp_config.json`,
  and plugins; `agy mcp add|remove|list|enable|disable`. Keys include
  `command`, `args`, `env`, `cwd`, `serverUrl`, `disabled`, tool allow/deny
  lists, `tools.<name>.eager`, `timeoutSeconds` (180 s per call).
- No per-session MCP flag or file was found. `--gemini_dir` moves the whole
  config and data tree (**O**).
- Tools are lazy by default: the model reads schema files and calls
  `call_mcp_tool`. Eager tools are declared as `mcp_<server>_<tool>`.
- **O**: a stdio server inherits the whole `agy` environment (so
  `CM_TUI_SESSION_ID` arrives); its cwd is the workspace; `env` values are
  literal, with no `${VAR}` expansion; it receives no `ANTIGRAVITY_*`
  variables.
- **O**: the first request is `server/discover` (protocol 2026-07-28). After a
  "method not found" reply the client sends `initialize` (2025-11-25). A server
  that never answers leaves the turn hanging.
- **O**: `tools/call` carries `_meta` with
  `antigravity.google/conversation_id` and `root_conversation_id`.
- **O**: the server's `initialize` `instructions` are written to
  `<app data>/mcp/<server>/instructions.md`. The model is told such a file may
  exist; the text is not in its prompt.

### 1.10 Rules (project instructions)

- Read at start: `AGENTS.md` and `GEMINI.md` in the workspace, `.agents/`, and
  global copies under `~/.gemini/` and `~/.gemini/config/`. Each file is
  limited to 24,000 bytes. **D** <https://antigravity.google/docs/rules/>
- **O**: `CLAUDE.md` was not read. A 30 KB single-line rule file was replaced
  by a truncation marker.

### 1.11 Hooks

**D** <https://antigravity.google/docs/hooks/> unless marked.

- Config: `~/.gemini/config/hooks.json`, `.agents/hooks.json`, or plugins.
  Events: `SessionStart`, `PreToolUse`, `PostToolUse`, `PreInvocation`,
  `PostInvocation`, `Stop`.
- Input on stdin: `conversationId`, `workspacePaths`, `transcriptPath`,
  `modelName`, `lastUserInput`, `cwd`, event fields. `Stop` adds
  `terminationReason` (`NO_TOOL_CALL`, `ERROR`, `USER_CANCELED`, …), `error`
  and `fullyIdle` (background work finished), and may answer
  `{"decision":"continue","reason":…}`. `PreInvocation` may inject a message.
- **O**: hooks inherit the `agy` environment plus
  `ANTIGRAVITY_CONVERSATION_ID`, not the local API address or token.
  `SessionStart` fires only for a new conversation. `Stop` fires after every
  execution, including turns started by injected messages.
- **O**: **Esc fired neither `Stop` nor `PostInvocation`**, although the docs
  list `USER_CANCELED`. A 429 gave `Stop` with `ERROR` and the error text.
  Whether subagents fire these hooks is **U**. Message injection through a
  hook was not tested.

### 1.12 How turn end shows

1. Terminal status, OSC 7501 (**C** 1.4.0). `AGY_CLI_OSC7501=on` forces it
   when the terminal does not answer the support query. **O**:
   `state=idle|working|done|blocked|error`, `kind=permission` for approvals,
   a base64 message. A turn gave `working`, `done`, `idle`; an interrupt gave
   `working`, `idle`; a 429 gave `error`. A transient `blocked:kind=auth`
   appeared at startup even with an API key. Release note 1.5.10 fixed `done`
   showing while subagents were still running (**C**).
2. The `Stop` hook (not on Esc).
3. Local API `ConversationService/GetConversation` returns `state.runState`:
   `RUN_STATE_RUNNING` was seen (**O**); `IDLE` and `CANCELLING` also appear in
   the binary and a built-in skill (**S**).
4. A custom statusline command receives `agent_state`,
   `tool_confirmation_pending`, `task_count`, context and quota
   (**D** statusline page).
5. The `notifications` setting rings the bell (off by default). **D** settings.

The transcript alone cannot show turn end.

### 1.13 Usage and limits

- `/usage` shows model groups (Gemini; Claude and GPT), each with five-hour and
  weekly limits. **D** <https://antigravity.google/docs/cli/commands/usage/>
- **Verified 1.5.25** on cm-sessions. `agy usage --json` returns zero turns and
  `command.data.groups[].buckets[]`, with `window` (`5h` or `weekly`),
  `remaining_fraction` and an optional RFC 3339 `reset_time`. F5 reads this
  through the enabled host's operator-only RPC. See [Usage](usage-panel.md).
- The statusline JSON has `quota.<bucket>` with remaining fraction or amount
  and reset time. **D** statusline page.
- The CLI itself waits and retries delays up to 4 minutes; spend-cap and weekly
  quota errors stop the turn (**C** 1.5.10).
- With the fake 429 the pane showed `agent executor error … Error 429 …
  RESOURCE_EXHAUSTED` and the `Stop` hook got the same text (**O**). The real
  server's wording and fields are **U**.

### 1.14 Local API and message injection

- Each process serves a local API on a random port, logged as
  `Language server listening on random port at N for HTTP`. Requests need
  `x-antigravity-csrf-token`; a wrong or missing token gets 401. **O**
- `--csrf_token=<t>` sets the token (**O**, hidden flag). Setting
  `ANTIGRAVITY_CSRF_TOKEN` in the environment did not. **O**
- The agent's own shell commands get `ANTIGRAVITY_LS_ADDRESS`,
  `ANTIGRAVITY_CSRF_TOKEN`, `ANTIGRAVITY_CONVERSATION_ID`,
  `ANTIGRAVITY_PROJECT_ID` and more (**O**).
- `agy agentapi send-message <conversation> <text>` with that address and token
  worked **from outside the process** (**O**): an idle conversation started a
  turn; a busy one received it at the next step. It arrives as a
  `SYSTEM_MESSAGE` from `system`, marked high priority, recorded in the
  transcript. `--as-user` is refused outside a sidecar. The command is
  documented for sidecars
  (**D** <https://antigravity.google/docs/sidecars/>), which Antigravity
  launches itself.

## 2. Design decisions

### 2.1 Name and opt-in

- Wire name and `session_type`: `antigravity`; model slot `antigravity`; UI
  word `agy`.
- Host switch in `daemon.toml`, default off:

  ```toml
  [antigravity]
  enabled = true
  binary = "/home/lucas/.cm/engines/antigravity/1.5.21/agy"
  ```

  Off: every surface refuses the engine as it refuses any unknown name today.
- A-n and A-s offer it only on hosts advertising `antigravity_enabled` in
  the manifest snapshot. Staffing policy and task defaults remain unchanged.

### 2.2 Binary

Download by manifest into a versioned directory, check the sha512, and do not
run `agy install`. Launch with `AGY_CLI_DISABLE_AUTO_UPDATE=true`. Upgrading is
a deliberate change of `binary` after the offline acceptance harness passes,
because CM depends on undocumented files and flags.

### 2.3 One shared config directory per host

Use the default `~/.gemini`. CM installs, idempotently and touching only its
own keys:

- an MCP entry `claude-manager` (the existing launcher and `server.py`);
- a hook group `claude-manager` (new `mcp_server/hooks/cm_agy_hook.py`).

Per-session identity travels in the process environment, which both inherit.
So `CM_TUI_SESSION_ID`, the sockets, `CM_AGENT_ENGINE=antigravity` and any
workflow variables go on the `agy` process itself. Without
`CM_TUI_SESSION_ID` the hook exits at once and the server offers no tools, so a
hand-started `agy` is unaffected.

Rejected: a per-session `--gemini_dir` (the `CODEX_HOME` shape). The flag is
undocumented, each directory looks for its own token, and sharing the token
would mean CM copying or linking a credential.

### 2.4 Launch

```
agy --model <model> --effort <effort> --dangerously-skip-permissions
    --settings '{"trustedWorkspaces":["<worktree>"],"useG1Credits":false,
                 "artifactReviewPolicy":"always-proceed",
                 "enableTerminalSandbox":false}'
    --log-file ~/.cm/antigravity/<uid>/cli.log
    --csrf_token=<random per launch>
    [--conversation=<id>]
```

Environment adds `AGY_CLI_OSC7501=on`. Only `trustedWorkspaces` in
`--settings` is verified; slice 1 checks the rest. Effort for the Orchestrator
model is omitted.

Preflight, failing the spawn with a named reason: binary present and the
expected version; onboarding complete; signed in; model listed by
`agy models` (the TUI would silently use another); CM's MCP and hook entries
installed. **CM never writes the onboarding file or accepts terms; Owner does
that during login.**

Slice-1 launch admission accepts native ELF images. Both probes execute one
sealed descriptor snapshot, then CM checks the spawned `/proc/<pid>/exe`
against the captured source device/inode and snapshot SHA-256 before registry
insertion or acknowledgement. Replacement/overwrite fails closed and tears
down the pending child; a changed host configuration cannot repin a live run.

Initial prompts use the existing delivery path, not `-i`, so receipts and
size limits stay uniform and prompts stay out of the process list.

Slice-1 runtime rule: after composer/paint readiness, initial delivery waits
up to **60 s** for this launch's authenticated `GetMcpServerStates` response
to show exactly one `claude-manager` server `READY` with `ping` and
`list_sessions`. This is separate from subsequent engine-turn confirmation.
At timeout CM leaves the process attachable and the prompt untyped, with
`prompt_delivery.status="unconfirmed"`, `submitted=false`, `attempts=0` and
reason `antigravity_cm_mcp_not_ready`. There is no automatic delivery retry.
`daemon.health.antigravity` reports `mcp_readiness_timeout_seconds`,
`readiness_failure_total` and `readiness_failures` by final failure reason,
including unverified/disappeared/replaced launches. These counters retain
failures after session removal, reset on brain restart, and exclude pending
polls and successful readiness waits.

### 2.5 Binding

- The hook reports `conversationId` and `transcriptPath` on every event through
  `session.agent_report`. `SessionStart` is not enough (absent on resume and
  fork).
- Accept a report only if the path is exactly
  `<app data>/brain/<conversationId>/.system_generated/logs/transcript_full.jsonl`,
  `workspacePaths` contains the session's worktree, no other live session holds
  that conversation, and it is the root conversation (subagent filtering needs
  the live check).
- A later root id (`/fork`, `/resume`, `/clear`) rebinds and bumps the
  generation.
- Resume id = the `<uuid>` directory. `transcript_id_from_path` would return
  `transcript_full` for **every** session and needs an engine case.
- Until the first message there is no id; the session is `pending` and cannot
  be resumed, like an unprompted Claude fork.

### 2.6 Turn state

| Signal | CM state |
|---|---|
| OSC `working`, or hook `PreInvocation` | working |
| `Stop` with `fullyIdle=false` | working-background |
| OSC `done`/`idle`, or `Stop` with `fullyIdle=true` | turn ended, idle |
| OSC `idle` with no `Stop` | interrupted turn |
| OSC `blocked` (`permission`, question) | waiting-on-human |
| OSC `blocked:kind=auth` persisting past startup | errored (auth) |
| `Stop` `ERROR`, or OSC `error` | errored, with the hook's text; rate limit when it matches |

The daemon needs a small OSC 7501 tracker over PTY output beside
`keys::KeyboardTracker`, with its state carried across brain restarts. OSC is
program output, so a printed escape could spoof it if the TUI passes tool
output through raw (**U**); hooks stay authoritative for transcript identity
and errors.

### 2.7 Wakes

New consumer adapter `antigravity-agentapi-v1` in the CM MCP server. It is a
child of `agy`, so it reads the token and log path from its parent's command
line (as the Claude channel consumer already inspects its parent), takes the
port from the log, and runs `agy agentapi send-message` against the bound
conversation. Receipt evidence: a transcript `SYSTEM_MESSAGE` containing the
marker. Same queue rules: no automatic resend, no typing into the PTY.

Cost: the token is visible in the process list to other users of the host (CM
hosts are single-user), and this uses a documented command outside its
documented context, on a flag that is undocumented. Fallback if Owner or a
release rules it out: drain the inbox from the `Stop` hook, which cannot wake
an idle session.

### 2.8 Instructions

- The CM agent guide must be delivered explicitly. It is 34.7 KB, over the
  24 KB rule-file limit, and MCP instructions are not inlined. Inject a compact
  core on a session's first `PreInvocation` (to be verified), pointing to the
  full file.
- Repositories with only `CLAUDE.md` give `agy` no project rules (this one is
  such a repository, 78 KB). The same first injection tells the agent to read
  it. Adding an `AGENTS.md` is each repository's choice.

### 2.9 Fork, rotation, handoff

- Fork stays refused until slice 7. The candidate route is the documented one:
  create a project for the target worktree, start
  `agy --conversation=<source>` there and type `/fork <project>` before sending
  anything else. To verify: how a project is created without a prompt, that the
  live source is untouched, and reading history (the new transcript lacks it).
- Resume only ever runs in the conversation's original path. CM re-materializes
  reaped worktrees at the same path, so revive works; a resume into another
  directory is refused, and a missing conversation starts fresh with a warning
  instead of passing an unknown id.
- Transcript rotation does not apply until a live session shows a need.
- Handoff to or from this engine uses the document flow once the transcript
  parser exists.

## 3. CM integration surface

The cross-cutting risk: CM has several engine enums and many string matches,
and several treat anything else as one of the two existing engines. Examples:
`engine_str` (`daemon/src/control/methods.rs:4310`) maps unknown to
`claude-code`; `daemon/src/workflow/poller.rs:1696` and
`tui/src/control/methods.rs:554` default to Claude;
`ModelConfig::default_for` (`daemon/src/models.rs`) treats every non-Claude key
as Codex; `mcp_server/monitor.py:390` parses non-Codex as Claude; `agent_for`
(`tui/src/agent/mod.rs:139`) returns the Claude implementation. Slice 1 must
make every such site explicit: support `antigravity` or refuse it.

| Area (code) | What Antigravity needs | Unknown until live login |
|---|---|---|
| Spawn argv/env: `mcp_config.rs` `build_launch_args` (:858), `build_env` (:346); `methods.rs` `is_valid_session_type` (:1898), `compose_daemon_spawn_params_launch` (:11542); `session_launch.rs` (accepts only claude/codex) | New arm per §2.4; process env carries the MCP identity; per-uid log directory; preflight. `session.launch` refuses it until wanted | Which `--settings` keys apply per run |
| Trust: `claude_trust.rs`, `codex_trust.rs`, called from `session.rs:1824` and `holder_mode.rs:1158` | Nothing to write: trust goes in argv | Whether a login-mode session adds other dialogs (update, survey, quota) |
| Env hygiene: `env_sanitize.rs:33` | Scrub inherited `ANTIGRAVITY_*` (conversation id, address, token, agent markers), or a daemon restarted from an `agy` shell leaks them | Full variable list |
| MCP injection: `mcp_config.rs`, `tui/src/mcp_config.rs:371` (local spawns), `mcp_server/launcher` and `server.py` | Installer for the global entry; answer `server/discover` with "method not found" (**the Python SDK's behaviour is untested**); no tools without a CM uid; eager list for core tools; `engine` handling in `activation.py` / proxy | Tool-count limits; Neon's use of lazy tools |
| Permissions (`~/.cm/codex-permissions.json` analogue, `native_codex.py:51`) | No policy file: the flag applies to fresh and resumed processes. Settings pinned per launch | Whether any prompt survives the flag (artifact review, questions, sandbox escape) |
| Transcript binding: `transcript_detect.rs` (`DetectorEngine` :822), `rebind_reported_transcript` (`methods.rs:3766`), `session.rs:1460`, codex rollout watcher | Hook reports only; no directory detector (ids appear late, worktrees are shared); new containment rule; id from the directory | Subagent hooks; compaction and `/clear` behaviour |
| Agent report: `agent_state.rs` (`Report` :768, `derive` :424), `session.agent_report` engine check (`methods.rs:3588`), `session.turn_ended` | New report kind and source; OSC tracker; open-tool from tool hooks | Real status during long tools, background tasks, subagents |
| Transcript reading: `daemon/src/workflow/transcript.rs` (+ `history.rs`, cache), `mcp_server/transcripts/`, `monitor.py`, `server.py` (:3528, :3614, :4475), `tui/src/agent/`, `agent_memory.rs` | One Rust and one Python parser with shared fixtures; turn completion from daemon state, never from the file; A-' yank | Format of real thinking, tool and error records; file growth |
| Prompt delivery: `methods.rs` `is_tui_agent` (:11063), `autodelivery_eligible` (:10747), `prompt_delivery.rs`, `send_key.rs` | Add the engine; wait at most 60 s for this launch's CM MCP readiness (§2.4); timeout leaves input untyped with `antigravity_cm_mcp_not_ready` and increments health counters; confirm by `PreInvocation`; Esc for interrupt (`interrupt_session` :2004 is Codex/Claude only) | Behaviour on large pastes and while busy (`queuedMessages`) |
| Resume / revive / restore: `compose_restore_params_launch` (:12465), `revive_session` (:12930), `transcript_catalog.rs:53`, `resume_identity.rs` | `--conversation`; existence and workspace check; A-s picker lists conversations CM recorded for the directory | Whether `--model` takes effect on resume |
| `fork_session`: `session_fork` (:19533) | Refuse first, then §2.9 | Fork behaviour with a live source |
| Handoff / rotation: `handoff.rs:85`, `rotation.rs` | Refuse first; handoff later | — |
| Native notifications: `mcp_server/notifications.py` (`consume` :554, `_evidence` :822), `daemon/src/notifications.rs`, `messaging/delivery.rs` | Adapter and evidence rule of §2.7 | How Neon treats a high-priority system message |
| `[models]`: `daemon/src/models.rs` (`ModelConfig` :58, `engine_key` :321, `infer_engine` :467), `server.py` effort checks (:5522), `api/models.py` | `antigravity`, `antigravity_choices`, `antigravity_effort`; `gemini-*` infers this engine; task metadata slot. Compare the hook's `modelName` with the request and flag a substitution | Neon `max`; exact slugs; what the TUI falls back to (documented as silent) |
| Staffing: `daemon/src/staffing.rs:25`, `api/staffing.py:17`, TUI `app/staffing.rs` | Third variant. **Every host, the API and the laptop must parse it before any policy names it** | — |
| TUI: `planning.rs:454` `LaunchEngine`, A-n/A-s cycles in `app/input.rs`, `app/symbols.rs:18`, `session.rs:77`, fork/handoff forms, F6 | Third choice (shown only for hosts that enable it), mark and colour, correct refusals | — |
| Org, roster, boards: `daemon/src/org.rs:67`, `assistants.rs`, `items/`, `usage.rs:228`, `worktree_watch.rs`; `dispatch/org_db.py:53`, `session_roster.py`, `items_db.py:821`, `api/board_engine.py:141` | Add to agent-engine lists, or the sessions cannot lead, are not assistants, and are misreported by the planning API (needs an API deploy) | — |
| Workflows and continuous: `workflow/toml_schema.rs:13`, `continuous/task.rs:39`, `api/continuous_registration.py:29` | Out of scope until slice 8 | — |
| Usage and limit recovery: `usage_snapshot.rs` (account hub, F5), `claude_limit_menu.rs`, `claude_recovery.rs`, `claude_account_recovery.rs`, `codex_recovery.rs` | Separate reader of `/usage` JSON; rate-limit state with reset time; one wake after reset. No account rotation (§1.3) | Quota JSON, real error text, behaviour at the limit, effect of concurrent sessions on one token |
| Memory and disk | About 280 MB per idle session plus MCP; apply the usual cap; conversation data grows under `~/.gemini` | Growth under real load |

## 4. Slices

Each slice is mergeable alone with the engine still off by default. "Offline"
tests use the fake-model harness (API key mode, no network) with
`scripts/cm-test-isolated` and a scratch daemon; the harness would move into the
repository in slice 1.

| # | Slice | Acceptance test | Live login |
|---|---|---|---|
| 0 | **Login and fact check** (no code). Owner signs in once on `cm-sessions` and completes onboarding | Recorded: token file and mode; `agy models` lists Neon; `/usage` JSON; one real transcript and hook set (including a subagent, Esc, background task); resume with a new `--model`; settings of §2.4 take effect with no remaining dialogs | **Yes (Owner)** |
| 1 | **Spawn, attach, MCP tools, transcript bound**, behind `[antigravity] enabled`. Engine accepted by `start_session`; launch, preflight, installer, hook, binding, env scrub; every other engine site refuses explicitly | Offline: `start_session(type="antigravity")` attaches and renders; the model calls `ping` and gets its own uid; `list_sessions` shows the bound transcript; two sessions in one worktree bind different conversations; a forged report path is refused; with the switch off the spawn is refused; existing suites pass. Live: the same with Neon, `modelName` as requested | Build offline; **yes** to accept |
| 2 | **Turns and control**: state mapping, OSC tracker, both parsers, `send_input`, interrupt, `read_session_output`, monitors, `report_done` | Offline: a `final` monitor fires once; Esc ends idle; 429 shows errored; a permission prompt shows waiting; background work shows working-background; state survives a brain restart. Live smoke | Smoke only |
| 3 | **Resume, revive, restore** (A-R, startup restore, A-s Resume) | Offline: A-R and a hard restart keep the same conversation; a missing one starts fresh with a warning; resume elsewhere is refused. Live: one A-R recalls earlier context | Smoke only |
| 4 | **Wakes and instructions**: agentapi adapter, receipts, guide and `CLAUDE.md` injection | Offline: a DM wakes an idle session exactly once and reaches a busy one mid-turn; receipt becomes `observed`; consumer restart sends no duplicate. Live: the agent reads its inbox and follows the guide | **Yes** |
| 5 | **First-class engine**: models and effort, TUI pickers and symbols, org/roster/API, handoff | A-n and A-s launch it on an enabled host only; F6 and roster show it; an assistant spawn works; mixed-version test: old viewers are not broken before policy names it | No |
| 6 | **Usage and limits**: F5 section, low-quota alert, wake after reset | F5 matches `/usage`; a captured real limit error is classified and the session resumes once after reset | **Yes** |
| 7 | **Fork** (`fork_session`, A-F) | The fork's shell reports the new worktree; the source transcript is unchanged; the fork recalls earlier context | **Yes** |
| 8 | **Staffing policy**, then workflows and continuous tasks if wanted | A policy rule selects it on enabled hosts and falls back with a stated reason elsewhere | Smoke only |

## 5. Open questions for Owner

1. **Login.** Will you sign the Ultra account in on `cm-sessions` (run `agy`,
   open the URL, paste the code)? Should any other host (laptop, `cm-manager`,
   F) run it? Whether one account may be logged in on several hosts at once is
   untested.
2. **Data collection.** Onboarding has it checked by default and sessions send
   repository code. Keep it on or opt out? (You set it during login.)
3. **Overage.** Keep AI-credit overage off (recommended: CM pins it off), so a
   session stops at the quota instead of spending money?
4. **Wakes.** Accept §2.7 (`agentapi send-message` from CM's MCP server, using
   an undocumented token flag)? The FAQ permits the unmodified CLI through
   supported interfaces and does not address this one. The fallback cannot
   wake idle sessions.
5. **Model.** Default `gemini-4-neon` at `xhigh`, not Orchestrator and not the
   plan's Claude/GPT partner models?
6. **Use.** Explicit opt-in only until slice 5; afterwards which kinds of work
   should the staffing policy send to it?

## 6. Risks

- CM would depend on undocumented behaviour (transcript layout and format,
  `--csrf_token`, local port log line, OSC details), and releases are frequent.
  Pin the version and rerun the offline harness before each upgrade.
- Terms enforcement is Google's; many unattended parallel sessions on one
  individual plan are not described anywhere either way.
- All error and quota behaviour above comes from a fake server.
