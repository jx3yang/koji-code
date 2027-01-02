//! Read only the current workspace's private Basalt checkpoints. No second transcript store.
use super::{Checkpoint, Error, Result, Selection, Session, display, env};
use serde_json::Value;
use std::{
    io::{self, Write},
    path::Path,
};

#[derive(Debug, PartialEq)]
pub enum Command {
    Search(String),
    Task(Option<String>),
    Evidence(String),
}

pub fn parse(name: &str, arg: Option<String>) -> std::result::Result<Command, &'static str> {
    match name {
        "task" => Ok(Command::Task(arg)),
        "history" => Ok(Command::Search(
            arg.filter(|s| !s.trim().is_empty())
                .ok_or("Provide a nonempty query.")?,
        )),
        _ => Ok(Command::Evidence(arg.ok_or("Provide ID@N or ID@STEP@N.")?)),
    }
}

pub fn run(cmd: Command) -> Result<()> {
    inspect(
        &Session::basalt_root()?,
        &env::current_dir()?,
        cmd,
        &mut io::stdout().lock(),
    )
}

fn content(value: &Value) -> String {
    if let Some(parts) = value.as_array() {
        return parts
            .iter()
            .filter(|part| {
                matches!(
                    part["type"].as_str(),
                    Some("input_text" | "output_text" | "text")
                )
            })
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }
    value.as_str().unwrap_or_default().into()
}

fn text(item: &Value) -> String {
    match item["type"].as_str() {
        Some("function_call") => format!(
            "{} {}",
            item["name"].as_str().unwrap_or_default(),
            item["arguments"].as_str().unwrap_or_default()
        ),
        Some("function_call_output") => content(&item["output"]),
        _ if matches!(item["role"].as_str(), Some("user" | "assistant")) => {
            content(&item["content"])
        }
        _ => String::new(),
    }
}

fn entries(state: &Checkpoint) -> impl DoubleEndedIterator<Item = (String, &Value)> {
    let main = state
        .history
        .iter()
        .enumerate()
        .map(|(i, v)| ((i + 1).to_string(), v));
    let steps = state
        .workflow
        .iter()
        .flat_map(|flow| {
            let workers = flow
                .steps
                .iter()
                .filter_map(|(name, step)| step.history.as_ref().map(|h| (name.as_str(), h)));
            flow.history.iter().map(|h| ("flow", h)).chain(workers)
        })
        .flat_map(|(name, h)| {
            h.iter()
                .enumerate()
                .map(move |(i, v)| (format!("{name}@{}", i + 1), v))
        });
    main.chain(steps)
}

fn snippet(s: &str) -> String {
    display(&s.chars().take(240).collect::<String>()).replace('\n', " ")
}

fn inspect(root: &Path, cwd: &Path, cmd: Command, out: &mut impl Write) -> Result<()> {
    let open = |id: &str| {
        Session::open_in(
            root,
            cwd,
            if id == "latest" {
                Selection::Latest
            } else {
                Selection::Id(id.into())
            },
        )
    };
    match cmd {
        Command::Search(query) => {
            let query = query.trim().to_lowercase();
            let mut left = 10;
            for saved in Session::saved_in(root, cwd)? {
                let state = open(&saved.id)?.restore()?;
                for (key, item) in entries(&state).rev() {
                    let s = text(item);
                    let lower = s.to_lowercase();
                    if let Some(index) = lower.find(&query) {
                        let start = lower[..index].chars().count().saturating_sub(64);
                        let suffix = s
                            .char_indices()
                            .nth(start)
                            .map_or(s.as_str(), |(i, _)| &s[i..]);
                        writeln!(out, "{}@{} {}", saved.id, snippet(&key), snippet(suffix))?;
                        left -= 1;
                        if left == 0 {
                            return Ok(());
                        }
                    }
                }
            }
        }
        Command::Task(id) => {
            let session = open(id.as_deref().unwrap_or("latest"))?;
            let state = session.restore()?;
            writeln!(
                out,
                "{} {} | {} items | {} input, {} output",
                session.id(),
                state.status,
                state.history.len(),
                state.usage.input_tokens,
                state.usage.output_tokens
            )?;
            if let Some(flow) = &state.workflow {
                writeln!(
                    out,
                    "{} {} | active {}",
                    flow.mode,
                    snippet(&content(&flow.task)),
                    snippet(flow.active.as_deref().unwrap_or("-"))
                )?;
                for (key, step) in &flow.steps {
                    let status = if step.denied {
                        "denied"
                    } else if step.answer.is_some() {
                        "done"
                    } else {
                        "pending"
                    };
                    writeln!(
                        out,
                        "{} {status} {}",
                        snippet(key),
                        snippet(step.answer.as_deref().unwrap_or_default())
                    )?;
                }
            }
            if let Some(item) = state.history.iter().rev().find(|v| v["role"] == "user") {
                writeln!(out, "Latest user request: {}", snippet(&text(item)))?;
            }
            for (key, item) in entries(&state)
                .rev()
                .filter(|(_, item)| item["type"] == "function_call_output")
                .take(5)
            {
                writeln!(
                    out,
                    "{}@{} {}",
                    session.id(),
                    snippet(&key),
                    snippet(&text(item))
                )?;
            }
        }
        Command::Evidence(reference) => {
            let invalid = || {
                Error::Protocol(
                    "No saved text at that reference. Use --basalt history QUERY.".into(),
                )
            };
            let (id, wanted) = reference.split_once('@').ok_or_else(invalid)?;
            let state = open(id)?.restore()?;
            let s = entries(&state)
                .find(|(k, _)| k == wanted)
                .map(|(_, v)| text(v))
                .filter(|v| !v.is_empty())
                .ok_or_else(invalid)?;
            writeln!(out, "{}", display(&s))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn search_and_task_use_only_local_workspace_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let root = cwd.join("koji-basalt");
        let session = Session::open_in(&root, cwd, Selection::New).unwrap();
        let mut state = Checkpoint::default();
        state.history.push(json!({"role":"user","content":[{"type":"input_image","image_url":"hidden_image"},{"type":"input_text","text":"Find ALPHA"}]}));
        state
            .history
            .push(json!({"type":"function_call_output","output":"alpha\u{1b}result"}));
        session.save_checked(&state, None).unwrap();
        let query = |cmd| {
            let mut buf = vec![];
            inspect(&root, cwd, cmd, &mut buf).unwrap();
            String::from_utf8(buf).unwrap()
        };
        let hits = query(Command::Search("alpha".into()));
        assert_eq!(hits.lines().count(), 2);
        assert!(hits.starts_with(&format!("{}@2 ", session.id())));
        assert!(!hits.contains('\u{1b}'));
        assert!(query(Command::Search("hidden_image".into())).is_empty());
        assert!(query(Command::Task(None)).contains("Find ALPHA"));
        assert_eq!(query(Command::Evidence("latest@1".into())), "Find ALPHA\n");
        assert!(inspect(&root, cwd, Command::Evidence("../x@1".into()), &mut vec![]).is_err());
        assert!(super::super::parse(["history", "q"].map(String::from)).is_err());
        assert!(super::super::parse(["--basalt", "history", "q"].map(String::from)).is_ok());
    }
}
