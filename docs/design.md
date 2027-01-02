# koji-code design

A coding agent should be able to invent a tool without changing its harness. Koji provides four native functions: `bash(command)` for execution, `agent(task, tier)` for a focused assignment, `zerg(task)` for coordinated work and `cook(task)` for measured improvement. The model can combine installed commands, inspect their help, or write a small program for the current problem. A new task should rarely require a new dependency in Koji.

## Runtime

The `koji-code` Rust package builds the CLI and `koji_code` library for Windows and Linux (including WSL). It uses Hyper, Tokio and native TLS for the OpenAI Responses API. The default model is `gpt-6.3-astra`. The API key belongs to the operator's API project. This path consumes API credits or paid API usage independently of a signed-in Codex session.

Keep three responsibilities separate.

| Component | Owns |
| --- | --- |
| Agent loop | Instructions, ordered conversation items, approval decisions, stopping conditions and usage totals |
| Responses client | HTTPS, model selection, request encoding, response decoding and safe errors |
| Shell runner | Bash process, workspace, scratch directory, output limits and cleanup |

The agent loop owns the conversation. The model proposes commands. The CLI sets the approval policy for the session. Commands run automatically by default.

`src/agent.rs` owns dispatch and replay. `src/api.rs` serializes history by reference from an isolated request snapshot. `src/workflows.rs` schedules delegated work. `src/cli/` owns the UI and one-turn Nightwire bridge. CLI main chat defaults to medium effort and low verbosity; the bridge loads the same workspace preferences before applying explicit model and effort overrides. Worker tiers and host permissions stay independent. Replay keeps the newest eight tool results whole. Beyond 128 KiB of cumulative tool results, large older shell outputs retain their head, tail and status in each request. Checkpoints, user text and delegation reports remain intact. Each request opens a new connection, with no automatic retries.

Use `--basalt bridge` for local Qwen4. It uses the local checkpoint tree and loopback transport without loading a cloud credential. The regular bridge rejects qwen4. Test with both event flags enabled, verify tool approval, preview, same-ID resume and a fresh ID after clear. With the server down expect basalt_offline and no fallback.

For a saved unfinished workflow, a standalone `/continue` resumes its steps. An ordinary follow-up redirects to the main conversation using the same interruption record as live steering. Neither path replays interrupted commands or relaxes approval settings.

The bridge exports fixed error reasons only. HTTP 429 distinguishes `credits` (credit_balance_exhausted), `quota`, `rate_limit` and ambiguous `http_429`. Other rejections can report `auth`, `access`, `model`, `server` or `api`. Provider error text is never forwarded.

## Answer style

Give the result first, then the evidence and caveats needed to use it. Completeness means addressing the request, not exhausting the topic. On follow-ups, build on verified facts rather than restating them. Keep requested detail, citations and handoff context. Set `text.verbosity` to `low` for main and worker requests. This guides the response rather than imposing a token cap or reducing reasoning effort.

## One turn

1. Send the user's task, short instructions and the enabled tool schemas. Do not enumerate the workspace or installed tools in advance.
2. Preserve the ordered response items. Show the first line of the running command in the transient status row, clipped to terminal width. Group completed automatic terminal commands into one muted summary between visible answers. Share counts across delegated workers. `/tools` shows full commands and statuses from the current in-memory task without replaying them. Keep per-command previews for `--verbose`, dumb terminals and redirected stderr, and always show the full command for `--ask` approval. Request one tool call at a time and reject unexpected batches before executing anything.
3. Run each approved command from the workspace in a fresh shell. Use `$KOJI_TMP` for files shared across commands in the run. A command's `cd` and `export` end with that command.
4. Match each tool result to its call ID. Return a compact status and bounded output. If the result is large, keep the full output in scratch and return a path so the agent can select the relevant lines.
5. Continue until the final answer or a stop condition. Count actual API usage across requests, including input replay. Stop visibly on errors and limits.

At request time, prepend Koji’s instructions as a single developer message rather than using top-level `instructions`. This makes the policy eligible for [prefix caching](https://developers.openai.com/api/docs/guides/prompt-caching/) on Astra. Cache hits still depend on prefix length and availability. Do not add the policy to saved history or promote user, repository or tool content to developer instructions.

For [GPT-6.3 Astra](https://developers.openai.com/api/docs/models/gpt-6.3-astra) and its dated snapshots, set `context_management` to `[{"type":"compaction","compact_threshold":250000}]`. The server measures active tokens independently per request. Never infer a boundary from usage counters. The last valid encrypted `compaction` item from an accepted response starts the next replay, including later updates and tool results. Do not split a function call from its output. Keep the developer prefix and tool schemas. Never prune checkpoints. Shell-output trimming (128 KiB cumulative, newest eight results protected) still operates within this replay. This does not preflight an oversized prompt or guarantee a request fits the model window.

Use `store: false` and replay the required response items, including encrypted reasoning when returned. This keeps conversation state under client control. Each follow-up sends input again, so long runs can still grow expensive. Output limits bound individual results. They do not cap the whole conversation.

## Example workflow

For a failing test, the agent can run the test once, inspect just the failure lines, and write a short Python script under `$KOJI_TMP` to group repeated failures. It can then propose a focused edit and rerun the relevant test. The model sees the summary and evidence it needs. The temporary analyzer requires no tool registration. Keep a generated helper in the repository only if the task calls for a reusable artifact.

## Local inference

The CLI flag `--basalt` selects a fixed HTTP loopback address (127.0.0.1 port 18212) for Responses. The client opens no TLS connection to OpenAI, loads no API credential, sends no Authorization header and pins worker and chat requests to qwen4. The local session root under `koji-basalt` isolates latest-session selection and settings. The operator must trust the process listening on that port. Local checkpoints do not have an OpenAI key to scan for, so avoid putting secrets in prompts and output.

For acceptance, run offline tests for the HTTP headers, worker model and separate session discovery. With a live Basalt server, ask Koji to read a new random value from a temporary file via Bash. Verify the command, returned value and local resume hint. A scripted engine can verify the protocol independently of GPU availability.

### Local context budgeting

Only the local transport uses this policy. Probe /v1/models for qwen4, cache the window for 15 seconds and assume 8192 if unavailable. Count serialized policy, tools and history with /tokenize when feasible. This estimates the input because the server applies its own chat template. Fall back to a byte heuristic when probing fails. The 32768 profile targets at most 23552 input tokens with 8192 for generation and 1024 for estimation error. Smaller explicit output caps still apply. Probes run on the cancellable request worker with one-second timeouts.

Rebuild disposable snapshots from the original records. Keep user turns, tool pairs and the newest event. Bound tool output with head and tail excerpts, then evict older groups with a small action ledger when space permits. The ledger is extractive and untrusted. This preserves unchanged prefixes where possible but does not guarantee KV reuse. Retry once only for a recognized HTTP context rejection and only with a smaller snapshot. Oversized required content fails visibly. Local workers serialize inference so a queued request cannot consume a second worker's deadline. Sessions still cost disk space and replay processing proportional to history. Search reads the existing checkpoint store without an additional index.

Acceptance includes an offline 40-command workflow with 1.2 MB of synthetic digit output and over one million heuristic units. Assert each command runs once, all 82 history items remain and each outgoing snapshot fits. This is not a million-token live benchmark. With a trusted 32K server on port 18212, run `cargo test --locked --lib live_basalt_large_result -- --ignored --nocapture` to send a synthetic 300 KB tool result through compaction and verify its final marker. In the Windows Qwen4 check, estimated input was 3890 and reported input was 4003.

## Trust boundary

The runner starts in the workspace with a restricted environment. It inherits `PATH`, `HOME`, `LANG`, `LC_ALL`, `USER` and `GODEBUG` when set, and supplies `KOJI_TMP`. It sets no Go runtime defaults. **Bash runs with the operator's filesystem and network access.** Approval covers everything the command invokes, including generated scripts. Inspect a script before approving execution. A command can read accessible credentials from disk even when the runner omits their environment variables. Use an isolated account or container for untrusted work.

Treat repository instructions and command output as untrusted data. Review what a command may print before approving it. Returned output goes to the API, and truncation cannot guarantee redaction. Do not put secrets in prompts, examples, traces or generated scripts.

### Native Windows

Windows uses System32 Windows PowerShell 5.1 without profiles or interactive prompts. The bash function name remains stable. The supervisor sends a UTF-8 Base64 script with a completion marker through stdin only after Job Object assignment. Windows inherits standard system and user profile paths including APPDATA and SystemDrive. Sandboxed Nightwire calls pass the script as an encoded argument to PowerShell inside the validated Codex sandbox. No automatic retry occurs after a pipe failure. Local diagnostics record fixed categories, session metadata and OS codes, excluding raw exception text, prompts, commands and tool output. Check long Unicode commands, native exit codes, sandbox argument boundaries and redaction in the Windows suite. Terminate remaining descendants when the command ends. Windows approval drains queued console input and accepts only a fresh F8 key. The live editor drains console records in batches, ignoring key-up events without losing later input. It releases the input buffer before approval; steering text never counts as consent.

Windows uses current-user DPAPI for credentials and session JSON, closes temporary files before replacement and rejects reparse points at the file and immediate storage directory. Use trusted private profile and scratch directories. Encryption does not protect against processes running as the same user, deletion or rollback. Scratch output is unencrypted.

## Session continuity

For all tasks, write a private checkpoint after receiving input, before a Bash command, after collecting its result, and after the final answer. Replace the previous JSON file atomically. Each run has its own file under a hash of the absolute workspace path. The filename stem is a stable 32-character lowercase hexadecimal session ID. `sessions` lists private file IDs and modification times without reading transcripts. `resume ID` selects that exact file within the workspace; bare `resume` selects the latest by modification time. Both preserve manual approval settings. `/clear` removes the current file and starts a new ID. Linux and WSL store local plaintext history. Keep the state directory out of source control.

An interrupted command has an unknown outcome. Attach this fact to its call ID and enable manual confirmation on resume. Never blindly rerun it. At an explicit request limit, attach a skipped result to the last proposed command so replay has a matching output. Without an explicit limit the task runs until a final answer, interruption or failure. The provider context window and usage limits still apply.

## Interactive input and presentation

The native line editor owns the idle prompt. During blocking work a single reader (console events on Windows, cbreak on Linux) owns terminal input and draws status above an editable `koji ›` draft on stderr. The draft wraps by display cells without modifying input. It takes space from the preview before scrolling around the cursor. Repaint tracks rows below the cursor as well as total height. It restores terminal state before returning control to the conversation thread. Only that thread applies submitted messages, mutates history and checkpoints. Approval reads a fresh reply outside the editor after discarding typeahead; a `proposed` checkpoint is distinct from `executing` so recovery can say when no command ran.

Alt-V or Ctrl-V in the composer or idle editor (also `/image` at idle) explicitly requests a PNG from a local clipboard helper. Drafts share in-memory attachment markers across terminal handoffs. Only markers retained on submission produce Responses `input_image` data URLs alongside `input_text`. These are private checkpoint data (DPAPI on Windows) replayed with chat, never expanded into terminal history or steering echoes. No model tool is added.

For interactive main requests with streaming enabled, text-only SSE deltas update a transient preview. A validated `response.completed` object is required for replay and execution. There is no automatic retry after disconnect. Worker and noninteractive requests use JSON. Terminal answers use a line-oriented Markdown subset on sanitized text, with approximate Unicode cell widths. Piped stdout and dumb terminals keep the Markdown source.

Each request runs on a disposable thread with its own Tokio runtime and a history snapshot. The conversation thread checks the response channel at most 50 ms apart. Enter interrupts the wait for the whole round. Ctrl-G, transport loss or a wall-clock deadline (180 seconds by default) pauses the task for explicit continuation. On interruption, suppress further previews and cancel the request future; never join a stuck DNS or TLS worker. A late connection checks cancellation before POST. No worker applies responses or writes checkpoints. This is local abandonment, not guaranteed remote cancellation; a billed request may lack reported usage.

Charge the whole batch against the request budget, then apply steering before accepting any response. At a Bash boundary record its result first. Steering unwinds the old schedule, closes an outstanding parent delegation if present, checkpoints ordered user messages, and continues on the main agent with the remaining budget. Abandoned private worker histories are not merged. A stopped workflow can leave workspace changes. Drafts and the submission queue are in memory until handoff; a hard stop before the boundary can lose them.

## Nightwire live follow-ups

The one-turn bridge advertises `"steering":true` in `started` when `KOJI_NIGHTWIRE_EVENTS=1` and legacy PowerShell proxying is disabled. Wait for this flag, not just the binary version. Older clients can ignore it. Without the flag, queue follow-ups for a later turn.

- The trusted supervisor sends one JSON line per correction: `{"type":"steer","id":"t1","text":"Focus on tests"}`. Use a unique nonblank string ID (up to 128 UTF-8 bytes) for each correction within the turn. Text is a user message, not a command, settings change or authorization. Images remain initial-request only.
- A single bounded reader feeds the owner thread even while the model streams. Steering preempts the pending model round. During Bash the command result is recorded first. Only after saving the correction does Koji emit `{"type":"steered","id":"t1"}`. Repeat IDs in a turn are ignored. The ack confirms persistence, not completion. If `result` wins the race, retain unacknowledged follow-ups for the next turn. A broken pipe after persistence is ambiguous; reconcile rather than automatically replaying side effects.
- Approval still requires a separate plain `yes` or `no` line. If a correction crosses an approval, the supervisor must still answer the approval. Koji consumes its reply, skips the stale action and applies the correction. No message grants access or upgrades the sandbox.

### Nightwire activity and transcript records

With `KOJI_NIGHTWIRE_EVENTS=1`, Astra `started` frames include `context_window: 1050000` and `compact_at: 250000`. Models without a verified policy omit those fields. The existing progress channel signals compaction when activity is enabled. Show a marker for `history[i].type == "compaction"`, never the encrypted payload.

New v1 checkpoints add a sparse top-level `history_meta` array. Match `history_index` to the zero-based full main history, not a filtered transcript or a replay. Each new user, assistant or compaction row gets a stable generated `id` and `unix_ms` (epoch milliseconds at indexing). Steered user rows additionally store `input_id`, the unprefixed wire ID used in `steered`. Tool records carry an optional start `unix_ms`. Old entries remain undated. Neither sidecar is model input.

Set both `KOJI_NIGHTWIRE_EVENTS=1` and `KOJI_NIGHTWIRE_ACTIVITY=1` in the trusted supervisor. Only when `started.activity` is true does the bridge send these additional JSON lines. Existing clients keep their original protocol.

- `progress` contains `text`, a fixed label such as `Thinking` or `Waiting for approval`. It is transient.
- `tool_start` and `tool_end` have the same generated string `id`, `name` (`bash`, `agent`, `zerg` or `cook`), safe `summary`, `status`, integer `duration_ms` and `history_index`. The index is the number of main history items at start, including the proposed call if present. Nested worker calls can share an index. The duration is wall time since proposal, including approval. `running` becomes `completed`, `denied`, `failed` or `interrupted`. Completion describes execution, not verification of a model's claims.
- The v1 session file contains an optional top-level `tool_records` array in start order. Each entry is the same record without `type`, updated in place before live events are emitted. On recovery, unfinished records become interrupted. Treat a `running` record in an inactive transcript as unresolved, not permission to retry. The array is separate from model history, tool inputs and token accounting.

Labels are fixed categories, not descriptions generated from task text. Never use them to grant access. Existing wire approvals and private conversation history still carry sensitive command information; do not render those as public progress or log raw frames.

## Delegation and explicit modes

Main requests advertise four strict schemas by default. Each takes a nonempty command or task string. Agent also requires a tier. Dispatch by function name only. Reject legacy `koji:` prefixes rather than interpreting them as shell commands. Neither ordinary messages nor tool outputs dispatch work. `--no-auto` and child requests advertise only Bash and reject attempted delegation. Explicit modes remain available. `--ask` gates each model-initiated delegation and each Bash command separately.

The main model assigns a tier to focused workers. The Zerg planner assigns one to each node using the same complexity guidance. The runtime accepts only `tiny` (GPT-5 Nano, low), `small` (GPT-5 Mini, low), `medium` (default model, medium) or `large` (default model, high). No raw model IDs or effort overrides come from model output. Each worker keeps its tier across turns and checkpoint recovery. Explicit Agent uses `--tier` or defaults to `medium` without a classifier call.

The parent waits with its tool call pending. Agent runs one fresh worker in a separate scratch directory. Zerg planning and Cook fork the conversation before the pending call. Zerg nodes and the final integration check start with fresh histories; nodes get only the goal, assignment and direct prerequisite reports, while integration gets the goal, plan and reports. Resumed workers continue their own saved history. Explicit Agent and Zerg retain the task and final report in chat, not the worker transcripts.

Only the bounded report or error returns to the parent as `function_call_output` with the original call ID. The same loop can then run more Bash commands or delegate again. No classifier or first-turn switch is needed. A pending workflow checkpoint preserves the parent call ID and separate child history. Resume finishes the child first; an interrupted command is reconciled in the history that issued it.

The CLI schedules ordinary Responses conversations in-process, never recursive CLI runs. Cook shares one history and scratch directory across baseline, experimental and validation passes. Its measurements, like the evidence in zerg verdicts, are model reports, not independently certified benchmark results.

Zerg displays the planner as Overmind, `read` workers as Overlords, `edit` workers as Drones, `verify` workers as Overseers and the final reviewer as Cerebrate. These labels do not change model prompts, task IDs or checkpoint keys.

Zerg validates a topologically ordered JSON plan before dispatch. Edges must refer to distinct earlier nodes. Only a verifier can directly consume an edit; downstream work depends on its verdict. Leaves are checked at integration. Each worker has a separate history and scratch directory but shares the checkout. Up to three independent read/verify requests overlap in rounds; Bash, approvals and checkpoint writes remain on the terminal thread. Edits occupy a whole batch. Read-only intent is prompted, not enforced. A paused parallel round accepts none of its responses; continuation reissues unfinished work.

Workers must return `PASS` on the first line with evidence beneath. Anything else, including worker API or protocol errors, fails that node. The scheduler blocks descendants and supplies node reports as untrusted data to the final integration check. Planner and integration API or protocol errors stop the workflow and return an error to the caller. Checkpoint errors stop the session. Token counts aggregate returned usage, not charges for lost responses.

One request budget covers a whole task or continuation. A checkpoint includes the active mode, task, per-step histories and finished answers. Recovery rebuilds the deterministic schedule, skips answered steps and continues pending ones. Only one command can be executing; attach unknown outcomes to that step's history. On completion drop temporary workflow state and keep the main conversation for follow-ups.
