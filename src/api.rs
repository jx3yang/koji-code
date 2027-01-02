//! One direct HTTP/1.1 connection per request. No proxy discovery, redirects or retries.
use crate::{
    Cancellation, Error, Preview, RequestSpec, Response, Result, Secret, Transport, Usage,
    sse::Stream,
};
use http_body_util::{BodyExt, Full};
use hyper::{Request, StatusCode, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, MapAccess, SeqAccess, Visitor},
    ser::SerializeSeq,
};
use serde_json::Value;
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::Instant,
};
use tokio_native_tls::{TlsConnector, TlsStream, native_tls};

pub const DEFAULT_MODEL: &str = "gpt-6.3-astra";
/// The server counts rendered context, not cumulative usage or JSON bytes.
/// https://developers.openai.com/api/docs/models/gpt-6.3-astra
pub struct ContextLimits {
    pub context_window: u32,
    pub compact_at: u32,
}

pub fn context_limits(model: &str) -> Option<ContextLimits> {
    // Avoid sending unsupported parameters to custom models or Basalt.
    if model != DEFAULT_MODEL {
        let date = model.strip_prefix(DEFAULT_MODEL)?.strip_prefix('-')?;
        if date.len() != 10
            || !date.bytes().enumerate().all(|(i, byte)| {
                if matches!(i, 4 | 7) {
                    byte == b'-'
                } else {
                    byte.is_ascii_digit()
                }
            })
        {
            return None;
        }
    }
    Some(ContextLimits {
        context_window: 1_050_000,
        compact_at: 250_000,
    })
}

pub const REQUEST_DEADLINE: Duration = Duration::from_secs(180);
pub const BASALT: &str = "127.0.0.1:18212";
const HOST: &str = "api.openai.com";

#[derive(Clone)]
pub struct Responses {
    key: Option<Secret>,
    window: std::sync::Arc<std::sync::Mutex<Option<(Instant, usize)>>>,
    pub model: String,
}

// Keep the developer prefix out of saved history and serialize replay in place.
struct Input<'a> {
    instructions: &'a str,
    history: &'a [Value],
}

impl Serialize for Input<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Developer<'a> {
            role: &'static str,
            content: &'a str,
        }
        let mut seq = serializer.serialize_seq(Some(self.history.len() + 1))?;
        seq.serialize_element(&Developer {
            role: "developer",
            content: self.instructions,
        })?;
        for item in self.history {
            seq.serialize_element(item)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct Text {
    verbosity: crate::Verbosity,
}

#[derive(Serialize)]
struct Reasoning {
    effort: crate::Effort,
}

#[derive(Serialize)]
struct Compaction {
    #[serde(rename = "type")]
    kind: &'static str,
    compact_threshold: u32,
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    text: Text,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<crate::ServiceTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Reasoning>,
    input: Input<'a>,
    tools: &'a [Value],
    parallel_tool_calls: bool,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_management: Option<[Compaction; 1]>,
    include: [&'static str; 1],
    stream: bool,
}

// Walk the replay structure without scanning the bytes of tool logs or images.
fn string_bytes(value: &Value) -> usize {
    match value {
        Value::String(s) => s.len(),
        Value::Array(items) => items.iter().map(string_bytes).sum(),
        Value::Object(obj) => obj.values().map(string_bytes).sum(),
        _ => 0,
    }
}

impl Responses {
    pub fn new(key: Secret) -> Self {
        Self {
            key: Some(key),
            window: Default::default(),
            model: DEFAULT_MODEL.to_owned(),
        }
    }

    pub fn basalt() -> Self {
        Self {
            key: None,
            window: Default::default(),
            model: "qwen4".into(),
        }
    }

    pub fn body(&self, req: RequestSpec) -> Result<Vec<u8>> {
        let model = if self.key.is_none() {
            "qwen4"
        } else {
            req.model
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.model)
        };
        let data = Body {
            model,
            context_management: context_limits(model).map(|limits| {
                [Compaction {
                    kind: "compaction",
                    compact_threshold: limits.compact_at,
                }]
            }),
            text: Text {
                verbosity: req.verbosity.unwrap_or(crate::Verbosity::Low),
            },
            max_output_tokens: req.max_output_tokens,
            service_tier: req.service_tier,
            reasoning: req.effort.map(|effort| Reasoning { effort }),
            input: Input {
                instructions: &req.instructions,
                history: &req.history,
            },
            tools: &req.tools,
            parallel_tool_calls: false,
            store: false,
            include: ["reasoning.encrypted_content"],
            stream: req.stream,
        };
        // Leave 4 KiB for policy/tools and 25% for keys and escaping. This avoids
        // a late reallocation on large replays; it is a hint, never a size limit.
        let replay = req.history.iter().map(string_bytes).sum::<usize>();
        let mut bytes = Vec::with_capacity(4096 + replay + replay / 4);
        let encode_error = || Error::Api("Could not encode request.".into());
        serde_json::to_writer(&mut bytes, &data).map_err(|_| encode_error())?;
        let text = std::str::from_utf8(&bytes).map_err(|_| encode_error())?;
        if self.key.as_ref().is_some_and(|key| key.in_json(text)) {
            return Err(Error::Api(
                "Request stopped because its content includes the configured API key.".into(),
            ));
        }
        Ok(bytes)
    }

    pub async fn create_async(
        &self,
        req: RequestSpec,
        cancel: Cancellation,
        preview: Preview,
    ) -> Result<Response> {
        let deadline = req.deadline.unwrap_or(REQUEST_DEADLINE);
        if self.key.is_none() {
            return self
                .exchange(req, &cancel, preview, deadline, async {
                    TcpStream::connect(BASALT).await.map_err(|_| {
                        Error::ConnectionLost(format!(
                            "Cannot reach Basalt on {BASALT}. Start the local server first."
                        ))
                    })
                })
                .await;
        }
        self.exchange(req, &cancel, preview, deadline, connect())
            .await
    }

    async fn exchange<I>(
        &self,
        req: RequestSpec,
        cancel: &Cancellation,
        preview: Preview,
        limit: Duration,
        connection: impl Future<Output = Result<I>>,
    ) -> Result<Response>
    where
        I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let deadline = Instant::now() + limit;
        let check = || {
            if cancel.is_cancelled() {
                Err(Error::Interrupted)
            } else if Instant::now() >= deadline {
                Err(expired())
            } else {
                Ok(())
            }
        };
        let work = async {
            let streaming = req.stream;
            let body = self.body(req)?;
            check()?;
            let io = connection.await?;
            let (mut tx, conn) = http1::handshake(TokioIo::new(io)).await.map_err(lost)?;
            let builder = Request::post("/v1/responses");
            let builder = if let Some(key) = &self.key {
                builder
                    .header("Host", HOST)
                    .header("Authorization", format!("Bearer {}", key.expose()))
            } else {
                builder.header("Host", BASALT)
            };
            let mut request = builder
                .header("Content-Type", "application/json")
                .body(Full::new(Bytes::from(body)))
                .map_err(lost)?;
            if let Some(header) = request.headers_mut().get_mut("authorization") {
                header.set_sensitive(true);
            }
            // Drive the socket inline. Abandoning the future also drops the connection,
            // including if interrupted mid-handshake or while consuming a live stream.
            let receive = async {
                check()?;
                let response = tx.send_request(request).await.map_err(lost)?;
                if response.status() != StatusCode::OK {
                    let status = response.status();
                    let local_context = self.local() && matches!(status.as_u16(), 400 | 413 | 422);
                    let mut detail = Vec::new();
                    if local_context || (!self.local() && status.as_u16() == 429) {
                        let mut body = response.into_body();
                        while let Some(Ok(frame)) = body.frame().await {
                            check()?;
                            if let Some(data) = frame.data_ref() {
                                if detail.len() + data.len() > 16384 {
                                    detail.clear();
                                    break;
                                }
                                detail.extend_from_slice(data);
                            }
                        }
                    }
                    if self.local() {
                        let code = serde_json::from_slice::<Value>(&detail).unwrap_or_default();
                        if local_context
                            && matches!(
                                code["error"]["code"]
                                    .as_str()
                                    .or_else(|| code["error"]["type"].as_str()),
                                Some("context_length_exceeded" | "exceed_context_size_error")
                            )
                        {
                            // Basalt may have restarted with a smaller context.
                            if let Ok(mut cache) = self.window.lock() {
                                *cache = None;
                            }
                            return Err(Error::Rejected(
                                "context_length_exceeded",
                                "Basalt rejected the request because it exceeded the context window."
                                    .into(),
                            ));
                        }
                        return Err(Error::Api(format!(
                            "Local Basalt returned HTTP {}. Check the server log.",
                            status.as_u16()
                        )));
                    }
                    return Err(rejected(status, &detail));
                }
                let mut body = response.into_body();
                let mut bytes = Vec::new();
                let mut events = Stream::default();
                while let Some(frame) = body.frame().await {
                    check()?;
                    let Ok(chunk) = frame.map_err(lost)?.into_data() else {
                        continue;
                    };
                    if streaming {
                        if let Some(done) = events.push(&chunk, |delta| {
                            check()?;
                            if let Some(sink) = &preview {
                                sink(delta);
                            }
                            Ok(())
                        })? {
                            return Ok(done);
                        }
                    } else {
                        bytes.extend_from_slice(&chunk);
                    }
                }
                if streaming {
                    return Err(Error::ConnectionLost(
                        "Model server stream ended before completion.".into(),
                    ));
                }
                decode_response(&bytes)
            };
            tokio::pin!(receive);
            tokio::select! {
                biased;
                response = &mut receive => response,
                // Hyper may finish with the last body frame still in its channel.
                _ = conn => receive.await,
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Interrupted),
            _ = tokio::time::sleep_until(deadline) => Err(expired()),
            result = work => { check()?; result }
        }
    }
}

// Optional loopback-only probes. No credentials, proxy, redirects or generation.
// Failure leaves budgeting to the offline estimator. Bound both time and bytes.
fn basalt_probe(builder: hyper::http::request::Builder, bytes: Vec<u8>) -> Option<Value> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return None;
    }
    let request = builder
        .header("Host", BASALT)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(1), async {
            let io = TcpStream::connect(BASALT).await.ok()?;
            let (mut tx, conn) = http1::handshake(TokioIo::new(io)).await.ok()?;
            tokio::spawn(conn);
            let response = tx.send_request(request).await.ok()?;
            if response.status() != StatusCode::OK {
                return None;
            }
            let mut body = response.into_body();
            let mut data = Vec::new();
            while let Some(frame) = body.frame().await {
                if let Some(chunk) = frame.ok()?.data_ref() {
                    if data.len() + chunk.len() > 2 * 1024 * 1024 {
                        return None;
                    }
                    data.extend_from_slice(chunk);
                }
            }
            serde_json::from_slice(&data).ok()
        })
        .await
        .ok()
        .flatten()
    })
}

fn advertised_window(models: &Value) -> Option<usize> {
    let model = models["data"]
        .as_array()?
        .iter()
        .find(|row| row["id"] == "qwen4")?;
    let window = model["context_length"]
        .as_u64()
        .or_else(|| model["meta"]["n_ctx"].as_u64())?;
    (1..=1_048_576).contains(&window).then_some(window as usize)
}

impl Transport for Responses {
    fn local(&self) -> bool {
        self.key.is_none()
    }

    fn local_window(&self) -> Option<usize> {
        if !self.local() {
            return None;
        }
        if let Some((when, window)) = self.window.lock().ok().and_then(|value| *value)
            && when.elapsed() < Duration::from_secs(15)
        {
            return Some(window);
        }
        let window = basalt_probe(Request::get("/v1/models"), Vec::new())
            .as_ref()
            .and_then(advertised_window)
            .unwrap_or(8192);
        if let Ok(mut cache) = self.window.lock() {
            *cache = Some((Instant::now(), window));
        }
        Some(window)
    }

    fn local_tokens(&self, req: &RequestSpec) -> Option<usize> {
        if !self.local() {
            return None;
        }
        // /tokenize accepts raw text, not Responses templates. Include JSON
        // structure and tools in this estimate and keep a separate safety margin.
        let input = Input {
            instructions: &req.instructions,
            history: &req.history,
        };
        let text = serde_json::to_string(&(input, &req.tools)).ok()?;
        if text.len() > 512 * 1024 {
            return None;
        }
        let bytes =
            serde_json::to_vec(&serde_json::json!({"content":text,"parse_special":false})).ok()?;
        let data = basalt_probe(Request::post("/tokenize"), bytes)?;
        let tokens = data["tokens"].as_array()?;
        (!tokens.is_empty() && tokens.iter().all(Value::is_u64)).then_some(tokens.len())
    }

    fn create(&self, req: RequestSpec, cancel: Cancellation, preview: Preview) -> Result<Response> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(lost)?;
        let result = runtime.block_on(self.create_async(req, cancel, preview));
        // Never join an abandoned blocking resolver.
        runtime.shutdown_background();
        result
    }
}

async fn connect() -> Result<TlsStream<TcpStream>> {
    let tcp = TcpStream::connect((HOST, 443)).await.map_err(lost)?;
    let tls = TlsConnector::from(native_tls::TlsConnector::new().map_err(lost)?);
    tls.connect(HOST, tcp).await.map_err(lost)
}

fn lost<T>(_: T) -> Error {
    Error::ConnectionLost(
        "Model server connection failed. The request may have been processed.".into(),
    )
}
fn expired() -> Error {
    Error::ConnectionLost(
        "Model server request deadline exceeded. The request may have been processed.".into(),
    )
}
#[test]
fn sanitized_rejections() {
    for (code, reason) in [
        ("credit_balance_exhausted", "credits"),
        ("insufficient_quota", "quota"),
        ("rate_limit_exceeded", "rate_limit"),
        ("unknown", "http_429"),
    ] {
        let body = serde_json::json!({"error":{"code":code,"message":"private"}}).to_string();
        let err = rejected(StatusCode::TOO_MANY_REQUESTS, body.as_bytes());
        assert!(!err.to_string().contains("private"));
        assert!(matches!(err,Error::Rejected(tag,_) if tag==reason));
    }
}

fn rejected(status: StatusCode, detail: &[u8]) -> Error {
    let reason = match status.as_u16() {
        429 => match serde_json::from_slice::<Value>(detail).unwrap_or_default()["error"]["code"]
            .as_str()
        {
            Some("credit_balance_exhausted") => {
                return Error::Rejected("credits", "OpenAI API credits exhausted.".into());
            }
            Some("insufficient_quota") => {
                return Error::Rejected(
                    "quota",
                    "OpenAI API quota exceeded. Check billing and spending limits.".into(),
                );
            }
            Some("rate_limit_exceeded") => {
                return Error::Rejected("rate_limit", "OpenAI request rate limit reached.".into());
            }
            _ => "http_429",
        },
        401 => "auth",
        403 => "access",
        404 => "model",
        500..=599 => "server",
        _ => "api",
    };
    let hint = match status.as_u16() {
        401 => "Check the API key.",
        403 => "Check project permissions and model access.",
        404 => "Check the model name and access.",
        429 => "Check API credits and rate limits.",
        _ => "Request rejected or service unavailable.",
    };
    Error::Rejected(
        reason,
        format!("OpenAI API returned HTTP {}. {hint}", status.as_u16()),
    )
}

// serde_json::Value normally silently overwrites duplicate object fields.
struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Strict;
        impl<'de> Visitor<'de> for Strict {
            type Value = Unique;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_unit<E>(self) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_bool<E>(self, v: bool) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_i64<E>(self, v: i64) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Unique, E> {
                if !v.is_finite() {
                    return Err(E::custom("invalid number"));
                }
                Ok(Unique(v.into()))
            }
            fn visit_str<E>(self, v: &str) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut items = Vec::new();
                while let Some(Unique(x)) = seq.next_element()? {
                    items.push(x);
                }
                Ok(Unique(Value::Array(items)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut obj = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if obj.contains_key(&key) {
                        return Err(de::Error::custom("duplicate field"));
                    }
                    obj.insert(key, map.next_value::<Unique>()?.0);
                }
                Ok(Unique(Value::Object(obj)))
            }
        }
        d.deserialize_any(Strict)
    }
}

pub fn strict_json(data: &[u8]) -> Result<Value> {
    serde_json::from_slice::<Unique>(data)
        .map(|v| v.0)
        .map_err(|_| Error::Api("Model server returned invalid JSON.".into()))
}

pub fn decode_response(data: &[u8]) -> Result<Response> {
    validate(strict_json(data)?)
}

pub(crate) fn valid_type(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

pub(crate) fn is_compaction(item: &Value) -> bool {
    item["type"] == "compaction"
        && item["encrypted_content"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
}

pub(crate) fn validate(mut data: Value) -> Result<Response> {
    if data["status"] != "completed"
        || !data["error"].is_null()
        || !data["incomplete_details"].is_null()
    {
        return Err(Error::Api(
            "Model server did not complete the response.".into(),
        ));
    }
    let usage = match data.get("usage") {
        None | Some(Value::Null) => Usage::default(),
        Some(Value::Object(map)) => {
            let count = |key: &str| {
                map.get(key)
                    .map_or(Some(0), Value::as_u64)
                    .ok_or_else(|| Error::Api("Model server returned invalid token count.".into()))
            };
            Usage {
                input_tokens: count("input_tokens")?,
                output_tokens: count("output_tokens")?,
            }
        }
        _ => return Err(Error::Api("Model server returned invalid usage.".into())),
    };
    let Value::Array(output) = data["output"].take() else {
        return Err(Error::Api("Model server returned invalid output.".into()));
    };
    for item in &output {
        if item["type"] == "compaction" && !is_compaction(item) {
            return Err(Error::Api("Invalid context compaction item.".into()));
        }
        if !item["type"].as_str().is_some_and(valid_type)
            || item.get("status").is_some_and(|s| s != "completed")
        {
            return Err(Error::Api(
                "Model server returned invalid or incomplete output.".into(),
            ));
        }
    }
    Ok(Response { output, usage })
}

#[cfg(test)]
#[path = "api_tests.rs"]
mod tests;
