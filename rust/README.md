# Compatibility builds and rollback

The Cargo package, sources and tests moved to the [repository root](../README.md). Run `cargo build --release --locked` there for the default CLI in `target/release`.

Nightwire uses `C:\Projects\koji-code\rust\target\release\koji-code.exe bridge`. To build at this existing path, run the same command **from this `rust/` directory**. Its local `.cargo/config.toml` selects this output directory, but the source and lockfile are the same. Do not replace the binary during an active turn. This directory contains no second implementation. Updating or restarting a running Nightwire deployment is a separate operation.

The bridge serves one turn over JSON Lines. The trusted local supervisor supplies policy and image paths, responds to approval events and receives a final result or a sanitized error. For [live text steering](../docs/design.md#nightwire-live-follow-ups), the supervisor must wait for the `steering` capability and track `steered` acknowledgements. Older supervisors still queue follow-ups. To receive [safe progress and tool records](../docs/design.md#nightwire-activity-and-transcript-records), set both `KOJI_NIGHTWIRE_EVENTS=1` and `KOJI_NIGHTWIRE_ACTIVITY=1` and check `started.activity`. Do not expose this protocol directly to untrusted clients. Sandbox tests check command construction with a stand-in program, not OS enforcement.

## Sessions

The native CLI retains v1 checkpoints, workspace hashes, session IDs and credential locations. Windows uses current-user DPAPI; Linux uses private plaintext files. Do not run multiple writers against the same session. For a disposable trial, use an absolute `XDG_STATE_HOME`; it does not change the credential location. A pending task may issue API requests immediately on resume.

## Python fallback

The final Python reference is tagged `python-reference` (`01b0d01`). Use `git worktree add --detach ../koji-python python-reference` to inspect it or run its Python 3.11+ CLI without changing this checkout. Back up important sessions first. Run the old launcher by absolute path from the original workspace to retain the workspace hash. The reference does not implement Rust chat settings. It is not required to build, install or run Koji.

Set `KOJI_NIGHTWIRE_EVENTS=1` on the bridge child to include model and effort on `started`, receive rolling `preview` text when workspace streaming is enabled, and receive `timing` events for completed API and shell calls. Durations use milliseconds. API events also carry input tokens and bytes removed from replay. Only `result` delivers the final answer. Older clients can omit the variable.
