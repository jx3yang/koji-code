//! One Nightwire turn. Only the conversation thread owns the pipe; request
//! threads get the model settings and sandbox notice, never the approval reader.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use koji_code::{Preview, Report, RequestSpec, Response, Runner, Transport, session::valid_id};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{cell::RefCell, ffi::OsStr, io::BufRead, path::Path, rc::Rc};

// Only fixed reason codes cross the wire, never paths, provider errors or input.
type Turn<T> = std::result::Result<T, &'static str>;

trait Wire {
    fn send(&self, event: Value) -> io::Result<()>;
    fn line(&self) -> io::Result<String>;
}

struct Pipe<R, W> {
    input: RefCell<R>,
    output: RefCell<W>,
}

impl<R: BufRead, W: Write> Wire for Pipe<R, W> {
    fn send(&self, event: Value) -> io::Result<()> {
        let mut out = self.output.borrow_mut();
        writeln!(out, "{event}")?;
        out.flush()
    }

    fn line(&self) -> io::Result<String> {
        let mut line = String::new();
        self.input.borrow_mut().read_line(&mut line)?;
        if !line.ends_with('\n') {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
        Ok(line)
    }
}

// Nullable fields must still be present. In particular, a missing session is
// not permission to start a new, automatically approved conversation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    prompt: String,
    #[serde(deserialize_with = "Option::deserialize")]
    session: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    model: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    effort: Option<String>,
    images: Vec<PathBuf>,
    writable: bool,
    network: bool,
    windows_access: bool,
    full_host: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    sandbox: Option<Vec<String>>,
}

impl Request {
    fn parse(line: &str) -> Turn<Self> {
        // Serde structs also accept positional arrays. Require named fields.
        let line = line.trim_start_matches('\u{feff}');
        if !line.trim_start().starts_with('{') {
            return Err("request");
        }
        let req: Self = serde_json::from_str(line).map_err(|_| "request")?;
        if req.session.as_deref().is_some_and(|s| !valid_id(s)) {
            return Err("session");
        }
        if req.prompt.trim().is_empty() && req.images.is_empty() {
            return Err("request");
        }
        Ok(req)
    }

    fn content(&self) -> Turn<(Option<Mode>, Value)> {
        if self.images.is_empty() {
            if let Some((name, task)) = self.prompt.split_once(' ')
                && let Some(mode) = match name {
                    "!agent" => Some(Mode::Agent),
                    "!swarm" | "!zerg" => Some(Mode::Zerg),
                    "!cook" => Some(Mode::Cook),
                    _ => None,
                }
                && !task.trim().is_empty()
            {
                return Ok((Some(mode), task.trim().into()));
            }
            return Ok((None, self.prompt.as_str().into()));
        }
        let mut parts = vec![json!({"type":"input_text", "text":self.prompt})];
        for path in &self.images {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .ok_or("image")?
                .to_ascii_lowercase();
            let mime = match ext.as_str() {
                "jpg" | "jpeg" => "jpeg",
                "png" | "gif" | "webp" => &ext,
                _ => return Err("image"),
            };
            let data = STANDARD.encode(fs::read(path).map_err(|_| "image")?);
            parts.push(json!({"type":"input_image", "image_url":format!("data:image/{mime};base64,{data}")}));
        }
        Ok((None, Value::Array(parts)))
    }
}

// Match Nightwire's absolute PATH lookup, including packaged Windows builds.
// A sandbox argv is not an arbitrary host command or a place for extra flags.
fn codex(dir: PathBuf) -> Option<PathBuf> {
    let manifest = dir.join("codex-package.json");
    let exe = if cfg!(windows) && manifest.is_file() {
        let text = fs::read_to_string(manifest).ok()?;
        let package: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        let name = package["entrypoint"].as_str()?;
        if !name.to_ascii_lowercase().ends_with(".exe") || name.contains(['/', '\\', ':']) {
            return None;
        }
        dir.join(name)
    } else {
        dir.join(if cfg!(windows) { "codex.exe" } else { "codex" })
    };
    exe.is_file().then_some(exe)
}

struct Sandbox {
    prefix: Vec<String>,
    bash: String,
    mode: &'static str,
    network: bool,
    windows_access: bool,
}

enum Access {
    FullHost,
    Sandboxed(Sandbox),
}

impl Access {
    fn policy(req: &Request, bash: &Path, path: &OsStr) -> Turn<Self> {
        if req.full_host {
            if !req.writable || !req.network || req.windows_access || req.sandbox.is_some() {
                return Err("sandbox");
            }
            return Ok(Self::FullHost);
        }
        let mut prefix = req.sandbox.clone().ok_or("sandbox")?;
        match prefix.as_slice() {
            [_, sub] if sub == "sandbox" => {}
            [_, sub, flag, backend]
                if sub == "sandbox"
                    && flag == "-c"
                    && matches!(
                        backend.as_str(),
                        "windows.sandbox=\"elevated\"" | "windows.sandbox=\"unelevated\""
                    ) => {}
            _ => return Err("sandbox"),
        }
        let exe = env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .find_map(codex)
            .ok_or("sandbox")?;
        if prefix[0] != "codex" && Path::new(&prefix[0]) != exe {
            return Err("sandbox");
        }
        prefix[0] = exe.to_str().ok_or("sandbox")?.to_owned();
        Ok(Self::Sandboxed(Sandbox {
            prefix,
            bash: bash.to_str().ok_or("bash")?.to_owned(),
            mode: if req.writable {
                "workspace-write"
            } else {
                "read-only"
            },
            network: req.network,
            windows_access: req.windows_access,
        }))
    }
}

impl Sandbox {
    fn notice(&self) -> String {
        let mut text = format!(
            "\nBash runs in a {} sandbox. Network access is {}.",
            self.mode, self.network
        );
        if self.windows_access {
            text.push_str(" For Windows, start a Bash tool call with powershell.exe -Command followed by raw PowerShell script without outer quotes. It runs as the Windows user outside the sandbox.");
        }
        text
    }

    fn command(&self, scratch: &Path, command: &str) -> Result<String> {
        let root = scratch
            .to_str()
            .ok_or_else(|| Error::Protocol("Invalid scratch path.".into()))?;
        let root = if cfg!(windows) {
            root.replace('\\', "/")
        } else {
            root.into()
        };
        let mode = format!("sandbox_mode=\"{}\"", self.mode);
        let policy = format!(
            "sandbox_workspace_write={{network_access={}, writable_roots=[{}], exclude_tmpdir_env_var=true, exclude_slash_tmp=true}}",
            self.network,
            json!(root)
        );
        let mut script = if cfg!(windows) {
            String::from("exec env 'MSYS2_ARG_CONV_EXCL=*'")
        } else {
            String::from("exec")
        };
        // Each word, including the entire model command, is a single literal
        // argument. Only Bash *inside* the sandbox may interpret that command.
        for word in self.prefix.iter().map(String::as_str).chain([
            "-c",
            &mode,
            "-c",
            &policy,
            "--",
            &self.bash,
            "--noprofile",
            "--norc",
            "-c",
            command,
        ]) {
            script.push_str(" '");
            script.push_str(&word.replace('\'', "'\\''"));
            script.push('\'');
        }
        Ok(script)
    }
}

struct Restricted {
    shell: Shell,
    sandbox: Rc<Sandbox>,
    pipe: Rc<dyn Wire>,
}

impl Runner for Restricted {
    fn run(&self, command: &str) -> Result<ToolResult> {
        // Legacy bridge clients can explicitly broker a PowerShell result.
        // Never execute that script locally, even on a broken pipe or bad reply.
        if self.sandbox.windows_access
            && let Some(script) = command.strip_prefix("powershell.exe -Command ")
        {
            self.pipe
                .send(json!({"type":"powershell", "script":script}))?;
            let reply = self.pipe.line()?;
            let invalid = || Error::Protocol("Invalid tool result.".into());
            if !reply.trim_start().starts_with('{') {
                return Err(invalid());
            }
            return serde_json::from_str(&reply).map_err(|_| invalid());
        }
        self.shell
            .run(&self.sandbox.command(self.shell.scratch(), command)?)
    }

    fn child(&self) -> Result<Box<dyn Runner>> {
        Ok(Box::new(Self {
            shell: self.shell.isolated()?,
            sandbox: self.sandbox.clone(),
            pipe: self.pipe.clone(),
        }))
    }

    fn report(&self, text: &str) -> Result<Report> {
        self.shell.report(text)
    }
}

struct Client {
    api: Arc<dyn Transport>,
    notice: String,
    model: String,
}

impl Transport for Client {
    fn create(
        &self,
        mut req: RequestSpec,
        cancel: Cancellation,
        preview: Preview,
    ) -> Result<Response> {
        req.instructions.push_str(&self.notice);
        req.model.get_or_insert_with(|| self.model.clone());
        self.api.create(req, cancel, preview)
    }
}

struct Conversation<'a> {
    pipe: &'a dyn Wire,
    session: &'a Session,
    key: &'a Secret,
    model: &'a str,
    pending: Option<String>,
    events: bool,
    draft: String,
    last: Option<Instant>,
}

impl AgentIo for Conversation<'_> {
    fn streaming(&self) -> bool {
        self.events
    }
    fn preview(&mut self, delta: &str) {
        self.draft.push_str(delta);
        if self.draft.len() > 800 {
            self.draft
                .drain(..self.draft.ceil_char_boundary(self.draft.len() - 800));
        }
        if self
            .last
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(400))
        {
            let _ = self.pipe.send(json!({"type":"preview","text":self.draft}));
            self.last = Some(Instant::now());
        }
    }
    fn end_preview(&mut self) {
        self.draft.clear();
        self.last = None;
    }
    fn request_finished(&mut self, elapsed: Duration, input: u64, saved: usize) {
        if self.events {
            let _=self.pipe.send(json!({"type":"timing","kind":"api","ms":elapsed.as_millis(),"input_tokens":input,"saved_bytes":saved}));
        }
    }
    fn command_finished(&mut self, _: &str, _: &ToolResult, elapsed: Duration) {
        if self.events {
            let _ = self
                .pipe
                .send(json!({"type":"timing","kind":"shell","ms":elapsed.as_millis()}));
        }
    }
    fn checkpoint(&mut self, state: &Checkpoint) -> Result<()> {
        self.session.save(state, self.key)
    }
    fn emit(&mut self, text: &str) {
        self.pending = Some(text.to_owned());
    }
    fn approve(&mut self, proposal: &Proposal, manual: bool) -> Result<bool> {
        if let Some(text) = self.pending.take() {
            self.pipe.send(json!({"type":"commentary", "text":text}))?;
        }
        let mode = match proposal {
            Proposal::Agent { tier, .. } => {
                let (model, effort) = tier.route();
                Some(format!("agent · {}/{effort}", model.unwrap_or(self.model)))
            }
            _ => proposal.mode().map(|m| m.to_string()),
        };
        self.pipe.send(
            json!({"type":"approval", "command":proposal.value(), "mode":mode, "strict":manual}),
        )?;
        Ok(self.pipe.line()? == "yes")
    }
}

fn serve(
    pipe: Rc<dyn Wire>,
    opts: Options,
    path: &OsStr,
    events: bool,
    setup: impl FnOnce(Selection) -> Turn<(Session, Secret, Arc<dyn Transport>)>,
) -> Turn<()> {
    let req = Request::parse(&pipe.line().map_err(|_| "request")?)?;
    let effort = req
        .effort
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|_| "request")?;
    let bash = bash_path().ok_or("bash")?;
    let access = Access::policy(&req, &bash, path)?;
    let selection = req.session.clone().map_or(Selection::New, Selection::Id);
    let (session, key, api) = setup(selection)?;
    let mut state = if req.session.is_some() {
        session.restore().map_err(|_| "session")?
    } else {
        Checkpoint::default()
    };
    if state.workflow.is_some() {
        return Err("workflow");
    }
    // Session::restore also sets ask on interrupted execution.
    state.ask |= opts.ask;
    let (mode, prompt) = req.content()?;
    let shell = Shell::temporary(session.cwd()).map_err(|_| "bash")?;
    let (runner, notice): (Box<dyn Runner>, String) = match access {
        Access::FullHost => (Box::new(shell), String::new()),
        Access::Sandboxed(sandbox) => {
            let notice = sandbox.notice();
            let runner = Restricted {
                shell,
                sandbox: Rc::new(sandbox),
                pipe: pipe.clone(),
            };
            (Box::new(runner), notice)
        }
    };
    let mut chat = settings::load(&session).unwrap_or_default();
    if let Some(model) = req.model.filter(|m| !m.is_empty()) {
        chat.model = model;
    }
    if effort.is_some() {
        chat.effort = effort;
    }
    let client = Arc::new(Client {
        api,
        notice,
        model: chat.model.clone(),
    });
    let mut agent = Agent::new(client.clone(), runner, state);
    agent.config.auto = !opts.no_auto;
    agent.config.max_turns = opts.max_turns;
    let mut started = json!({"type":"started", "session":session.id()});
    if events {
        started["model"] = json!(chat.model);
        started["effort"] = json!(chat.effort.map(|e| e.as_str()));
    }
    agent.config.chat = Some(chat);
    let mut conversation = Conversation {
        pipe: pipe.as_ref(),
        session: &session,
        key: &key,
        model: &client.model,
        pending: None,
        events,
        draft: String::new(),
        last: None,
    };
    pipe.send(started).map_err(|_| "io")?;
    let answer = match mode {
        Some(mode) => agent.explicit(mode, prompt, None, &mut conversation),
        None => agent.ask(prompt, &mut conversation),
    }
    .map_err(|error| match error {
        Error::Storage(_) => "session",
        Error::Io(_) => "io",
        _ => "api",
    })?;
    if answer.trim().is_empty() {
        return Err("api");
    }
    pipe.send(json!({"type":"result", "session":session.id(), "answer":answer}))
        .map_err(|_| "io")
}

pub(super) fn run(opts: Options) -> u8 {
    let pipe = Rc::new(Pipe {
        input: RefCell::new(io::BufReader::new(io::stdin())),
        output: RefCell::new(io::stdout()),
    });
    let result = serve(
        pipe.clone(),
        opts,
        &env::var_os("PATH").unwrap_or_default(),
        env::var("KOJI_NIGHTWIRE_EVENTS").as_deref() == Ok("1"),
        |selection| {
            let key = credentials::load_key().map_err(|_| "auth")?;
            let cwd = env::current_dir().map_err(|_| "session")?;
            let session = Session::open(&cwd, selection).map_err(|_| "session")?;
            let api = Arc::new(Responses::new(key.clone()));
            Ok((session, key, api))
        },
    );
    finish(pipe.as_ref(), result)
}

fn finish(pipe: &dyn Wire, result: Turn<()>) -> u8 {
    if let Err(reason) = result {
        let _ = pipe.send(json!({"type":"error", "reason":reason}));
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use koji_code::{Effort, session::Workflow};
    use std::{collections::VecDeque, io::Cursor, sync::Mutex};

    fn payload() -> Value {
        json!({"prompt":"question", "session":null, "model":null, "effort":null, "images":[],
            "writable":true, "network":true, "windows_access":false, "full_host":true, "sandbox":null})
    }

    #[test]
    fn negotiated_chat_defaults_streaming_and_timings() {
        let root = tempfile::tempdir().unwrap();
        let api = Arc::new(Fake::default());
        api.reply(vec![message("final")]);
        let events = api.exchange_with(root.path(), &payload(), "", true);
        assert_eq!(events[0]["effort"], "medium");
        assert_eq!(events[1], json!({"type":"preview","text":"draft"}));
        assert_eq!(events[2]["kind"], "api");
        assert!(events[2]["ms"].is_u64());
        assert_eq!(events[3]["answer"], "final");
        let session = Session::open_in(root.path(), root.path(), Selection::New).unwrap();
        koji_code::storage::write_private(
            &session.path().with_file_name("chat-settings.json"),
            r#"{"model":"workspace-model","effort":"low","stream":false}"#,
        )
        .unwrap();
        api.reply(vec![message("done")]);
        let mut req = payload();
        req["effort"] = json!("high");
        let events = api.exchange_with(root.path(), &req, "", true);
        assert_eq!(events[0]["model"], "workspace-model");
        assert_eq!(events[0]["effort"], "high");
        assert!(!api.requests.lock().unwrap()[1].stream);
        assert!(!events.iter().any(|e| e["type"] == "preview"));
    }

    #[test]
    fn forwards_nightwire_effort_overrides() {
        let root = tempfile::tempdir().unwrap();
        for effort in ["none", "minimal", "low", "medium", "high", "xhigh"] {
            let api = Arc::new(Fake::default());
            let mut req = payload();
            req["effort"] = effort.into();
            api.reply(vec![message("ok")]);
            let events = api.exchange(root.path(), &req, "");
            assert_eq!(events.last().unwrap()["answer"], "ok");
            assert_eq!(
                api.requests.lock().unwrap()[0].effort.unwrap().as_str(),
                effort
            );
        }
    }

    #[test]
    fn requires_every_field_even_nullable_ones() {
        assert_eq!(parse(["bridge".into()]).unwrap().action, Action::Bridge);
        assert!(parse(["bridge".into(), "extra".into()]).is_err());
        for field in payload().as_object().unwrap().keys() {
            let mut req = payload();
            req.as_object_mut().unwrap().remove(field);
            assert!(Request::parse(&req.to_string()).is_err(), "{field}");
        }
        let duplicate = format!("{{\"network\":false,{}", &payload().to_string()[1..]);
        assert!(Request::parse(&duplicate).is_err());
        let mut req = payload();
        for field in ["network", "windows_access", "full_host", "writable"] {
            req[field] = json!(1);
            assert!(Request::parse(&req.to_string()).is_err());
            req = payload();
        }
        for (name, expected) in [
            ("!agent", Mode::Agent),
            ("!swarm", Mode::Zerg),
            ("!zerg", Mode::Zerg),
            ("!cook", Mode::Cook),
        ] {
            req["prompt"] = format!("{name}    task ").into();
            assert_eq!(
                Request::parse(&req.to_string()).unwrap().content().unwrap(),
                (Some(expected), json!("task"))
            );
        }
    }

    #[derive(Default)]
    struct Fake {
        replies: Mutex<VecDeque<Vec<Value>>>,
        requests: Mutex<Vec<RequestSpec>>,
    }
    impl Transport for Fake {
        fn create(&self, req: RequestSpec, _: Cancellation, preview: Preview) -> Result<Response> {
            assert_eq!(req.stream, preview.is_some());
            if let Some(send) = preview {
                send("draft");
            }
            self.requests.lock().unwrap().push(req);
            let output = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| Error::Api("private diagnostic".into()))?;
            Ok(Response {
                output,
                ..Default::default()
            })
        }
    }
    impl Fake {
        fn reply(&self, output: Vec<Value>) {
            self.replies.lock().unwrap().push_back(output);
        }
        fn exchange(self: &Arc<Self>, dir: &Path, req: &Value, replies: &str) -> Vec<Value> {
            self.exchange_with(dir, req, replies, false)
        }
        fn exchange_with(
            self: &Arc<Self>,
            dir: &Path,
            req: &Value,
            replies: &str,
            enhanced: bool,
        ) -> Vec<Value> {
            let pipe = Rc::new(Pipe {
                input: RefCell::new(Cursor::new(format!("{req}\r\n{replies}"))),
                output: RefCell::new(Vec::new()),
            });
            let result = serve(
                pipe.clone(),
                Options::default(),
                dir.as_os_str(),
                enhanced,
                |selection| {
                    let session = Session::open_in(dir, dir, selection).map_err(|_| "session")?;
                    Ok((session, key(), self.clone()))
                },
            );
            let code = finish(pipe.as_ref(), result);
            let output = String::from_utf8(pipe.output.take()).unwrap();
            assert!(output.ends_with('\n'));
            let events: Vec<Value> = output
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            assert_eq!(
                events.last().unwrap()["type"],
                if code == 0 { "result" } else { "error" }
            );
            events
        }
    }

    fn key() -> Secret {
        Secret::new("synthetic-bridge-test-credential").unwrap()
    }
    fn message(text: &str) -> Value {
        json!({"type":"message", "content":[{"type":"output_text", "text":text}]})
    }
    fn call(name: &str, args: Value) -> Value {
        json!({"type":"function_call", "name":name, "arguments":args.to_string(), "call_id":name})
    }
    fn bash(command: &str) -> Value {
        call("bash", json!({"command":command}))
    }
    fn tool_output(spec: &RequestSpec) -> Value {
        serde_json::from_str(spec.history.last().unwrap()["output"].as_str().unwrap()).unwrap()
    }

    fn sandboxed(dir: &Path) -> Value {
        let bin = dir.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        // A literal argv recorder, never a real sandbox or inner command.
        fs::write(
            &bin,
            r#"#!/bin/bash
printf '%s\0' "$KOJI_TMP" "$MSYS2_ARG_CONV_EXCL" "$@"
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut req = payload();
        req["full_host"] = false.into();
        req["sandbox"] = json!([bin, "sandbox", "-c", "windows.sandbox=\"unelevated\""]);
        req
    }

    #[test]
    fn main_and_delegated_commands_are_literal_and_use_their_own_scratch() {
        let temp = tempfile::Builder::new()
            .prefix("bridge ' spy ")
            .tempdir()
            .unwrap();
        let dir = temp.path();
        let mut req = sandboxed(dir);
        req["model"] = "override".into();
        req["effort"] = "high".into();
        let command = "echo 'quote'; echo $(touch escaped) `touch escaped` /tmp/thing\n> escaped";
        let api = Arc::new(Fake::default());
        api.reply(vec![message("checking\nnow"), bash(command)]);
        api.reply(vec![call(
            "agent",
            json!({"task":"inspect", "tier":"tiny"}),
        )]);
        api.reply(vec![bash(command)]);
        api.reply(vec![message("child report")]);
        api.reply(vec![message("done\n✓")]);
        let events = api.exchange(dir, &req, "yes\nyes\r\nyes\n");
        let id = &events[0]["session"];
        assert!(valid_id(id.as_str().unwrap()));
        assert_eq!(
            events,
            vec![
                json!({"type":"started","session":id}),
                json!({"type":"commentary","text":"checking\nnow"}),
                json!({"type":"approval","command":command,"mode":null,"strict":false}),
                json!({"type":"approval","command":"inspect","mode":"agent · gpt-5-nano/low","strict":false}),
                json!({"type":"approval","command":command,"mode":null,"strict":false}),
                json!({"type":"result","answer":"done\n✓","session":id}),
            ]
        );
        assert!(!dir.join("escaped").exists());
        let specs = api.requests.lock().unwrap();
        assert_eq!(specs.len(), 5);
        assert!(specs.iter().all(|s| {
            s.instructions
                .ends_with("Bash runs in a workspace-write sandbox. Network access is true.")
        }));
        assert_eq!(specs[0].model.as_deref(), Some("override"));
        assert_eq!(specs[0].effort, Some(Effort::High));
        assert_eq!(specs[2].model.as_deref(), Some("gpt-5-nano"));
        assert_eq!(specs[2].effort, Some(Effort::Low));
        let mut roots = vec![];
        for spec in [&specs[1], &specs[3]] {
            let result = tool_output(spec);
            assert_eq!(result["exit_code"], 0, "{result}");
            let args: Vec<_> = result["output"]
                .as_str()
                .unwrap()
                .split_terminator('\0')
                .collect();
            assert_eq!(args.len(), 15, "{result}");
            roots.push(args[0].to_owned());
            if cfg!(windows) {
                assert_eq!(args[1], "*");
            }
            assert_eq!(
                &args[2..8],
                &[
                    "sandbox",
                    "-c",
                    "windows.sandbox=\"unelevated\"",
                    "-c",
                    "sandbox_mode=\"workspace-write\"",
                    "-c"
                ]
            );
            assert_eq!(
                args[8],
                format!(
                    "sandbox_workspace_write={{network_access=true, writable_roots=[{}], exclude_tmpdir_env_var=true, exclude_slash_tmp=true}}",
                    json!(args[0])
                )
            );
            assert_eq!(args[9], "--");
            assert_eq!(Path::new(args[10]), bash_path().unwrap());
            assert_eq!(&args[11..], &["--noprofile", "--norc", "-c", command]);
        }
        assert_ne!(roots[0], roots[1]);
    }

    #[test]
    fn read_only_covers_zerg_planner_node_integration_and_cook() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut req = sandboxed(dir);
        req["writable"] = false.into();
        req["network"] = false.into();
        let plan = r#"[{"kind":"read","task":"inspect","tier":"small","needs":[]}]"#;
        for (prompt, first) in [("!swarm inspect", plan), ("!cook inspect", "baseline")] {
            let api = Arc::new(Fake::default());
            req["prompt"] = prompt.into();
            for answer in [first, "PASS\nchecked", "done"] {
                api.reply(vec![bash("powershell.exe -Command Write-Output test")]);
                api.reply(vec![message(answer)]);
            }
            let events = api.exchange(dir, &req, "yes\nyes\nyes\n");
            assert_eq!(events.last().unwrap()["answer"], "done");
            assert_eq!(events.iter().filter(|v| v["type"] == "approval").count(), 3);
            let specs = api.requests.lock().unwrap();
            assert_eq!(specs.len(), 6);
            for spec in specs.iter().skip(1).step_by(2) {
                assert!(
                    spec.instructions
                        .ends_with("Bash runs in a read-only sandbox. Network access is false.")
                );
                let result = tool_output(spec);
                let output = result["output"].as_str().unwrap();
                assert!(output.contains("sandbox_mode=\"read-only\""));
                assert!(output.contains("network_access=false"));
                assert!(output.contains("powershell.exe -Command Write-Output test"));
            }
        }
    }

    #[test]
    fn strict_resume_denies_without_exact_yes_and_rejects_workflows() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let session = Session::open_in(dir, dir, Selection::New).unwrap();
        let mut req = payload();
        req["session"] = session.id().into();
        let api = Arc::new(Fake::default());
        assert_eq!(api.exchange(dir, &req, "")[0]["reason"], "session");
        session
            .save(
                &Checkpoint {
                    status: Status::Executing,
                    history: vec![bash("touch interrupted")],
                    ..Default::default()
                },
                &key(),
            )
            .unwrap();
        for denial in ["no\n", "YES\n", "yes \n"] {
            api.reply(vec![bash("touch denied")]);
            api.reply(vec![message("stopped")]);
            let events = api.exchange(dir, &req, denial);
            assert_eq!(events[0]["session"], session.id());
            assert_eq!(events[1]["strict"], true);
            assert_eq!(events[2]["answer"], "stopped");
            assert!(session.restore().unwrap().ask);
            assert!(!dir.join("denied").exists());
        }
        assert!(!dir.join("interrupted").exists());
        assert!(
            api.requests.lock().unwrap()[0].history[1]["output"]
                .as_str()
                .unwrap()
                .contains("unknown")
        );
        api.reply(vec![bash("touch denied")]);
        let events = api.exchange(dir, &req, "yes"); // incomplete frame at EOF
        assert_eq!(events[2]["type"], "error");
        assert!(!dir.join("denied").exists());
        session
            .save(
                &Checkpoint {
                    ask: true,
                    workflow: Some(Workflow::new(Mode::Agent, "task".into())),
                    ..Default::default()
                },
                &key(),
            )
            .unwrap();
        assert_eq!(
            api.exchange(dir, &req, ""),
            vec![json!({"type":"error","reason":"workflow"})]
        );
    }

    #[test]
    fn images_disable_explicit_mode_and_survive_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = dir.join("sample.png");
        fs::write(&path, [0, 1, 2]).unwrap();
        let mut req = payload();
        req["prompt"] = "!agent inspect".into();
        req["images"] = json!([path]);
        let api = Arc::new(Fake::default());
        api.reply(vec![message("ok")]);
        let events = api.exchange(dir, &req, "");
        assert_eq!(events.len(), 2);
        let session = Session::open_in(dir, dir, Selection::Latest).unwrap();
        let parts = json!([{"type":"input_text","text":"!agent inspect"},{"type":"input_image","image_url":"data:image/png;base64,AAEC"}]);
        assert_eq!(session.restore().unwrap().history[0]["content"], parts);
        let specs = api.requests.lock().unwrap();
        assert_eq!(specs[0].tools.len(), 4);
        assert_eq!(specs[0].history[0]["content"], parts);
        assert!(!specs[0].instructions.contains("Bash runs in a "));
        drop(specs);
        fs::remove_file(path).unwrap();
        assert_eq!(
            api.exchange(dir, &req, ""),
            vec![json!({"type":"error","reason":"image"})]
        );
    }

    #[test]
    fn legacy_powershell_only_proxies_after_approval() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut req = sandboxed(dir);
        req["windows_access"] = true.into();
        req["prompt"] = "!agent check".into();
        let api = Arc::new(Fake::default());
        let command = "powershell.exe -Command Write-Output test";
        api.reply(vec![bash(command)]);
        api.reply(vec![bash(command)]);
        api.reply(vec![message("ok")]);
        let events = api.exchange(
            dir,
            &req,
            "no\nyes\n{\"output\":\"broker\",\"exit_code\":0,\"timed_out\":false}\n",
        );
        assert_eq!(events[1]["type"], "approval");
        assert_eq!(events[2]["type"], "approval");
        assert_eq!(
            events[3],
            json!({"type":"powershell","script":"Write-Output test"})
        );
        assert_eq!(events[4]["answer"], "ok");
        assert_eq!(
            tool_output(&api.requests.lock().unwrap()[2])["output"],
            "broker"
        );
    }

    #[test]
    fn full_host_still_requires_the_pipe_to_allow_each_command() {
        let temp = tempfile::tempdir().unwrap();
        let api = Arc::new(Fake::default());
        api.reply(vec![bash("printf first")]);
        api.reply(vec![bash("printf second")]);
        api.reply(vec![message("done")]);
        let events = api.exchange(temp.path(), &payload(), "no\nyes\n");
        assert_eq!(events[1]["strict"], false);
        assert_eq!(events[2]["strict"], false);
        assert_eq!(events[3]["answer"], "done");
        let specs = api.requests.lock().unwrap();
        assert!(
            tool_output(&specs[1])["error"]
                .as_str()
                .unwrap()
                .contains("denied")
        );
        assert_eq!(tool_output(&specs[2])["output"], "second");
    }

    #[test]
    fn malformed_access_and_api_errors_are_redacted() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let api = Arc::new(Fake::default());
        let mut req = sandboxed(dir);
        req["full_host"] = true.into();
        assert_eq!(api.exchange(dir, &req, "")[0]["reason"], "sandbox");
        req["full_host"] = false.into();
        for prefix in [
            Value::Null,
            json!([]),
            json!(["bash", "-c"]),
            json!(["other.exe", "sandbox"]),
            json!(["codex", "sandbox", "--"]),
        ] {
            req["sandbox"] = prefix;
            assert_eq!(
                api.exchange(dir, &req, ""),
                vec![json!({"type":"error","reason":"sandbox"})]
            );
        }
        let mut req = payload();
        req["effort"] = "invalid".into();
        assert_eq!(api.exchange(dir, &req, "")[0]["reason"], "request");
        req["session"] = "../invalid".into();
        assert_eq!(api.exchange(dir, &req, "")[0]["reason"], "session");
        assert!(api.requests.lock().unwrap().is_empty());
        let events = api.exchange(dir, &payload(), "");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "started");
        assert_eq!(events[1], json!({"type":"error","reason":"api"}));
    }
}
