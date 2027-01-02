use super::*;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
fn client() -> Responses {
    Responses::new(Secret::new("dummy-test-credential").unwrap())
}
fn request(stream: bool) -> RequestSpec {
    RequestSpec {
        instructions: "policy".into(),
        history: vec![json!({"role":"user","content":"question"})],
        tools: vec![json!({"type":"function","name":"bash"})],
        stream,
        ..Default::default()
    }
}

#[test]
fn token_compaction_is_enabled_for_astra_only_and_never_for_basalt() {
    for stream in [false, true] {
        let mut req = request(stream);
        for model in [DEFAULT_MODEL, "gpt-6.3-astra-2026-12-01"] {
            req.model = Some(model.into());
            let data = strict_json(&client().body(req.clone()).unwrap()).unwrap();
            assert_eq!(
                data["context_management"],
                json!([{"type":"compaction","compact_threshold":250_000}])
            );
            assert_eq!(data["store"], false);
            let local = strict_json(&Responses::basalt().body(req.clone()).unwrap()).unwrap();
            assert!(local.get("context_management").is_none());
        }
        for model in ["gpt-5-nano", "gpt-5-mini", "unknown"] {
            req.model = Some(model.into());
            let data = strict_json(&client().body(req.clone()).unwrap()).unwrap();
            assert!(data.get("context_management").is_none());
        }
    }
}

#[test]
fn request_prefix_and_replay() {
    let response = json!({"status":"completed","output":[{"type":"reasoning","encrypted_content":"opaque"},{"type":"message","phase":"final_answer","content":[],"extra":{"x":null}}],"usage":{"input_tokens":12}});
    let decoded = decode_response(response.to_string().as_bytes()).unwrap();
    assert_eq!(
        decoded.usage,
        Usage {
            input_tokens: 12,
            output_tokens: 0
        }
    );
    let mut req = request(false);
    req.history.extend(decoded.output);
    let body = strict_json(&client().body(req.clone()).unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"model":DEFAULT_MODEL,"text":{"verbosity":"low"},"input":[{"role":"developer","content":"policy"},req.history[0],response["output"][0],response["output"][1]],"tools":req.tools,"parallel_tool_calls":false,"store":false,"context_management":[{"type":"compaction","compact_threshold":250_000}],"include":["reasoning.encrypted_content"],"stream":false})
    );
    req.effort = Some(crate::Effort::High);
    req.model = Some("override".into());
    let body = strict_json(&client().body(req).unwrap()).unwrap();
    assert_eq!(body["reasoning"], json!({"effort":"high"}));
    assert_eq!(body["model"], "override");
}

#[test]
fn request_bytes_preserve_order_escaping_and_optional_fields() {
    let mut req = request(true);
    req.model = Some(String::new());
    req.instructions = "policy\n\"test\"".into();
    req.verbosity = Some(crate::Verbosity::High);
    req.max_output_tokens = Some(512);
    req.service_tier = Some(crate::ServiceTier::Flex);
    req.effort = Some(crate::Effort::None);
    req.deadline = Some(Duration::from_secs(4));
    req.history
        .push(json!({"type":"reasoning","encrypted_content":"opaque","extra":[null,1]}));
    let mut api = client();
    api.model = "fallback".into();
    let expected = concat!(
        r#"{"model":"fallback","text":{"verbosity":"high"},"max_output_tokens":512,"#,
        r#""service_tier":"flex","reasoning":{"effort":"none"},"#,
        r#""input":[{"role":"developer","content":"policy\n\"test\""},"#,
        r#"{"role":"user","content":"question"},"#,
        r#"{"type":"reasoning","encrypted_content":"opaque","extra":[null,1]}],"#,
        r#""tools":[{"type":"function","name":"bash"}],"parallel_tool_calls":false,"#,
        r#""store":false,"include":["reasoning.encrypted_content"],"stream":true}"#
    );
    assert_eq!(api.body(req).unwrap(), expected.as_bytes());
}

#[test]
fn replay_can_outgrow_reservation_and_still_checks_the_complete_body() {
    let marker = r#"synthetic-"quoted\marker"#;
    let api = Responses::new(Secret::new(marker).unwrap());
    let mut req = request(false);
    // Each NUL expands to six bytes, well beyond the capacity estimate.
    let text = "\0".repeat(16 * 1024);
    req.history
        .push(json!({"type":"function_call_output","call_id":"call-1","output":text}));
    let body = api.body(req.clone()).unwrap();
    assert_eq!(strict_json(&body).unwrap()["input"][2], req.history[1]);
    req.history[1]["output"] = format!("{text}{marker}").into();
    assert!(matches!(api.body(req), Err(Error::Api(_))));
}

#[test]
fn reject_ambiguous_or_incomplete() {
    for s in [
        r#"{"status":"failed","status":"completed","output":[]}"#,
        r#"{"status":"completed","output":[{"type":"x","extra":{"x":1,"\u0078":2}}]}"#,
        r#"{"status":"completed","output":[],"extra":NaN}"#,
        r#"{"status":"completed","output":[],"extra":1e999}"#,
        r#"{"status":"completed","output":[],"extra":"\ud800"}"#,
        r#"{"status":"completed"}"#,
    ] {
        assert!(decode_response(s.as_bytes()).is_err());
    }
    assert!(strict_json(&[34, 255, 34]).is_err());
    for bad in [json!(-1), json!(true), json!(null), json!(3.0), json!("1")] {
        assert!(
            validate(json!({"status":"completed","output":[],"usage":{"input_tokens":bad}}))
                .is_err()
        );
    }
    for item in [
        json!({}),
        json!(1),
        json!({"type":""}),
        json!({"type":"bad name"}),
        json!({"type":"compaction"}),
        json!({"type":"compaction","encrypted_content":" "}),
        json!({"type":"x","status":null}),
        json!({"type":"x","status":"failed"}),
    ] {
        assert!(validate(json!({"status":"completed","output":[item]})).is_err());
    }
    for field in ["error", "incomplete_details", "usage", "output", "status"] {
        let mut data = json!({"status":"completed","output":[]});
        data[field] = json!(false);
        assert!(validate(data).is_err());
    }
}

#[test]
fn malformed_streams_fail_before_completion() {
    for s in [
        "event: x\nevent: x\ndata: {}",
        "unexpected: x",
        "event: x\ndata: {\"type\":\"y\"}",
        r#"data: {"type":"response.output_text.delta","delta":1}"#,
        r#"data: {"type":"response.completed","response":{"status":"failed","output":[]}}"#,
        r#"data: {"type":"response.failed"}"#,
        r#"data: {"type":"error","type":"ok"}"#,
    ] {
        assert!(
            Stream::default()
                .push(format!("{s}\n\n").as_bytes(), |_| panic!())
                .is_err()
        );
    }
}

// An in-memory peer verifies the actual Hyper request; no DNS or real sockets.
async fn peer(mut channel: DuplexStream, status: u16, data: &str, local: bool) {
    let mut req = vec![];
    while !req.ends_with(b"\r\n\r\n") {
        req.push(channel.read_u8().await.unwrap());
    }
    let headers = String::from_utf8(req).unwrap().to_ascii_lowercase();
    assert!(headers.starts_with("post /v1/responses http/1.1\r\n"));
    if local {
        assert!(headers.contains("host: 127.0.0.1:18212\r\n"));
        assert!(!headers.contains("authorization:"));
    } else {
        assert!(headers.contains("host: api.openai.com\r\n"));
        assert!(headers.contains("authorization: bearer dummy-test-credential\r\n"));
    }
    let n: usize = headers
        .lines()
        .find_map(|s| s.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut buf = vec![0; n];
    channel.read_exact(&mut buf).await.unwrap();
    assert_eq!(strict_json(&buf).unwrap()["input"][0]["role"], "developer");
    let head = format!(
        "HTTP/1.1 {status} synthetic\r\nLocation: https://example.invalid/\r\nTransfer-Encoding: chunked\r\n\r\n"
    );
    channel.write_all(head.as_bytes()).await.unwrap();
    for b in data.bytes() {
        channel.write_all(&[49, 13, 10, b, 13, 10]).await.unwrap();
    }
    channel.write_all(b"0\r\n\r\n").await.unwrap();
}
async fn exchange(
    status: u16,
    data: &str,
    stream: bool,
    cancel: Cancellation,
    preview: Preview,
) -> Result<Response> {
    let (a, b) = duplex(32768);
    let api = client();
    let (response, _) = tokio::join!(
        api.exchange(
            request(stream),
            &cancel,
            preview,
            Duration::from_secs(2),
            async { Ok(a) }
        ),
        peer(b, status, data, false)
    );
    response
}
#[tokio::test]
async fn http_json_and_redacted_failures() {
    let good = exchange(
        200,
        r#"{"status":"completed","output":[]}"#,
        false,
        Cancellation::new(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(good, Response::default());
    for status in [201, 301, 401, 403, 404, 429, 500] {
        let err = exchange(status, "private-body", false, Cancellation::new(), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(&status.to_string()));
        assert!(!err.to_string().contains("private-body"));
    }
}

#[tokio::test]
async fn token_compaction_keeps_only_completed_opaque_items_for_stream_and_json() {
    let marker = json!({"type":"compaction","id":"cmp_fixture","encrypted_content":"opaque"});
    let completed = json!({"status":"completed", "output":[marker, {"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"done"}]}]});
    let body = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_item.added","item":{"type":"compaction","status":"in_progress"}}),
        json!({"type":"response.completed", "response":completed})
    );
    for (stream, data) in [(false, completed.to_string()), (true, body)] {
        let result = exchange(200, &data, stream, Cancellation::new(), None)
            .await
            .unwrap();
        assert_eq!(result.output[0], marker);
        assert_eq!(result.output.len(), 2);
    }
}

#[tokio::test]
async fn chunked_preview_only_canonical_replay_and_disconnect() {
    let text = Arc::new(Mutex::new(String::new()));
    let sink = text.clone();
    let data = format!(
        ": ping\r\n\r\nid: 1\nretry: 3\nevent: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\ndata: \"delta\":\"{}\"}}\r\n\r\n",
        '\u{1f680}'
    );
    let final_frame = r#"data: {"type":"response.function_call_arguments.delta","delta":"ignored"}

data: {"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","encrypted_content":"canonical"}]}}

"#;
    let response = exchange(
        200,
        &format!("{data}{final_frame}"),
        true,
        Cancellation::new(),
        Some(Arc::new(move |s| sink.lock().unwrap().push_str(s))),
    )
    .await
    .unwrap();
    assert_eq!(*text.lock().unwrap(), "\u{1f680}");
    assert_eq!(
        response.output,
        vec![json!({"type":"reasoning","encrypted_content":"canonical"})]
    );
    let ended = exchange(200, &data, true, Cancellation::new(), None).await;
    assert!(matches!(ended, Err(Error::ConnectionLost(_))));
}

#[tokio::test]
async fn no_preview_after_cancellation() {
    let token = Cancellation::new();
    let trigger = token.clone();
    let sink = Arc::new(move |text: &str| {
        assert_eq!(text, "first");
        trigger.cancel();
    });
    let data = r#"data: {"type":"response.output_text.delta","delta":"first"}

data: {"type":"response.output_text.delta","delta":"late"}

"#;
    let result = exchange(200, data, true, token, Some(sink)).await;
    assert!(matches!(result, Err(Error::Interrupted)));
}

#[tokio::test]
async fn before_connect_and_after_delayed_handshake() {
    let api = client();
    let token = Cancellation::new();
    let mut req = request(false);
    req.instructions.push_str("dummy-test-credential");
    let never = async { panic!("must not connect") };
    let result = api
        .exchange::<DuplexStream>(req, &token, None, REQUEST_DEADLINE, never)
        .await;
    assert!(matches!(result, Err(Error::Api(_))));
    let result = api
        .exchange::<DuplexStream>(
            request(false),
            &token,
            None,
            Duration::from_millis(20),
            std::future::pending(),
        )
        .await;
    assert!(matches!(result, Err(Error::ConnectionLost(_))));
    let (a, mut b) = duplex(4096);
    let delayed = async {
        tokio::task::yield_now().await;
        token.cancel();
        Ok(a)
    };
    let result = api
        .exchange(request(false), &token, None, REQUEST_DEADLINE, delayed)
        .await;
    assert!(matches!(result, Err(Error::Interrupted)));
    assert!(b.read_u8().await.is_err());
}

#[tokio::test]
async fn keepalives_do_not_extend_deadline_and_socket_drops() {
    let (a, mut b) = duplex(4096);
    let serve = async {
        let mut request = [0; 4096];
        assert_ne!(b.read(&mut request).await.unwrap(), 0);
        b.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        let mut sent = 0;
        while b.write_all(b"4\r\n: \n\n\r\n").await.is_ok() {
            sent += 1;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        sent
    };
    let api = client();
    let cancel = Cancellation::new();
    let request = api.exchange(
        request(true),
        &cancel,
        None,
        Duration::from_millis(100),
        async { Ok(a) },
    );
    let (result, sent) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(request, serve)
    })
    .await
    .unwrap();
    assert!(sent > 0);
    assert!(matches!(result,Err(Error::ConnectionLost(ref s)) if s.contains("deadline")));
}

#[tokio::test]
async fn basalt_pins_workers_and_omits_auth() {
    let (a, b) = duplex(32768);
    let api = Responses::basalt();
    let mut req = request(false);
    req.model = Some("worker-override".into());
    assert_eq!(
        strict_json(&api.body(req.clone()).unwrap()).unwrap()["model"],
        "qwen4"
    );
    let cancel = Cancellation::default();
    let (response, _) = tokio::join!(
        api.exchange(req, &cancel, None, Duration::from_secs(2), async { Ok(a) }),
        peer(b, 200, r#"{"status":"completed","output":[]}"#, true)
    );
    response.unwrap();
}

#[test]
fn basalt_uses_only_its_own_advertised_window() {
    for (row, expected) in [
        (json!({"id":"qwen4","context_length":32768}), Some(32768)),
        (json!({"id":"qwen4","meta":{"n_ctx":8192}}), Some(8192)),
        (json!({"id":"qwen4","context_length":0}), None),
        (json!({"id":"another","context_length":32768}), None),
    ] {
        assert_eq!(advertised_window(&json!({"data":[row]})), expected);
    }
    let api = Responses::basalt();
    *api.window.lock().unwrap() = Some((Instant::now(), 16384));
    assert_eq!(api.local_window(), Some(16384));
    assert_eq!(client().local_window(), None);
    assert_eq!(client().local_tokens(&request(false)), None);
}

#[tokio::test]
async fn basalt_only_retries_structured_context_rejections() {
    for (status, code, overflow) in [
        (400, "context_length_exceeded", true),
        (413, "exceed_context_size_error", true),
        (400, "bad_parameters", false),
        (500, "context_length_exceeded", false),
    ] {
        let api = Responses::basalt();
        let cancel = Cancellation::default();
        let (a, b) = duplex(32768);
        let detail = json!({"error":{"code":code,"message":"private"}}).to_string();
        let (response, _) = tokio::join!(
            api.exchange(
                request(false),
                &cancel,
                None,
                Duration::from_secs(2),
                async { Ok(a) }
            ),
            peer(b, status, &detail, true)
        );
        let error = response.unwrap_err();
        assert!(!error.to_string().contains("private"));
        assert_eq!(
            matches!(error, Error::Rejected("context_length_exceeded", _)),
            overflow
        );
    }
}
