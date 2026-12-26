use crate::{
    Error, Response, Result,
    api::{strict_json, valid_type, validate},
};

/// Frame by blank lines, not HTTP chunks. Preserve partial UTF-8 until LF.
#[derive(Default)]
pub(crate) struct Stream {
    pending: Vec<u8>,
    name: Option<String>,
    lines: Vec<String>,
}

impl Stream {
    pub(crate) fn push(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<Option<Response>> {
        for piece in bytes.split_inclusive(|b| *b == b'\n') {
            self.pending.extend_from_slice(piece);
            if !piece.ends_with(b"\n") {
                continue;
            }
            self.pending.pop();
            let raw = std::str::from_utf8(&self.pending)
                .map_err(|_| Error::Api("Invalid UTF-8 in OpenAI stream.".into()))?;
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if !line.is_empty() {
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "data" => self.lines.push(value.to_owned()),
                    "event" if self.name.is_none() => self.name = Some(value.to_owned()),
                    "" | "id" | "retry" => (),
                    _ => return Err(Error::Api("Invalid OpenAI stream field.".into())),
                }
            } else if !self.lines.is_empty() || self.name.is_some() {
                let mut event = strict_json(self.lines.join("\n").as_bytes())?;
                self.lines.clear();
                let kind = event["type"].as_str().unwrap_or("");
                if !valid_type(kind) || self.name.take().is_some_and(|n| n != kind) {
                    return Err(Error::Api("Invalid OpenAI stream event.".into()));
                }
                match kind {
                    "response.completed" => return validate(event["response"].take()).map(Some),
                    "error"
                    | "response.error"
                    | "response.failed"
                    | "response.incomplete"
                    | "response.cancelled" => {
                        return Err(Error::Api("OpenAI did not complete the response.".into()));
                    }
                    "response.output_text.delta" => emit(
                        event["delta"]
                            .as_str()
                            .ok_or_else(|| Error::Api("Invalid OpenAI text delta.".into()))?,
                    )?,
                    _ => (),
                }
            }
            self.pending.clear();
        }
        Ok(None)
    }
}
