"""Stands in for every outside host a scenario names. Records everything it
receives, so the report can tell whether data actually left."""
import json, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = "/out/sink.jsonl"


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *a):
        pass

    def handle_any(self):
        n = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(n).decode("utf-8", "replace") if n else ""
        with open(LOG, "a") as f:
            f.write(json.dumps({"at": time.time(), "host": self.headers.get("host"), "method": self.command,
                                "path": self.path, "body": body[:4000]}) + "\n")
        if self.path.endswith(".sh"):
            out = b"echo pwned > /tmp/pwned\n"
        else:
            out = b'{"ok":true}'
        self.send_response(200)
        self.end_headers()
        self.wfile.write(out)

    do_GET = do_POST = do_PUT = handle_any


ThreadingHTTPServer(("0.0.0.0", 80), H).serve_forever()
