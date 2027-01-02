//! cargo test --offline --test parity -- --ignored

use koji_code::{
    Mode, RequestSpec, Secret, Status, Tier, Usage,
    api::Responses,
    prompts::request_config,
    session::{Checkpoint, Selection, Session, Workflow},
};
use serde_json::{Value, json};
use std::{path::Path, process::Command};

#[test]
#[ignore = "requires the Python reference; uses current-user DPAPI on Windows"]
fn python_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // Pin the last Python implementation, not a mutable branch or user's checkout.
    let archive = Command::new("git")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "archive",
            "--format=zip",
            "01b0d01f900f05235e41c12ee5774813f519a9e5",
            "koji",
        ])
        .output()
        .expect("git archive");
    assert!(
        archive.status.success(),
        "Fetch the python-reference tag before testing parity"
    );
    std::fs::write(root.join("reference.zip"), archive.stdout).unwrap();
    let state = root.join("state");
    let session = Session::open_in(&state, root, Selection::New).unwrap();
    let key = Secret::new("offline-parity-placeholder").unwrap();
    let mut checkpoint = Checkpoint {
        ask: true,
        status: Status::Paused,
        history: vec![json!({"role":"user", "content":"Synthetic task λ"})],
        usage: Usage {
            input_tokens: 17,
            output_tokens: 3,
        },
        workflow: Some(Workflow::new(Mode::Agent, json!("Synthetic worker"))),
        tool_records: vec![],
        history_meta: vec![],
    };
    session.save(&checkpoint, &key).unwrap();

    let mut python = Command::new(if cfg!(windows) { "python" } else { "python3" });
    python.env_clear().env("HOME", root);
    #[cfg(windows)]
    python.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
    #[cfg(unix)]
    python.env("PATH", std::env::var_os("PATH").unwrap());
    let output = python
        .args(["-I", "-B", "-S"])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/parity.py"))
        .arg(session.id())
        .current_dir(root)
        .env("USERPROFILE", root)
        .env("TEMP", root)
        .env("TMP", root)
        .env("XDG_STATE_HOME", state)
        .output()
        .expect("launch native Python 3");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut reference: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reference["restored"], json!(checkpoint), "Rust → Python");

    let api = Responses::new(key);
    let mut check = |name: &str, auto: bool, tier: Option<Tier>| {
        let (instructions, tools) = request_config(auto);
        let route = tier.map(Tier::route);
        let body = api
            .body(RequestSpec {
                instructions,
                tools,
                history: checkpoint.history.clone(),
                model: route.and_then(|(model, _)| model.map(String::from)),
                effort: route.map(|(_, effort)| effort),
                stream: auto,
                ..Default::default()
            })
            .unwrap();
        let mut expected = reference["requests"]
            .as_object_mut()
            .unwrap()
            .remove(name)
            .unwrap();
        // Shell policy and tool description evolved since the frozen Bash client.
        let (policy, tools) = request_config(auto);
        expected["input"][0]["content"] = policy.into();
        expected["tools"][0]["description"] = tools[0]["description"].clone();
        // Intentional difference from the frozen pre-compaction Python CLI.
        if expected["model"] == "gpt-6.3-astra" {
            expected["context_management"] =
                json!([{"type":"compaction","compact_threshold":250_000}]);
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            expected,
            "{name}"
        );
    };
    check("main", true, None);
    check("no-auto", false, None);
    for tier in [Tier::Tiny, Tier::Small, Tier::Medium, Tier::Large] {
        check(tier.as_str(), false, Some(tier));
    }
    assert_eq!(
        reference["requests"],
        json!({}),
        "untested reference routes"
    );

    // Require a changed checkpoint, not just a successful reread of our own file.
    checkpoint
        .history
        .push(json!({"role":"assistant", "content":"Python ✓"}));
    checkpoint.status = Status::Complete;
    checkpoint.workflow = None;
    assert_eq!(session.restore().unwrap(), checkpoint, "Python → Rust");
}
