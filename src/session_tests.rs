use super::*;
use serde_json::Value;
fn key() -> Secret {
    Secret::new("synthetic-test-only-key").unwrap()
}
fn call(id: &str) -> Value {
    json!({"type":"function_call","call_id":id})
}

#[test]
fn exact_discovery_rotation_and_unsafe_newest() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path();
    let open = |selection| Session::open_in(cwd, cwd, selection);
    assert!(open(Selection::Latest).is_err());
    let first = open(Selection::New).unwrap();
    let dir = first.path().parent().unwrap();
    assert!(valid_id(first.id()));
    assert_eq!(&first.id()[12..13], "4");
    assert!(matches!(
        first.id().as_bytes()[16],
        b'8' | b'9' | b'a' | b'b'
    ));
    first.save(&Checkpoint::default(), &key()).unwrap();
    fs::File::options()
        .write(true)
        .open(first.path())
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100000))
        .unwrap();
    let mut second = open(Selection::New).unwrap();
    second
        .save(
            &Checkpoint {
                ask: true,
                ..Default::default()
            },
            &key(),
        )
        .unwrap();
    assert_eq!(open(Selection::Latest).unwrap().id(), second.id());
    assert!(
        !open(Selection::Id(first.id().into()))
            .unwrap()
            .restore()
            .unwrap()
            .ask
    );
    for id in ["../unsafe".into(), "A".repeat(32), new_id().unwrap()] {
        assert!(open(Selection::Id(id)).is_err());
    }
    let id = second.id().to_string();
    let path = second.path().to_owned();
    second.clear().unwrap();
    assert_ne!(second.id(), id);
    assert!(!path.exists());
    fs::create_dir(&path).unwrap();
    assert_eq!(discover(dir, false).unwrap().len(), 1);
    assert!(open(Selection::Latest).is_err());
    assert!(open(Selection::Id(id)).is_err());
    assert!(Session::open_in(Path::new("relative"), cwd, Selection::New).is_err());
}

#[test]
fn atomic_key_guard_and_workspace_binding() {
    let tmp = tempfile::tempdir().unwrap();
    let session = Session::open_in(tmp.path(), tmp.path(), Selection::New).unwrap();
    let mut state = Checkpoint {
        usage: Usage {
            input_tokens: 123,
            output_tokens: 456,
        },
        ..Default::default()
    };
    session.save(&state, &key()).unwrap();
    let original = fs::read(session.path()).unwrap();
    let text = storage::read_private(session.path()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"version":1,"cwd":session.cwd(),"ask":false,"status":"working","history":[],"workflow":null,"usage":{"input_tokens":123,"output_tokens":456}})
    );
    assert_eq!(session.restore().unwrap(), state);
    state
        .history
        .push(json!({"content":"contains synthetic-test-only-key"}));
    assert!(session.save(&state, &key()).is_err());
    assert_eq!(fs::read(session.path()).unwrap(), original);
    let mut bad: Value = serde_json::from_str(&text).unwrap();
    bad["cwd"] = json!("other");
    storage::write_private(session.path(), &bad.to_string()).unwrap();
    assert!(session.restore().is_err());
    bad["cwd"] = json!(session.cwd());
    bad["version"] = json!(2);
    storage::write_private(session.path(), &bad.to_string()).unwrap();
    assert!(session.restore().is_err());
}

#[test]
fn migrate_nested_recovery_without_repeating_or_closing_parent() {
    let tmp = tempfile::tempdir().unwrap();
    let session = Session::open_in(tmp.path(), tmp.path(), Selection::New).unwrap();
    for status in [Status::Proposed, Status::Executing] {
        let legacy = json!({"cwd":session.cwd(),"version":1,"status":status,"usage":{},"history":[call("outer")],"workflow":{"mode":"swarm","task":"inspect","call_id":"outer","steps":{"plan":{"answer":"done"},"1":{"history":[call("inner")],"denied":true}},"active":"1"}});
        storage::write_private(session.path(), &legacy.to_string()).unwrap();
        let state = session.restore().unwrap();
        assert_eq!(state.ask, status == Status::Executing);
        assert_eq!(state.history, vec![call("outer")]);
        let flow = state.workflow.unwrap();
        assert_eq!(flow.mode, Mode::Zerg);
        assert!(flow.steps["1"].denied);
        let history = flow.steps["1"].history.as_ref().unwrap();
        let expected = if status == Status::Proposed {
            "Interrupted before execution. No command ran."
        } else {
            "Interrupted. Outcome unknown. Check the workspace before proceeding."
        };
        assert_eq!(
            history[1],
            json!({"type":"function_call_output","call_id":"inner","output":expected})
        );
    }
}

#[test]
fn cook_missing_not_empty_history_falls_back() {
    let mut flow = Workflow::new(Mode::Cook, json!("measure"));
    flow.active = Some("0".into());
    flow.steps.insert("0".into(), Step::default());
    flow.history = Some(vec![call("shared")]);
    let mut state = Checkpoint {
        status: Status::Executing,
        history: vec![call("main")],
        workflow: Some(flow),
        ..Default::default()
    };
    state.recover().unwrap();
    assert_eq!(
        state.workflow.as_ref().unwrap().history.as_ref().unwrap()[1]["call_id"],
        "shared"
    );
    assert!(state.recover().is_err());
    let flow = state.workflow.as_mut().unwrap();
    flow.history = None;
    flow.steps.get_mut("0").unwrap().history = Some(vec![]);
    assert!(state.recover().is_err());
    state
        .workflow
        .as_mut()
        .unwrap()
        .steps
        .get_mut("0")
        .unwrap()
        .history = None;
    state.recover().unwrap();
    assert_eq!(state.history[1]["call_id"], "main");
}

#[test]
fn clear_rejects_redirected_parent() {
    let tmp = tempfile::tempdir().unwrap();
    let mut session = Session::open_in(tmp.path(), tmp.path(), Selection::New).unwrap();
    session.save(&Checkpoint::default(), &key()).unwrap();
    let id = session.id().to_owned();
    let path = session.path().to_owned();
    let parent = path.parent().unwrap();
    let original = tmp.path().join("original");
    fs::rename(parent, &original).unwrap();
    let target = tmp.path().join("target");
    storage::create_private_dir(&target).unwrap();
    let name = path.file_name().unwrap();
    let decoy = target.join(name);
    storage::write_private(&decoy, "decoy").unwrap();

    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(parent)
            .arg(&target)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, parent).unwrap();

    assert!(session.clear().is_err());
    assert_eq!(session.id(), id);
    assert_eq!(session.path(), path);
    assert_eq!(storage::read_private(&decoy).unwrap(), "decoy");
    assert!(original.join(name).is_file());
}

#[test]
fn clear_rotates_unsaved_but_rejects_unsafe_file() {
    let tmp = tempfile::tempdir().unwrap();
    let mut session = Session::open_in(tmp.path(), tmp.path(), Selection::New).unwrap();
    let first = session.id().to_owned();
    session.clear().unwrap();
    assert_ne!(session.id(), first);
    let id = session.id().to_owned();
    let path = session.path().to_owned();
    #[cfg(unix)]
    std::os::unix::fs::symlink(tmp.path().join("missing"), &path).unwrap();
    #[cfg(windows)]
    fs::create_dir(&path).unwrap();
    assert!(session.clear().is_err());
    assert_eq!(session.id(), id);
    assert_eq!(session.path(), path);
    assert!(path.symlink_metadata().is_ok());
}

#[cfg(windows)]
#[test]
fn clear_requires_exclusive_control_of_parent_writes_and_renames() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ADD_FILE, FILE_FLAG_BACKUP_SEMANTICS,
    };

    let tmp = tempfile::tempdir().unwrap();
    let mut session = Session::open_in(tmp.path(), tmp.path(), Selection::New).unwrap();
    session.save(&Checkpoint::default(), &key()).unwrap();
    let path = session.path().to_owned();
    for access in [DELETE, FILE_ADD_FILE] {
        let _competing = fs::OpenOptions::new()
            .access_mode(access)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path.parent().unwrap())
            .unwrap();
        assert!(session.clear().is_err());
        assert_eq!(session.path(), path);
        assert!(path.is_file());
    }
    session.clear().unwrap();
    assert!(!path.exists());
}
