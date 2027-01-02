use super::*;
use std::fs;
fn fixture() -> (tempfile::TempDir, Shell) {
    let dir = tempfile::tempdir().unwrap();
    let shell = Shell::new(dir.path(), &dir.path().join("scratch dir")).unwrap();
    (dir, shell)
}

#[test]
fn fresh_shell_restricted_environment_merged_output_and_scratch() {
    let (_dir, shell) = fixture();
    #[cfg(windows)]
    let cmd = r#"[Console]::Write("$env:KOJI_TMP|$env:CARGO_HOME$env:RUSTUP_HOME$env:BASH_ENV")
[Console]::Error.Write("failed`n")
Set-Content "$env:KOJI_TMP/helper" helper
Set-Location ..
exit 7"#;
    #[cfg(unix)]
    let cmd = r#"if read -r; then exit 88; fi
printf '%s' "$KOJI_TMP|${CARGO_HOME+leaked}${RUSTUP_HOME+leaked}${BASH_ENV+leaked}"
echo failed >&2
echo helper > "$KOJI_TMP/helper"
cd /
exit 7"#;
    let result = shell.run(cmd).unwrap();
    assert_eq!(result.exit_code, 7);
    assert!(!result.timed_out);
    assert_eq!(
        result.output,
        format!("{}|failed\n", forward(shell.scratch()))
    );
    assert!(
        !serde_json::to_value(result)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("full_output_path")
    );
    let result = shell.run(if cfg!(windows){r#"[Console]::Write("$(Get-Content "$env:KOJI_TMP/helper")`n$($PWD.Path.Replace('\','/'))`n")"#}else{r#"cat "$KOJI_TMP/helper"; pwd"#})
        .unwrap();
    assert_eq!(result.output, format!("helper\n{}\n", forward(shell.cwd())));
    assert_eq!(shell.scratch().read_dir().unwrap().count(), 1);
    let child = shell.isolated().unwrap();
    assert_ne!(child.scratch(), shell.scratch());
    assert_eq!(
        child
            .run(if cfg!(windows) {
                r#"if(Test-Path "$env:KOJI_TMP/helper"){exit 1}"#
            } else {
                r#"test ! -e "$KOJI_TMP/helper""#
            })
            .unwrap()
            .exit_code,
        0
    );
    assert!(shell.run("  koji:echo unsafe").is_err());
}

#[test]
fn oversized_binary_and_reports() {
    let (_dir, shell) = fixture();
    let shell = shell.with_limits(DEFAULT_TIMEOUT, 10).unwrap();
    let result = shell
        .run(if cfg!(windows) {
            "[Console]::Write('ABC'+('0'*100000)+'YZ')"
        } else {
            "printf 'ABC%0100000dYZ' 1"
        })
        .unwrap();
    assert_eq!(result.output, "ABC\n...\nYZ");
    let path = result.full_output_path.unwrap();
    assert_eq!(fs::read(&path).unwrap().len(), 100005);
    #[cfg(unix)]
    assert!(storage::private(&fs::metadata(path).unwrap()));
    let result = shell
        .run(if cfg!(windows) {
            "[Console]::OpenStandardOutput().Write([byte[]](65,255,66),0,3)"
        } else {
            r"printf 'A\xffB'"
        })
        .unwrap();
    assert_eq!(result.output, "AB");
    assert_eq!(
        fs::read(result.full_output_path.unwrap()).unwrap(),
        [65, 255, 66]
    );
    for limit in 1..16 {
        let runner = shell.clone().with_limits(DEFAULT_TIMEOUT, limit).unwrap();
        let text = "\u{1f680}long report\u{1f680}";
        let report = runner.report(text).unwrap();
        assert!(report.output.len() <= limit);
        assert_eq!(
            fs::read_to_string(report.full_output_path.unwrap()).unwrap(),
            text
        );
    }
}

#[test]
fn timeout_kills_pipeline() {
    let (_dir, shell) = fixture();
    let shell = shell
        .with_limits(
            Duration::from_millis(if cfg!(windows) { 5000 } else { 600 }),
            8192,
        )
        .unwrap();
    let result = shell
        .run(if cfg!(windows) {
            "[Console]::Write('started'); Start-Sleep 20"
        } else {
            "printf started; sleep 20 | cat"
        })
        .unwrap();
    assert!(result.timed_out);
    assert_eq!(result.exit_code, 124);
    assert_eq!(result.output, "started");
    assert_eq!(shell.scratch().read_dir().unwrap().count(), 0);
}

#[test]
fn interrupt_and_success_kill_descendants() {
    let (dir, shell) = fixture();
    let result = shell.run(if cfg!(windows){"Start-Process powershell.exe -WindowStyle Hidden -ArgumentList '-NoProfile -Command Start-Sleep 1; New-Item escaped'; [Console]::WriteLine('done')"}else{"(sleep 1; touch escaped) & echo done"}).unwrap();
    assert_eq!(result.output.trim_end(), "done");
    let cancel = Cancellation::new();
    let shell = shell.with_cancellation(cancel.clone());
    let ready = dir.path().join("ready");
    let stopper = thread::spawn(move || {
        for _ in 0..1000 {
            if ready.is_file() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        assert!(ready.is_file());
    });
    let result = shell.run(if cfg!(windows){"Start-Process powershell.exe -WindowStyle Hidden -ArgumentList '-NoProfile -Command Start-Sleep 1; New-Item orphan'; New-Item ready; Start-Sleep 20"}else{"(sleep 1; touch orphan) & touch ready; wait"});
    stopper.join().unwrap();
    assert!(matches!(result, Err(Error::Interrupted)));
    thread::sleep(Duration::from_millis(1200));
    assert!(!dir.path().join("orphan").exists());
    assert!(!dir.path().join("escaped").exists());
    assert_eq!(shell.scratch().read_dir().unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn signal_status() {
    let (_dir, shell) = fixture();
    assert_eq!(shell.run("kill -TERM $$").unwrap().exit_code, -15);
}

#[test]
fn shared_root_lasts_until_final_worker_drops() {
    let cwd = tempfile::tempdir().unwrap();
    let parent = Shell::temporary(cwd.path()).unwrap();
    let path = parent.scratch().to_owned();
    let child = parent.isolated().unwrap();
    drop(parent);
    assert!(child.scratch().is_dir());
    assert!(storage::private(&path.symlink_metadata().unwrap()));
    drop(child);
    assert!(!path.exists());
}
