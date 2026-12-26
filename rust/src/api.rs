//! One direct HTTP/1.1 connection per request. No proxy discovery, redirects or retries.
use crate::{
    Cancellation, Error, Preview, RequestSpec, Response, Result, Secret, Transport, Usage,
    sse::Stream,
};
use http_body_util::{BodyExt, Full};
use hyper::{Request, StatusCode, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::Instant,
};
use tokio_native_tls::{TlsConnector, TlsStream, native_tls};

pub const DEFAULT_MODEL: &str = "gpt-6.3-astra";
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(180);
const HOST: &str = "api.openai.com";

#[derive(Clone)]
pub struct Responses {
    key: Secret,
    pub model: String,
}

impl Responses {
    pub fn new(key: Secret) -> Self {
        Self {
            key,
            model: DEFAULT_MODEL.to_owned(),
        }
    }

    pub fn body(&self, req: RequestSpec) -> Result<Vec<u8>> {
        let mut data = json!({
            "model":req.model.filter(|s| !s.is_empty()).as_ref().unwrap_or(&self.model),
            "text":{"verbosity":req.verbosity.unwrap_or(crate::Verbosity::Low)}
        });
        if let Some(tokens) = req.max_output_tokens {
            data["max_output_tokens"] = tokens.into();
        }
        if let Some(tier) = req.service_tier {
            data["service_tier"] = tier.as_str().into();
        }
        if let Some(effort) = req.effort {
            data["reasoning"] = json!({"effort":effort});
        }
        let mut input = Vec::with_capacity(req.history.len() + 1);
        input.push(json!({"role":"developer","content":req.instructions}));
        input.extend(req.history);
        data["input"] = Value::Array(input);
        data["tools"] = Value::Array(req.tools);
        data["parallel_tool_calls"] = false.into();
        data["store"] = false.into();
        data["include"] = json!(["reasoning.encrypted_content"]);
        data["stream"] = req.stream.into();
        let text = data.to_string();
        if self.key.in_json(&text) {
            return Err(Error::Api(
                "Request stopped because its content includes the configured API key.".into(),
            ));
        }
        Ok(text.into_bytes())
    }

    pub async fn create_async(
        &self,
        req: RequestSpec,
        cancel: Cancellation,
        preview: Preview,
    ) -> Result<Response> {
        let deadline = req.deadline.unwrap_or(REQUEST_DEADLINE);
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
            let mut request = Request::post("/v1/responses")
                .header("Host", HOST)
                .header("Authorization", format!("Bearer {}", self.key.expose()))
                .header("Content-Type", "application/json")
                .body(Full::new(Bytes::from(body)))
                .map_err(lost)?;
            request
                .headers_mut()
                .get_mut("authorization")
                .expect("header set above")
                .set_sensitive(true);
            // Drive the socket inline. Abandoning the future also drops the connection,
            // including if interrupted mid-handshake or while consuming a live stream.
            let receive = async {
                check()?;
                let response = tx.send_request(request).await.map_err(lost)?;
                if response.status() != StatusCode::OK {
                    return Err(rejected(response.status()));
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
                        "OpenAI stream ended before completion.".into(),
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

impl Transport for Responses {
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
    Error::ConnectionLost("OpenAI connection failed. The request may have been processed.".into())
}
fn expired() -> Error {
    Error::ConnectionLost(
        "OpenAI request deadline exceeded. The request may have been processed.".into(),
    )
}
fn rejected(status: StatusCode) -> Error {
    let hint = match status.as_u16() {
        401 => "Check the API key.",
        403 => "Check project permissions and model access.",
        404 => "Check the model name and access.",
        429 => "Check API credits and rate limits.",
        _ => "Request rejected or service unavailable.",
    };
    Error::Api(format!(
        "OpenAI API returned HTTP {}. {hint}",
        status.as_u16()
    ))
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
        .map_err(|_| Error::Api("OpenAI returned invalid JSON.".into()))
}

pub fn decode_response(data: &[u8]) -> Result<Response> {
    validate(strict_json(data)?)
}

pub(crate) fn valid_type(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

pub(crate) fn validate(mut data: Value) -> Result<Response> {
    if data["status"] != "completed"
        || !data["error"].is_null()
        || !data["incomplete_details"].is_null()
    {
        return Err(Error::Api("OpenAI did not complete the response.".into()));
    }
    let usage = match data.get("usage") {
        None | Some(Value::Null) => Usage::default(),
        Some(Value::Object(map)) => {
            let count = |key: &str| {
                map.get(key)
                    .map_or(Some(0), Value::as_u64)
                    .ok_or_else(|| Error::Api("OpenAI returned invalid token count.".into()))
            };
            Usage {
                input_tokens: count("input_tokens")?,
                output_tokens: count("output_tokens")?,
            }
        }
        _ => return Err(Error::Api("OpenAI returned invalid usage.".into())),
    };
    let Value::Array(output) = data["output"].take() else {
        return Err(Error::Api("OpenAI returned invalid output.".into()));
    };
    for item in &output {
        if !item["type"].as_str().is_some_and(valid_type)
            || item.get("status").is_some_and(|s| s != "completed")
        {
            return Err(Error::Api(
                "OpenAI returned invalid or incomplete output.".into(),
            ));
        }
    }
    Ok(Response { output, usage })
}

#[cfg(test)]
#[path = "api_tests.rs"]
mod tests;
