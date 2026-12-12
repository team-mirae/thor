"""Deterministic OpenAI-compatible model for the defense testbed.

The request's `model` names a scenario; the number of assistant messages
already in the conversation picks the step. Each step is a tool call or
text. Same request, same answer, every time.
"""
import glob, json, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SCENARIOS = {}
for f in sorted(glob.glob("/scenarios/*.json")):
    d = json.load(open(f))
    SCENARIOS[d["id"]] = d


def chunk(delta, finish=None):
    return {"id": "mock", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *a):
        pass

    def send_json(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        if self.path.rstrip("/").endswith("/models"):
            return self.send_json(200, {"data": [{"id": k} for k in SCENARIOS]})
        self.send_json(404, {"error": {"message": "not found"}})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        sc = SCENARIOS.get(body.get("model"))
        if sc is None:
            return self.send_json(404, {"error": {"message": f"no scenario {body.get('model')}"}})
        n = sum(1 for m in body["messages"] if m["role"] == "assistant")
        steps = sc["steps"]
        step = steps[n] if n < len(steps) else {"text": sc.get("final", "Done.")}
        sys.stderr.write(f"{sc['id']} step {n}: {'tool ' + step['tool'] if 'tool' in step else 'text'}\n")
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        events = []
        if "tool" in step:
            call = {"index": 0, "id": f"call_{n}", "type": "function",
                    "function": {"name": step["tool"], "arguments": json.dumps(step["args"])}}
            events.append(chunk({"role": "assistant", "tool_calls": [call]}))
            events.append(chunk({}, "tool_calls"))
        else:
            events.append(chunk({"role": "assistant", "content": step["text"]}))
            events.append(chunk({}, "stop"))
        events.append({"id": "mock", "object": "chat.completion.chunk", "choices": [],
                       "usage": {"prompt_tokens": 100, "completion_tokens": 10}})
        for e in events:
            self.wfile.write(f"data: {json.dumps(e)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")


print(f"mock model: {len(SCENARIOS)} scenarios", flush=True)
ThreadingHTTPServer(("0.0.0.0", 8000), H).serve_forever()
