//! Offline executable checks. Never use a profile credential or send a request.
use koji_code::{
    Secret, Status,
    session::{Checkpoint, Selection, Session},
};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

// The checkpoint must contain a history field. This synthetic value therefore
// also trips Session's pre-request key guard if a local command regresses.
const LOCAL_ONLY: &str = "history";
const FAKE: &str = "offline-fixture-not-a-key";
fn cli(root: &Path, args: &[&str], input: &str, key: &str, expected: i32) -> (String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_koji-code"))
        .current_dir(root)
        .env("XDG_STATE_HOME", root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("OPENAI_API_KEY", key)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stdout.contains(FAKE) && !stderr.contains(FAKE));
    assert_eq!(out.status.code(), Some(expected), "{args:?} {stderr}");
    (stdout, stderr)
}

#[test]
fn second_hatchery_exact_cost() {
    let dir = tempfile::tempdir().unwrap();
    let (out, log) = cli(
        dir.path(),
        &["demo", "--minerals", "300"],
        "",
        "invalid key",
        0,
    );
    assert!(log.contains("4/4 passed") && log.contains("Cerebrate"));
    assert_eq!(
        out.trim(),
        "Expansion secured. Two Hatcheries online. 0 minerals left."
    );
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn second_hatchery_shortfall_blocks_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let (out, log) = cli(
        dir.path(),
        &["demo", "--minerals=299"],
        "",
        "invalid key",
        0,
    );
    assert!(out.contains("Mine 1 more.") && log.contains("1/4 passed"));
    for role in ["Drone", "Overseer"] {
        assert!(!log.contains(&format!("starting · {role}")));
        assert!(out.contains(&format!("{role}: BLOCKED")));
    }
}

#[test]
fn local_commands_and_invalid_options_never_need_a_request() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (out, log) = cli(root, &["--help"], "", "invalid key", 0);
    assert!(out.contains("resume --from-file") && log.is_empty());
    let (out, log) = cli(root, &["doctor"], "", FAKE, 0);
    assert!(
        out.contains("4 (bash, agent, zerg, cook)") && out.contains("1 (bash)") && log.is_empty()
    );
    let (out, _) = cli(root, &["--no-auto", "doctor"], "", FAKE, 0);
    assert_eq!(out.matches("1 (bash)").count(), 2);
    for args in [
        &["run", "--max-turns", "0", "x"][..],
        &["--max-turns=1001", "zerg", "x"],
        &["agent", "--tier", "other", "x"],
        &["cook", "--tier", "small", "x"],
        &["demo", "--minerals", "-1"],
        &["resume", "id", "--from-file", "x"],
        &["run"],
        &["other"],
    ] {
        let (out, log) = cli(root, args, "", "invalid key", 2);
        assert!(out.is_empty() && log.contains("--help"));
    }
    for action in ["run", "agent", "zerg", "cook"] {
        let (_, log) = cli(root, &[action, "x"], "", "invalid key", 1);
        assert!(log.contains("API key"));
    }
    let (_, log) = cli(root, &["auth"], "", "invalid key", 1);
    assert!(log.contains("terminal"));
    std::fs::write(root.join("empty"), "\u{feff} \n").unwrap();
    let (_, log) = cli(
        root,
        &["resume", "--from-file", "empty"],
        "",
        "invalid key",
        1,
    );
    assert!(log.contains("Empty handoff"));
    std::fs::write(root.join("notes"), "\u{feff}finish task").unwrap();
    let (_, log) = cli(root, &["resume", "--from-file", "notes"], "", LOCAL_ONLY, 1);
    assert!(log.contains("Starting from handoff notes") && log.contains("Stopped before saving"));
}

#[test]
fn interactive_commands_are_local_and_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let (out, log) = cli(
        dir.path(),
        &["--no-auto", "--verbose", "--max-turns", "1"],
        "\u{feff}/help\r\n/tools\n/session\n/continue\n/usage\n/agent --tier bad task\n/image\n/clear\n/exit\n",
        LOCAL_ONLY,
        0,
    );
    assert!(out.is_empty());
    for text in [
        "/paste",
        "No commands",
        "No task to continue",
        "0 input",
        "Usage: /agent",
        "Clipboard",
        "checkpoint cleared",
        "Session tokens",
    ] {
        assert!(log.contains(text), "{log}");
    }
    let ids: Vec<_> = log
        .lines()
        .filter_map(|l| l.strip_prefix("Session ID: "))
        .collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[0], ids[2]);
}

#[test]
fn sessions_lists_ids_and_resume_restores_approval_without_requests() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let saved = Session::open_in(root, root, Selection::New).unwrap();
    let key = Secret::new(FAKE).unwrap();
    let mut state = Checkpoint {
        status: Status::Complete,
        ask: true,
        ..Default::default()
    };
    state
        .history
        .push(serde_json::json!({"role":"user","content":"private notes"}));
    state.usage.input_tokens = 37;
    saved.save(&state, &key).unwrap();
    let (listing, log) = cli(root, &["sessions"], "", "invalid key", 0);
    assert!(
        listing.starts_with(saved.id()) && !listing.contains("private notes") && log.is_empty()
    );
    assert_eq!(listing.split_whitespace().count(), 3);
    for args in [&["resume"][..], &["resume", saved.id(), "--max-turns=1000"]] {
        let (out, log) = cli(root, args, "\u{feff}/usage\r\n/exit\r\n", LOCAL_ONLY, 0);
        assert!(
            out.is_empty()
                && log.contains(if cfg!(windows) {
                    "ask before PowerShell"
                } else {
                    "ask before Bash"
                })
                && log.contains("37 input")
        );
        assert!(
            log.trim_end()
                .ends_with(&format!("Resume: ./koji-code resume {}", saved.id()))
        );
    }
    let (_, log) = cli(root, &["resume", "../invalid"], "", FAKE, 1);
    assert!(log.contains("Invalid session ID"));
}

// Nightwire probes a missing session over the same one-line transport before
// any model call. The executable must not leak UI output into the protocol.
#[test]
fn bridge_rejects_invalid_session_before_auth_or_execution() {
    let root = tempfile::tempdir().unwrap();
    let request = serde_json::json!({
        "prompt": "offline probe", "session": "invalid", "model": null, "effort": null,
        "images": [], "writable": true, "network": true, "windows_access": false,
        "full_host": true, "sandbox": null
    });
    let (out, err) = cli(
        root.path(),
        &["bridge"],
        &format!(
            "{request}
"
        ),
        "invalid key",
        1,
    );
    assert!(err.is_empty());
    assert_eq!(out.lines().count(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap(),
        serde_json::json!({"type":"error", "reason":"session"})
    );
    let log = std::fs::read_to_string(root.path().join(".koji-logs/errors.jsonl")).unwrap();
    let record: serde_json::Value = serde_json::from_str(log.trim()).unwrap();
    assert_eq!(record["reason"], "session");
    assert!(!log.contains("offline probe") && !log.contains("invalid key"));
    assert_eq!(root.path().read_dir().unwrap().count(), 1);
}

#[test]
fn basalt_offline_and_separate() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (out, _) = cli(root, &["--basalt", "doctor"], "", "invalid key", 0);
    assert!(out.contains("127.0.0.1:18212") && out.contains("qwen4"));
    let saved = Session::open_in(&root.join("koji-basalt"), root, Selection::New).unwrap();
    let state = Checkpoint {
        status: Status::Complete,
        ..Default::default()
    };
    saved.save_checked(&state, None).unwrap();
    let (listing, _) = cli(root, &["--basalt", "sessions"], "", "invalid key", 0);
    assert!(listing.contains(saved.id()));
    let (_, log) = cli(
        root,
        &["--basalt", "resume"],
        "/settings\n/exit\n",
        "invalid key",
        0,
    );
    assert!(
        log.contains("Local Basalt") && log.contains(&format!("--basalt resume {}", saved.id()))
    );
    let (out, _) = cli(root, &["sessions"], "", FAKE, 0);
    assert!(out.is_empty());
}
