# Koji native preview

This crate builds a native `koji-code` executable and the `koji_code` library. The repository root launchers still run the Python reference. Use the explicit binary path below to try Rust. Neither the CLI nor its agent loop calls Python. Individual Bash tasks may still need tools such as Python installed in the workspace.

## Build and run

From `rust/`, use a current stable Rust toolchain with Cargo. On Windows use the MSVC toolchain, Visual Studio C++ build tools, Windows SDK and Git for Windows. On Linux, install a C toolchain, `pkg-config`, OpenSSL development headers and Bash. The initial Cargo build may download locked crates.

```powershell
cargo build --release --locked
./target/release/koji-code.exe demo --minerals 300
./target/release/koji-code.exe doctor
./target/release/koji-code.exe --ask
```

On Linux the binary is `./target/release/koji-code`. Use its absolute path when working in another directory. The `demo` runs the real Zerg scheduler with scripted responses; try 299 minerals to see a failed prerequisite. `doctor` checks local configuration without contacting the API. Use `auth` if needed. Real tasks spend API credits.

**Bash is not sandboxed.** By default model calls and Bash commands are approved automatically. Use `--ask` to review proposals. Windows requires fresh F8 confirmation. Like the reference, Windows has idle editing but no live steering during a request. Use `--help` and `/help` for commands. See the [reference guide](../README.md) for tool roles and session behavior.

## Main chat settings

The native CLI sends **medium** reasoning effort and low text verbosity by default. The idle status bar shows the current preferences; progress and notices temporarily replace it. Use these commands at the idle prompt. They apply to the next main chat request without clearing history, not to delegated workers, the bridge or Python.

| Command | Values |
| --- | --- |
| `/model ID` | Model ID, e.g. `gpt-6.3-astra` |
| `/effort LEVEL` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `default` to omit effort |
| `/verbosity LEVEL` | `low`, `medium`, `high` |
| `/stream STATE` | `on` or `off` (interactive terminal only) |
| `/max-tokens N` | Output cap ≥16, including reasoning tokens; `default` removes it |
| `/service-tier TIER` | `auto`, `default`, `flex`, `priority`, or `unset` to omit the field |
| `/timeout SECONDS` | 1–86400, default 180 |

`/settings` prints all preferences. `/settings save` writes workspace defaults alongside private sessions for future native chat, run and resume invocations. `/settings reset` restores built-in defaults in memory; save again to persist the reset. Model support varies; the API validates combinations. Model and service tier changes can affect cost.

## Compatibility and rollback

- The native client uses the same developer message, cacheable prefix, low verbosity, tool schemas, tier routing and client-side replay as Python. `doctor` measures Rust's compact JSON rather than Python's spaced encoding; a smaller byte count does not imply fewer billed tokens.
- Both versions use the same workspace hash, IDs, v1 checkpoints and key locations. Windows storage uses current-user DPAPI. Linux checkpoints are private plaintext. For a disposable trial use a separate absolute `XDG_STATE_HOME`; this changes the session location, **not** the credential location. Do not run concurrent writers on one session. Back up important checkpoints before testing recovery. Use the root launcher to return to Python.
- `koji-code bridge` implements Nightwire's local one-turn JSONL exchange on stdin/stdout. The caller supplies trusted access policy, sandbox settings and image paths; do not expose it to untrusted clients. Approval events require a separate reply. The adapter preserves restrictions for child workers. Nightwire's existing Python launcher has not been replaced.

## Design and verification

`agent.rs` owns history and checkpoints. It accepts results in dispatch order and discards interrupted rounds. `api.rs` uses cancellable Tokio/Hyper requests with native TLS on disposable request threads. A request gets a fresh connection; there is no automatic retry. Only completed, validated responses can propose actions. `workflows.rs` schedules Agent, Zerg and Cook. `shell.rs` supervises process groups on Linux and Job Objects on Windows. `cli/` contains the terminal, approval UI, images, demo and bridge.

```text
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked --test parity -- --ignored
```

Only the last check needs Python 3.11+ and the reference checkout. It compares generated requests across tiers and round-trips an isolated synthetic session through both implementations. Other tests use synthetic credentials, scripted transports, local shell commands and temporary files. No paid model requests are required.

Before replacing the reference, verify both platform suites, real terminal editing and approval, clipboard capture, authenticated streaming and cancellation, and the external Nightwire integration. The offline bridge tests check sandbox argument construction with a stand-in executable, not sandbox enforcement. Live API and deployment checks are opt-in.
