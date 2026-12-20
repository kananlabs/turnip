#!/usr/bin/env python3
"""A minimal mock OpenAI-compatible server for exercising turnip end to end.

Serves GET /v1/models and POST /v1/chat/completions (SSE). The first
response of a conversation asks the model to run `bash(echo ...)`;
the second, seeing the tool result, answers in text.
"""
import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer


def last_user_text(body, field):
    for item in reversed(body.get(field, [])):
        if not isinstance(item, dict) or item.get("role") != "user":
            continue
        content = item.get("content")
        if isinstance(content, str):
            return content
        if isinstance(content, list):
            return " ".join(
                str(part.get("text", ""))
                for part in content
                if isinstance(part, dict)
            )
        return ""
    return ""


def turn_command(body, field):
    if "slow" in last_user_text(body, field):
        return "sleep 5"
    return "echo hello-from-tool"


def sse_chunk(delta=None, finish=None, usage=None):
    chunk = {"id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "mock-1"}
    if delta is not None or finish is not None:
        chunk["choices"] = [{"index": 0, "delta": delta or {}, "finish_reason": finish}]
    else:
        chunk["choices"] = []
    if usage is not None:
        chunk["usage"] = usage
    return f"data: {json.dumps(chunk)}\n\n"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def _send_json(self, code, payload):
        body = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.startswith("/v1/models"):
            self._send_json(200, {"data": [{"id": "mock-1", "description": "Mock model"}]})
        else:
            self._send_json(404, {"error": {"message": "not found"}})

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        body = json.loads(self.rfile.read(length) or b"{}")
        if self.path.startswith("/v1/responses"):
            self._handle_responses(body)
            return
        if not self.path.startswith("/v1/chat/completions"):
            self._send_json(404, {"error": {"message": "not found"}})
            return
        saw_tool_result = any(m.get("role") == "tool" for m in body.get("messages", []))
        command = turn_command(body, "messages")

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def emit(line):
            self.wfile.write(line.encode())
            self.wfile.flush()

        usage = {
            "prompt_tokens": 111,
            "completion_tokens": 7,
            "total_tokens": 118,
            "prompt_tokens_details": {"cached_tokens": 20},
        }
        if not saw_tool_result:
            # Ask for a bash tool call, streamed in pieces.
            emit(sse_chunk({"tool_calls": [{
                "index": 0,
                "id": "call_1",
                "type": "function",
                "function": {"name": "bash", "arguments": ""},
            }]}))
            emit(sse_chunk({"tool_calls": [{
                "index": 0,
                "function": {"arguments": json.dumps({"command": command})},
            }]}))
            emit(sse_chunk(delta={}, finish="tool_calls"))
            emit(sse_chunk(usage=usage))
            emit("data: [DONE]\n\n")
        else:
            emit(sse_chunk({"reasoning_content": "pondering the tool result"}))
            for text in ["The tool said: ", "hello-from-tool", ". Done."]:
                emit(sse_chunk({"content": text}))
            emit(sse_chunk(delta={}, finish="stop"))
            emit(sse_chunk(usage=usage))
            emit("data: [DONE]\n\n")

    def _handle_responses(self, body):
        saw_tool_result = any(
            isinstance(item, dict) and item.get("type") == "function_call_output"
            for item in body.get("input", [])
        )
        command = turn_command(body, "input")
        arguments = json.dumps({"command": command})
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def emit(event):
            self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
            self.wfile.flush()

        usage = {
            "input_tokens": 111,
            "output_tokens": 7,
            "input_tokens_details": {"cached_tokens": 20},
        }
        if not body.get("tools"):
            emit({"type": "response.created", "response": {"id": "resp_summary", "model": "mock-1"}})
            emit({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "message", "id": "msg_summary", "role": "assistant", "content": []},
            })
            emit({
                "type": "response.output_text.delta",
                "output_index": 0,
                "delta": "Compacted summary.",
            })
            emit({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "id": "msg_summary",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "Compacted summary."}],
                },
            })
            emit({
                "type": "response.completed",
                "response": {
                    "id": "resp_summary",
                    "model": "mock-1",
                    "status": "completed",
                    "usage": usage,
                },
            })
        elif not saw_tool_result:
            emit({"type": "response.created", "response": {"id": "resp_1", "model": "mock-1"}})
            emit({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "id": "fc_1",
                    "call_id": "call_1",
                    "name": "bash",
                    "arguments": "",
                },
            })
            emit({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "delta": arguments,
            })
            emit({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "id": "fc_1",
                    "call_id": "call_1",
                    "name": "bash",
                    "arguments": arguments,
                    "status": "completed",
                },
            })
            emit({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "model": "mock-1",
                    "status": "completed",
                    "usage": usage,
                },
            })
        else:
            emit({"type": "response.created", "response": {"id": "resp_2", "model": "mock-1"}})
            emit({
                "type": "response.reasoning_summary_text.delta",
                "output_index": 0,
                "delta": "pondering the tool result",
            })
            emit({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []},
            })
            for text in ["The tool said: ", "hello-from-tool", ". Done."]:
                emit({
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "delta": text,
                })
            emit({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "id": "msg_1",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{
                        "type": "output_text",
                        "text": "The tool said: hello-from-tool. Done.",
                    }],
                },
            })
            emit({
                "type": "response.completed",
                "response": {
                    "id": "resp_2",
                    "model": "mock-1",
                    "status": "completed",
                    "usage": usage,
                },
            })


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8765
    server = HTTPServer(("127.0.0.1", port), Handler)
    print(f"mock server on http://127.0.0.1:{port}/v1", file=sys.stderr)
    server.serve_forever()
