# Delivery plan

Build the smallest complete coding loop first. Each stage has an observable exit condition. The later stages are proposals.

## 1. Prove the loop offline

On native Windows run `cargo test --locked`, `cargo test --locked --test parity -- --ignored`, `cargo build --release --locked` and `.\koji-code.cmd doctor` from PowerShell. Check Git Bash discovery, scratch paths containing spaces, timeouts, interrupted pipelines, DPAPI round trips and rejection of damaged files. Linux PTY and permission checks require a separate Linux run.

- Drive the agent with a scripted Responses client. Inspect every outbound request for the four native tools (`bash`, `agent`, `zerg`, `cook`) in main chat or just `bash` for children and `--no-auto`, the selected model and `store: false`.
- Check Astra’s 250,000-token server trigger in JSON and SSE. Replay the newest encrypted boundary after resume, preserving updates and tool pairs. Check Basalt exclusion, malformed markers, full saved transcript, stable row IDs and no invented timestamps on legacy rows.
- Check both streaming and non-streaming requests: one leading developer message, no top-level `instructions`, and unmodified history on replay.
- Test automatic execution in interactive and single-task modes. With `--ask`, check approval and refusal. Simulate an error and a final answer. Verify call IDs, replay order, usage totals and termination. Refusal must leave the workspace unchanged.
- Exercise the runner in a disposable workspace. Verify a helper survives between commands in the same run, long output stays within its return budget, a timed-out command stops, `GODEBUG` passes through unchanged only when set, and the API key is absent from the child environment.
- Run the suite without a network connection or real credentials. Keep any paid smoke test separate and opt-in.

## 2. Measure context efficiency

Use three reproducible fixtures. Locate and fix a failing test, summarize a noisy log, and make a multi-file change with a regression check. Start each run from a clean copy. Give the agent the goal and acceptance criteria while leaving its choice of commands open.

| Measure | How to check |
| --- | --- |
| Fixed overhead | Record UTF-8 bytes of instructions and tool definitions. A larger workspace must not increase this baseline. |
| Context growth | Record input tokens per request, total output tokens and returned tool bytes. Keep byte and token counts separate. |
| Task quality | Run independent checks against the resulting files and compare the answer with observed evidence. |
| Answer quality | Ask a multi-part question with citations, then change one assumption. Check each part and citation against the source. The follow-up should explain what changes without repeating unchanged findings. |
| Operator effort | Count approvals, refusals, interventions and elapsed time. |

Run the same fixtures before and after prompt changes. Keep model and task settings fixed. Include a simulated CLI login failure caused by DNS. Check whether the agent tests connectivity, verifies a workaround and avoids requesting credentials or recommending a new login without evidence. Accept context savings only when the checks still pass. Use aggregate counts for reports and keep raw transcripts private.

## 3. Verify recovery and measure replay

Use traces to identify repeated reads and expensive replay. Test selective retrieval from scratch before adding summarization. Check unlimited runs past the former 12-request cap, optional pauses, workspace isolation, usage totals and restored approval policy. List IDs offline, resume an older ID without touching the latest transcript, reject malformed or cross-workspace IDs and check ID rotation on clear. Interrupt immediately after an edit and verify that resuming does not repeat it. Require a fresh approval whenever execution is uncertain.

## 4. Check opt-in project modes

Test native Agent calls and Bash → Zerg → Cook → Bash in a single conversation. Check that Zerg shows the Overmind, Overlord, Drone, Overseer and Cerebrate roles and never dispatches a blocked worker. Check strict argument shapes, fresh worker and integration histories, rejection of legacy `koji:` commands and resumed worker isolation. Verify call IDs, bounded reports, planner and Cook context inheritance, shared limits, denial, `--no-auto`, failure returns and interrupted inner calls. Ordinary answers need no classifier request. Neither child requests nor message text may trigger delegation.

Use scripted responses to verify concurrent independent requests, exclusive edits, serial approvals, scratch separation, mixed Nano/Mini/Astra model and effort selection across turns, a single Bash schema and one integration report. Reject unknown tiers and malformed graphs before dispatch. Verify explicit Agent tier overrides, model-selected tiers and retention on resume. In opt-in live evaluations compare routing decisions, cost and task success against fixed Astra runs. Fail a verification gate, a worker request and a malformed verdict; ensure descendants are blocked and independent work finishes. Pause mid-batch and between Cook passes; restore usage, pending call IDs and approvals without repeating completed work.

For Cook, check that the final pass sees the original task, baseline and trial evidence. In opt-in live evaluation, repeat the measurement under identical conditions, verify correctness, and compare actual improvement with the requested target. For qualitative goals check every stated criterion. Do not infer speedups or model reliability from offline fixtures.

## 5. Check the terminal contract offline

Use isolated Windows console records, Linux pseudo-terminals and gated fake responses. Verify that key releases and UTF-16 pairs do not hide a queued correction, and that a stale F8 cannot approve a later command. Verify separate status and input rows, preview before completion, live editing across wrapped rows, cursor placement after resize, long drafts in short terminals, steering before approval, draft handoff, restoration after Ctrl-C and rejection of stale approval input. Check steering during Bash, delegated Cook and parallel Zerg, including budget exhaustion and checkpoint recovery. Hold a fake request open indefinitely: Enter must obtain a revised answer without releasing it, and Ctrl-G must restore the draft and allow `/continue`. Force the model deadline after Bash and check that late text and proposals never appear, the result survives, and the command runs once. Check transport shutdown and explicit recovery after a disconnect. Simulate failed and truncated SSE; partial output must never authorize an action. Compare styled and unstyled Markdown at narrow widths and verify plain redirected output. Verify the current automatic command appears on one temporary row, completed commands collapse into one summary, failures are counted and `/tools` expands details without an API call. Mock clipboard input and verify Alt-V and Ctrl-V insert markers inline without an extra command line at idle and while working, removal of image markers and multipart request data. Native clipboard integration, live API behavior and WSL terminal rendering require separate opt-in checks.

## 6. Check Nightwire offline

Run the bridge tests with the fake transport. Check the legacy frame sequence, workspace settings, explicit overrides, stream-off and preview before final output. Run the compact replay fixture and check Unicode boundaries, call IDs, recent results, delegation reports and untouched checkpoint data. Trimmed bytes measure replay payload reduction. Measure live latency separately.

For negotiated text steering, hold a simulated model request open and verify cancellation, ordered user messages, no stale tool execution and one `steered` event per ID after checkpoint success. Fail a save and check for no acknowledgement. Cross a correction with a pending approval; neither its text nor the stale reply may authorize execution. Check bridge exit while the caller still holds stdin open.

For activity, opt in separately from streaming and check that legacy output has no new frames. Verify nested lifecycle IDs, denial, errors, steering and session continuity. Compare terminal events to persisted records. Check that activity never copies raw task text, shell arguments or output and never enters model history.
