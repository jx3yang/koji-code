use super::*;
use koji_code::{Preview, RequestSpec, Response, Transport, Usage};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    process::{Command, Stdio},
    sync::Mutex,
};

#[test]
fn parse_requests_and_tiers() {
    let args = |s: &str| parse(s.split_whitespace().map(str::to_string)).unwrap();
    assert_eq!(args("run test").max_turns, None);
    let opts =
        args("--ask --verbose --no-auto --max-turns=1 agent --tier small inspect --max-turns 1000");
    assert!(opts.ask && opts.verbose && opts.no_auto);
    assert_eq!(opts.max_turns, Some(1000));
    assert_eq!(
        opts.action,
        Action::Once(Task::Explicit(
            Mode::Agent,
            "inspect".into(),
            Some(Tier::Small)
        ))
    );
    assert_eq!(
        args("run -- --literal").action,
        Action::Once(Task::Chat("--literal".into()))
    );
    assert_eq!(
        args("resume --from-file=notes").action,
        Action::Handoff("notes".into())
    );
    assert_eq!(
        display("a\x1bb\r\u{202e}\n"),
        format!("{}\n", r"a\x1bb\r\u202e")
    );
}

struct Script {
    replies: Mutex<VecDeque<Value>>,
    requests: Mutex<Vec<RequestSpec>>,
}
impl Transport for Script {
    fn create(&self, request: RequestSpec, _: Cancellation, preview: Preview) -> Result<Response> {
        assert_eq!(preview.is_some(), request.stream);
        if let Some(write) = preview {
            write("speculative\x1b[2J");
        }
        self.requests.lock().unwrap().push(request);
        let item = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request");
        Ok(Response {
            output: vec![item],
            usage: Usage {
                input_tokens: 10,
                output_tokens: 2,
            },
        })
    }
}
fn answer(text: &str) -> Value {
    json!({"type":"message","content":[{"type":"output_text","text":text}]})
}
fn bash(command: &str, id: &str) -> Value {
    json!({"type":"function_call","name":"bash","call_id":id,"arguments":json!({"command":command}).to_string()})
}

fn setup(dir: &tempfile::TempDir, replies: Vec<Value>) -> (Agent, Console, Arc<Script>) {
    let root = dir.path();
    let script = Arc::new(Script {
        replies: Mutex::new(replies.into()),
        requests: Mutex::default(),
    });
    let session = Session::open_in(root, root, Selection::New).unwrap();
    let shell = Shell::temporary(root).unwrap();
    let agent = Agent::new(script.clone(), Box::new(shell), Checkpoint::default());
    let ui = Console {
        session,
        key: Some(Secret::new("fixture-synthetic").unwrap()),
        cancel: agent.cancel.clone(),
        compact: false,
        live: composer::Live::default(),
        tty: false,
        answers: false,
        interactive: false,
        commands: vec![],
        summarized: 0,
    };
    (agent, ui, script)
}

#[test]
fn request_limit_real_runner_checkpoint_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (mut agent, mut ui, _) = setup(
        &dir,
        vec![
            bash(
                if cfg!(windows) {
                    "[IO.File]::AppendAllText((Join-Path $PWD marker), \"once`n\")"
                } else {
                    "echo once >> marker"
                },
                "one",
            ),
            bash("echo twice >> marker", "two"),
        ],
    );
    agent.config.max_turns = Some(2);
    let code = converse(
        &mut agent,
        &mut ui,
        Some(Task::Chat("test".into())),
        true,
        || panic!(),
    )
    .unwrap();
    assert_eq!(code, 2);
    assert_eq!(ui.commands.len(), 1);
    assert!(ui.commands[0].status.starts_with("exit 0"));
    drop(agent);
    let (mut next, _, script) = setup(&dir, vec![answer("done")]);
    next.state = ui.session.restore().unwrap();
    assert_eq!(next.state.status, Status::Paused);
    assert_eq!(
        converse(&mut next, &mut ui, Some(Task::Continue), false, || Ok(None)).unwrap(),
        0
    );
    let calls = script.requests.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let history = &calls[0].history;
    assert_eq!(history[4]["call_id"], "two");
    assert!(
        history[4]["output"]
            .as_str()
            .unwrap()
            .contains("before execution")
    );
    let state = ui.session.restore().unwrap();
    assert_eq!(state.usage.input_tokens, 30);
    assert_eq!(state.status, Status::Complete);
    assert_eq!(
        fs::read_to_string(dir.path().join("marker")).unwrap(),
        "once\n"
    );
}

#[test]
fn multiline_and_explicit_modes_continue_on_fresh_budgets() {
    let dir = tempfile::tempdir().unwrap();
    let (mut agent, mut ui, script) = setup(
        &dir,
        vec![
            answer("ok"),
            answer("report"),
            answer("baseline"),
            answer("experiment"),
            answer("verified"),
        ],
    );
    agent.config.auto = false;
    agent.config.max_turns = Some(1);
    let mut lines = "\u{feff}/paste\nfirst\nsecond\n/end\n/agent --tier tiny inspect\n/cook improve\nignored\n/continue\n/continue\n/exit".lines();
    assert_eq!(
        converse(&mut agent, &mut ui, None, false, || Ok(lines
            .next()
            .map(str::to_owned)))
        .unwrap(),
        0
    );
    let calls = script.requests.lock().unwrap();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[0].history[0]["content"], "first\nsecond");
    assert_eq!(calls[1].history.len(), 1);
    assert_eq!(calls[1].model.as_deref(), Some("gpt-5-nano"));
    assert!(calls.iter().all(|r| r.tools.len() == 1));
    assert!(ui.session.restore().unwrap().workflow.is_none());
}

#[test]
fn pipe_cannot_approve() {
    if env::var_os("KOJI_TEST_PIPE").is_none() {
        let mut process = Command::new(env::current_exe().unwrap())
            .args(["--exact", "cli::tests::pipe_cannot_approve"])
            .env("KOJI_TEST_PIPE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        process.stdin.take().unwrap().write_all(b"yes\n").unwrap();
        assert!(process.wait().unwrap().success());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut agent, mut ui, _) = setup(&dir, vec![bash("echo ran > marker", "id")]);
    agent.state.ask = true;
    let err = agent.ask("test", &mut ui).unwrap_err();
    assert!(err.to_string().contains("interactive terminal"));
    assert!(!dir.path().join("marker").exists());
    assert_eq!(ui.session.restore().unwrap().status, Status::Proposed);
    assert!(
        ui.approve(
            &Proposal::Zerg {
                task: "inspect".into()
            },
            true
        )
        .is_err()
    );
}

#[test]
fn ordered_steering_never_exposes_image_urls_to_recall() {
    let mut e = editor::Editor::default();
    e.clipboard = images::Clipboard(|| Ok(b"fixture".to_vec()));
    e.feed(b"one\x16\rsecond\rtemp\x1b[A\x1b[A", true).unwrap();
    assert_eq!(e.text, "one [Image #1] ");
    e.feed(b"\x1b[B\x1b[B\x07", true).unwrap();
    assert_eq!(e.text, "temp");
    let steering = e.drain();
    assert!(steering.pause);
    assert_eq!(
        steering.messages[0][1]["image_url"],
        "data:image/png;base64,Zml4dHVyZQ=="
    );
    assert_eq!(steering.messages[1], "second");
    assert!(e.drain().messages.is_empty());
    assert!(!e.drain().pause);
    e.feed(b"\x1b[A", true).unwrap();
    assert_eq!(e.text, "temp");
    e.feed(b"\x1bv\x1bV", true).unwrap();
    let prompt = e.images.submit("keep [Image #3] twice [Image #3]".into());
    assert_eq!(prompt.as_array().unwrap().len(), 2);
    assert_eq!(e.images.submit("[Image #2]".into()), "[Image #2]");
    assert!(e.images.add(vec![0; 10 * 1024 * 1024 + 1]).is_err());
}

#[test]
fn split_paste_is_literal_and_cannot_cross_approval() {
    let mut s = composer::Surface::default();
    s.editor.clipboard = images::Clipboard(|| panic!("paste requested clipboard"));
    for byte in b"\x1b[200~yes\r\n\t\x1b[2J\x16\x07\x1bv\x1b[201" {
        s.editor.feed(&[*byte], true).unwrap();
        assert!(s.before_approval().is_err());
    }
    s.editor.feed(b"~", true).unwrap();
    s.before_approval().unwrap();
    assert!(s.editor.queue.messages.is_empty());
    assert!(!s.editor.queue.pause);
    assert_eq!(s.editor.text, concat!("yes\n\t", r"\x1b[2J\x16\x07\x1bv"));
}

#[test]
fn unicode_editing_history_completion_and_handoff() {
    let mut e = editor::Editor::default();
    for glyph in ["好", "e\u{301}", "👩🏾", "👩\u{200d}💻", "✈️", "🇯🇵", "1️⃣"]
    {
        for b in format!("a{glyph}\x1b[D!\x06\x7f\r").bytes() {
            e.feed(&[b], true).unwrap();
        }
        assert_eq!(e.drain().messages, vec![json!("a!")]);
    }
    e.restore(&[json!({"role":"user","content":[{"type":"input_image","image_url":"never"},{"type":"input_text","text":"caption"}]}),json!({"role":"assistant","content":"skip"})]);
    e.remember("/tools");
    e.feed(b"draft\x1b[A", false).unwrap();
    assert_eq!(e.text, "caption");
    e.feed(b"\x1b[B", false).unwrap();
    assert_eq!(e.text, "draft");
    e.clear();
    e.feed(b"\x15\x1b[A/ima\t", false).unwrap();
    assert_eq!(e.text, "/image ");
    e.feed(b"\x15/c\t", false).unwrap();
    assert!(e.notice.as_ref().unwrap().contains("/cook"));
    assert!(
        matches!(e.feed(b"\x15abc\rfirst\rnext",false).unwrap(),editor::Input::Line(s) if s=="abc")
    );
    e.feed(&[], true).unwrap();
    assert_eq!(e.drain().messages, vec![json!("first")]);
    assert_eq!(e.text, "next");
    assert!(matches!(
        e.feed(b"\x15\x04", false).unwrap(),
        editor::Input::Eof
    ));
}

#[test]
fn multipart_routes_and_json_fallback() {
    for line in [
        "caption [Image #1]",
        "/agent --tier tiny caption [Image #1]",
        "/cook caption [Image #1]",
        "/zerg caption [Image #1]",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, mut ui, script) = setup(&dir, vec![bash("unused", "a")]);
        agent.config.max_turns = Some(1);
        ui.live
            .surface
            .editor
            .images
            .add(b"fixture".to_vec())
            .unwrap();
        let mut lines = [line, "/exit"].into_iter();
        converse(&mut agent, &mut ui, None, false, || {
            Ok(lines.next().map(str::to_owned))
        })
        .unwrap();
        let requests = script.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].stream);
        let parts = &requests[0].history[0]["content"];
        assert_eq!(parts[1]["type"], "input_image", "{line}");
        assert_eq!(
            parts[0]["text"],
            if line.starts_with("/agent") {
                "caption [Image #1]"
            } else {
                line
            }
        );
    }
}

// Requires an isolated console with a queued correction, never the developer's stdin.
#[cfg(windows)]
pub(super) fn check_interactive_steering() {
    let dir = tempfile::tempdir().unwrap();
    let (mut agent, mut ui, script) = setup(
        &dir,
        vec![
            answer("stale"),
            answer("final"),
            answer("worker"),
            answer("plain"),
        ],
    );
    ui.interactive = true;
    assert_eq!(agent.ask("test", &mut ui).unwrap(), "final");
    ui.live.finish().unwrap();
    assert_eq!(ui.live.surface.editor.text, "keep");
    let saved = serde_json::to_string(&agent.state.history).unwrap();
    assert!(
        saved.contains("redirect") && !saved.contains("stale") && !saved.contains("speculative")
    );
    agent
        .explicit(Mode::Agent, "worker task", None, &mut ui)
        .unwrap();
    ui.live.finish().unwrap();
    interactive_task("/stream off", &mut agent, &mut ui).unwrap();
    assert_eq!(agent.ask("next", &mut ui).unwrap(), "plain");
    ui.live.finish().unwrap();
    let calls = script.requests.lock().unwrap();
    assert_eq!(
        calls.iter().map(|req| req.stream).collect::<Vec<_>>(),
        [true, true, false, false]
    );
}

#[test]
fn markdown_layout_and_styles() {
    use markdown::{cells, fit, render};
    assert_eq!(
        render(
            "## Quick **start**\n\n- Run `make test` and check it\n  - [x] green\n  - [ ] retry\n10. One two three four\n\n> **Note**: be safe",
            18,
            false
        ),
        "Quick start\n───────────\n\n• Run make test\n  and check it\n  ☑ green\n  ☐ retry\n10. One two three\n    four\n\n│ Note: be safe"
    );
    assert_eq!(
        render("# 測試 #\n\nTiny\n---\n### Sub\n\n* * *\n", 8, false),
        "測試\n════\n\nTiny\n────\nSub\n╌╌╌\n\n────────"
    );
    let inline = r"**a *b***, _c_, ~~d~~, __e__, `` `x` ``, `**raw**` and \*lit\*";
    assert_eq!(
        render(inline, 80, false),
        "a b, c, d, e, `x`, **raw** and *lit*"
    );
    assert!(render(inline, 80, true).contains("\x1b[1;3mb\x1b[0m"));
    assert_eq!(
        render(
            "[**docs**](https://example.org/a_(b)) and [file](src/a.py:12)",
            80,
            false
        ),
        "docs (https://example.org/a_(b)) and file (src/a.py:12)"
    );
    assert!(render("```diff\n-old\n+new\n```", 20, true).contains("\x1b[32m+new\x1b[0m"));
    let table = "Name | Qty | Unit\n:---|---:|:---:\n茶 | 9 | 円\n`a|b` | 10 | x";
    assert_eq!(
        render(table, 30, false),
        "Name │ Qty │ Unit\n─────┼─────┼─────\n茶   │   9 │  円\na|b  │  10 │  x"
    );
    assert_eq!(
        render(table, 12, false),
        "Name: 茶\nQty: 9\nUnit: 円\n────────────\nName: a|b\nQty: 10\nUnit: x"
    );
    for w in 2..50 {
        for source in [
            table,
            "# **Header**\n\n> - [x] `file/name` 説明\n\n```bash\necho 🌱\n```\n[docs](https://example.org/reallylong)",
        ] {
            let plain = render(source, w, false);
            assert!(!plain.contains('\x1b'));
            for line in plain.lines() {
                assert!(cells(line) <= w, "{line:?} at {w}");
            }
        }
        let command = "echo  a   b --flag 界";
        assert_eq!(
            render(&format!("**`{command}`**"), w, false).replace('\n', ""),
            command
        );
        for glyph in ["🌱", "❤️", "🇺🇸", "👍🏽", "👩\u{200d}💻", "1️⃣"] {
            assert_eq!(cells(glyph), 2);
            assert!(cells(&fit(&glyph.repeat(40), w)) <= w);
        }
    }
}

#[test]
fn tools_never_clip_manual_or_piped_commands() {
    let command = format!("echo \x1b[2J\n{}\nlast", "測".repeat(400));
    let log = command_line("Bash", &command, false, false);
    assert_eq!(log, format!("Bash: {}", display(&command)));
    let manual = command_line("Bash", &command, true, true);
    assert!(manual.ends_with("\n  │ last") && manual.contains(r"echo \x1b[2J"));
    let brief = command_line("Bash", &command, false, true);
    assert!(brief.ends_with(" chars)") && !brief.contains("last"));
}

#[test]
fn chat_settings_change_next_request_and_save_only_on_demand() {
    use koji_code::Effort;
    let dir = tempfile::tempdir().unwrap();
    let (mut agent, mut ui, script) = setup(
        &dir,
        vec![
            answer("first"),
            answer("second"),
            answer("worker"),
            answer("third"),
        ],
    );
    agent.config.chat = Some(settings::load(&ui.session).unwrap());
    let mut lines = [
        "hi",
        "/model test-model",
        "/effort high",
        "/verbosity medium",
        "/stream off",
        "/timeout 250",
        "/max-tokens 4096",
        "/service-tier priority",
        "/settings save",
        "/effort bogus",
        "/timeout 0",
        "/max-tokens 1",
        "/model bad id",
        "next",
        "/agent --tier tiny inspect",
        "/settings reset",
        "/settings",
        "bye",
        "/exit",
    ]
    .into_iter();
    converse(&mut agent, &mut ui, None, false, || {
        Ok(lines.next().map(String::from))
    })
    .unwrap();
    let requests = script.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].effort, Some(Effort::Medium));
    let req = &requests[1];
    assert_eq!(req.deadline, Some(Duration::from_secs(250)));
    assert_eq!(req.history.len(), 3);
    let body: Value = serde_json::from_slice(
        &Responses::new(ui.key.clone().unwrap())
            .body(req.clone())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["text"]["verbosity"], "medium");
    assert_eq!(body["max_output_tokens"], 4096);
    assert_eq!(body["service_tier"], "priority");
    assert_eq!(requests[2].effort, Some(Effort::Low));
    assert!(
        requests[2].max_output_tokens.is_none()
            && requests[2].service_tier.is_none()
            && requests[2].deadline.is_none()
    );
    assert_eq!(requests[3].effort, Some(Effort::Medium));
    assert!(
        ui.live
            .surface
            .settings
            .as_ref()
            .unwrap()
            .contains("effort:medium")
    );
    let saved = settings::load(&ui.session).unwrap();
    assert!(!saved.stream);
    assert_eq!(saved.effort, Some(Effort::High));
}
