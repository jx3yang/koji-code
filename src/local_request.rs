//! Local requests budget prompt and generation together. Only an explicit
//! pre-generation rejection is safe to replay, never a broken stream.
use crate::{
    Cancellation, Error, Preview, RequestSpec, Response, Result, Transport,
    local_context::{estimate, rebuild},
};

pub(crate) fn send(
    transport: &dyn Transport,
    mut spec: RequestSpec,
    cancel: Cancellation,
    preview: Preview,
    mut report: impl FnMut(usize, usize, bool),
) -> Result<Response> {
    let window = transport.local_window().unwrap_or(8192).min(1_048_576);
    let reserve = window / 4;
    let margin = (window / 32).max(256);
    let ceiling = window.saturating_sub(reserve + margin);
    let overhead =
        spec.instructions.len() + serde_json::to_vec(&spec.tools).unwrap_or_default().len() + 128;
    let original = std::mem::take(&mut spec.history);
    let size = estimate(&original);
    let desired = spec.max_output_tokens.unwrap_or(reserve as u32);
    let mut rejected = None;
    // Always rebuild from the checkpoint. Never summarize a previous excerpt.
    for target in [ceiling, window / 2, window / 3, window / 5] {
        if cancel.is_cancelled() {
            return Err(Error::Interrupted);
        }
        let budget = target.saturating_sub(overhead / 2);
        let first = target == ceiling;
        let full = first && size <= window * 2;
        spec.history = if full {
            original.clone()
        } else {
            rebuild(&original, budget)
        };
        let approx = estimate(&spec.history);
        if approx > window * 2 {
            continue;
        }
        let used = transport.local_tokens(&spec).unwrap_or(approx + overhead);
        if used > ceiling || (rejected.is_some() && used > target) {
            continue;
        }
        let changed = spec.history != original;
        if rejected.is_some_and(|previous| approx >= previous) {
            continue;
        }
        report(used, window, changed);
        spec.max_output_tokens = Some(desired.min((window - used - margin) as u32));
        match transport.create(spec.clone(), cancel.clone(), preview.clone()) {
            Err(Error::Rejected("context_length_exceeded", _)) if rejected.is_none() => {
                rejected = Some(approx)
            }
            result => return result,
        }
    }
    Err(Error::Api(format!(
        "Local context ({window} tokens) cannot fit the pinned task and latest evidence. Start a shorter handoff with --basalt resume --from-file PATH. The transcript is saved."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;
    #[derive(Default)]
    struct Fake(Mutex<Vec<RequestSpec>>);
    impl Transport for Fake {
        fn create(&self, req: RequestSpec, _: Cancellation, _: Preview) -> Result<Response> {
            let mut calls = self.0.lock().unwrap();
            calls.push(req);
            if calls.len() == 1 {
                Err(Error::Rejected(
                    "context_length_exceeded",
                    "overflow".into(),
                ))
            } else {
                Ok(Response::default())
            }
        }
    }
    #[test]
    fn retry_once_with_less_context_and_bounded_output() {
        let api = Fake::default();
        let mut req = RequestSpec {
            max_output_tokens: Some(100000),
            ..Default::default()
        };
        req.history.push(json!({"role":"user","content":"goal"}));
        req.history
            .push(json!({"type":"function_call","call_id":"a","arguments":"{}","name":"bash"}));
        req.history
            .push(json!({"type":"function_call_output","call_id":"a","output":"a".repeat(6000)}));
        send(
            &api,
            req,
            Cancellation::default(),
            None,
            |used, window, _| assert!(used < window),
        )
        .unwrap();
        let calls = api.0.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(estimate(&calls[1].history) < estimate(&calls[0].history));
        assert!(calls.iter().all(|r| r.max_output_tokens.unwrap() < 8192));
        assert_eq!(calls[1].history[2]["call_id"], "a");
    }
    #[test]
    fn oversized_user_input_never_sent() {
        let api = Fake::default();
        let req = RequestSpec {
            history: vec![json!({"role":"user","content":"x".repeat(50000)})],
            ..Default::default()
        };
        assert!(send(&api, req, Cancellation::default(), None, |_, _, _| panic!()).is_err());
        assert!(api.0.lock().unwrap().is_empty());
    }
}

#[test]
#[ignore = "requires a local 32K Basalt server on port 18212"]
fn live_basalt_large_result() {
    use serde_json::json;
    let api = crate::api::Responses::basalt();
    assert_eq!(api.local_window(), Some(32768));
    let expected = "KOJI7319";
    let spec = RequestSpec {
        instructions: "Answer the user concisely.".into(),
        history: vec![
            json!({"role":"user","content":"Reply with just the final marker from the shell output."}),
            json!({"type":"function_call","name":"bash","call_id":"probe","arguments":r#"{"command":"cat probe.txt"}"#}),
            json!({"type":"function_call_output","call_id":"probe","output":json!({"exit_code":0,"timed_out":false,"output":format!("{}\nFinal marker: {expected}","test log line 0123456789\n".repeat(12000))}).to_string()}),
        ],
        tools: crate::prompts::request_config(false).1,
        max_output_tokens: Some(512),
        ..Default::default()
    };
    let mut compacted = false;
    let response = send(
        &api,
        spec,
        Cancellation::default(),
        None,
        |used, window, changed| {
            eprintln!("preflight {used}/{window}");
            compacted = changed;
        },
    )
    .unwrap();
    assert!(compacted);
    eprintln!("server input {}", response.usage.input_tokens);
    assert!(response.output.iter().any(|item| {
        item["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains(expected))
    }));
}
