"""Stateless Responses API transport. One HTTPS request per model step."""

from contextlib import closing
from http.client import HTTPException, HTTPSConnection
import json
import re


class ApiError(RuntimeError):
    """An error safe to show without exposing the request or response body."""


def _unique_object(pairs):
    # Don't allow a second type/status field to hide a failure.
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ApiError("Duplicate field in OpenAI response.")
    return obj


def _invalid_constant(value):
    raise ApiError("Invalid number in OpenAI response.")


def _decode(payload):
    return json.loads(payload, object_pairs_hook=_unique_object, parse_constant=_invalid_constant)


def _valid_type(kind):
    return isinstance(kind, str) and re.fullmatch(r"[a-zA-Z0-9_.-]+", kind)


def _events(response):
    """Decode blank-line-terminated SSE events, not HTTP chunks."""
    name = None
    lines = []
    for raw in response:
        line = raw.decode("utf-8").removesuffix("\n").removesuffix("\r")
        if line:
            field, _, value = line.partition(":")
            if field == "data":
                lines.append(value.removeprefix(" "))
            elif field == "event" and name is None:
                name = value.removeprefix(" ")
            elif field not in ("", "id", "retry"):
                raise ApiError("Invalid OpenAI stream field.")
            continue
        if not lines and name is None:  # comments and keepalives
            continue
        event = _decode("\n".join(lines))
        kind = event.get("type") if isinstance(event, dict) else None
        if not _valid_type(kind) or name not in (None, kind):
            raise ApiError("Invalid OpenAI stream event.")
        yield event
        name = None
        lines.clear()
    raise ApiError("OpenAI stream ended before completion.")


def _stream(response, on_text):
    # Previews are speculative. Never build replay items or calls from deltas.
    for event in _events(response):
        kind = event["type"]
        if kind == "response.completed":
            return event.get("response")
        if kind in ("error", "response.error", "response.failed", "response.incomplete", "response.cancelled"):
            raise ApiError("OpenAI did not complete the response.")
        if kind == "response.output_text.delta":
            delta = event.get("delta")
            if not isinstance(delta, str):
                raise ApiError("Invalid OpenAI text delta.")
            delta.encode("utf-8")  # Reject unpaired JSON surrogates before preview.
            on_text(delta)


class Responses:
    def __init__(self, api_key: str, model: str = "gpt-6.3-astra"):
        key = api_key.strip()
        if not key or not all("!" <= ch <= "~" for ch in key):
            raise ApiError("Missing or invalid OpenAI API key.")
        self._key = key
        self.model = model

    def create(self, instructions: str, items: list, tools: list, *, model=None, effort=None,
               on_text=None) -> dict:
        """Optionally preview text synchronously; only the return value is authoritative."""
        # Keep the complete output array for replay, including encrypted reasoning.
        body = json.dumps({
            "model": model or self.model,
            **({"reasoning": {"effort": effort}} if effort else {}),
            "instructions": instructions,
            "input": items,
            "tools": tools,
            "parallel_tool_calls": False,
            "store": False,
            "include": ["reasoning.encrypted_content"],
            "stream": on_text is not None,
        }).encode()
        if self._key.encode() in body:
            raise ApiError("Request stopped because its content includes the configured API key.")
        headers = {
            "Authorization": f"Bearer {self._key}",
            "Content-Type": "application/json",
        }
        try:
            # A fixed origin and no redirects keep credentials on api.openai.com.
            with closing(HTTPSConnection("api.openai.com", timeout=600)) as connection:
                connection.request("POST", "/v1/responses", body, headers)
                with connection.getresponse() as response:
                    if response.status != 200:
                        hint = {
                            401: "Check the API key.",
                            403: "Check project permissions and model access.",
                            404: "Check the model name and access.",
                            429: "Check API credits and rate limits.",
                        }.get(response.status, "Request rejected or service unavailable.")
                        raise ApiError(f"OpenAI API returned HTTP {response.status}. {hint}")
                    data = _decode(response.read()) if on_text is None else _stream(response, on_text)
        except (OSError, HTTPException):
            raise ApiError("OpenAI connection failed. The request may have been processed.") from None
        except (ValueError, RecursionError):
            raise ApiError("OpenAI returned invalid JSON.") from None

        if (not isinstance(data, dict) or data.get("status") != "completed"
                or data.get("error") is not None or data.get("incomplete_details") is not None):
            raise ApiError("OpenAI did not complete the response.")
        usage = data.get("usage")
        if usage is not None:
            if not isinstance(usage, dict):
                raise ApiError("OpenAI returned invalid usage.")
            for key in ("input_tokens", "output_tokens"):
                count = usage.get(key, 0)
                if type(count) is not int or count < 0:
                    raise ApiError("OpenAI returned invalid token count.")
        output = data.get("output")
        if not isinstance(output, list):
            raise ApiError("OpenAI returned invalid output.")
        for item in output:
            if (not isinstance(item, dict) or not _valid_type(item.get("type"))
                    or item.get("status", "completed") != "completed"):
                raise ApiError("OpenAI returned invalid or incomplete output.")
        return data
