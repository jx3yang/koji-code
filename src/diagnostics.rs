//! Metadata only. Never format command, API, path or arbitrary error text.
use crate::{Error, session::Checkpoint};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    panic::Location,
    time::{SystemTime, UNIX_EPOCH},
};

fn append(mut record: Value) {
    // Keep logging independent from the checkpoint writer, even if DPAPI fails.
    let Some(home) = std::env::home_dir() else {
        return;
    };
    let dir = home.join(".koji-logs");
    let builder = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if !dir.exists() && builder.create(&dir).is_err() {
        return;
    }
    if !dir
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir() && crate::storage::private(&m))
    {
        return;
    }
    let file = dir.join("errors.jsonl");
    if let Ok(m) = file.symlink_metadata() {
        if !m.is_file() || !crate::storage::private(&m) {
            return;
        }
        if m.len() > 2 * 1024 * 1024 {
            let old = dir.join("errors.previous.jsonl");
            if fs::rename(&file, old).is_err() {
                return;
            }
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    if let Ok(mut out) = opts.open(file) {
        record["unix_ms"] = json!(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        );
        record["pid"] = json!(std::process::id());
        let _ = out.write_all(format!("{record}\n").as_bytes());
    }
}
fn describe(e: &io::Error) -> Value {
    json!({"kind":format!("{:?}",e.kind()),"os_code":e.raw_os_error(),"os_message":e.raw_os_error().map(|code|io::Error::from_raw_os_error(code).to_string())})
}
#[track_caller]
pub fn io_failure(stage: &'static str, e: &io::Error) {
    let location = Location::caller();
    let source = location.file().rsplit(['/', '\\']).next();
    append(json!({"stage":stage,"source":source,"line":location.line(),"error":describe(e)}));
}
pub fn failure(stage: &'static str, reason: &'static str) {
    append(json!({"stage":stage,"reason":reason}));
}
pub fn turn(id: &str, state: &Checkpoint, e: &Error) {
    let error = match e {
        Error::Io(err) => describe(err),
        _ => Value::Null,
    };
    append(
        json!({"stage":"turn","session":id,"state":state.status,"items":state.history.len(),"worker":state.workflow.as_ref().and_then(|w|w.active.as_ref()),"error":error}),
    );
}
#[test]
fn never_log_custom_messages() {
    assert!(
        !describe(&io::Error::other("sensitive"))
            .to_string()
            .contains("sensitive")
    );
    assert_eq!(describe(&io::Error::from_raw_os_error(5))["os_code"], 5);
}
