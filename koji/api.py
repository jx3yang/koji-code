"""Stateless Responses API transport. One HTTPS request per model step."""

from contextlib import closing
from http.client import HTTPException, HTTPSConnection
import json


class ApiError(RuntimeError):
    """An error safe to show without exposing the request or response body."""


class Responses:
    def __init__(self, api_key: str, model: str = "gpt-6.3-astra"):
        key = api_key.strip()
        if not key or not all("!" <= ch <= "~" for ch in key):
            raise ApiError("Missing or invalid OpenAI API key.")
        self._key = key
        self.model = model

    def create(self, instructions: str, items: list, tools: list) -> dict:
        # Keep the complete output array for replay, including encrypted reasoning.
        body = json.dumps({
            "model": self.model,
            "instructions": instructions,
            "input": items,
            "tools": tools,
            "parallel_tool_calls": False,
            "store": False,
            "include": ["reasoning.encrypted_content"],
            "stream": False,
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
                    data = json.load(response)
        except (OSError, HTTPException):
            raise ApiError("OpenAI connection failed. The request may have been processed.") from None
        except (ValueError, RecursionError):
            raise ApiError("OpenAI returned invalid JSON.") from None

        if not isinstance(data, dict) or data.get("status") != "completed":
            raise ApiError("OpenAI did not complete the response.")
        output = data.get("output")
        if not isinstance(output, list) or not all(isinstance(item, dict) for item in output):
            raise ApiError("OpenAI returned invalid output.")
        return data
