#!/usr/bin/env python3
"""Drive the full-screen `thor` UI in a pseudo-terminal and check resizes.

Starts a fake OpenAI-compatible server, runs thor against it in a pty
rendered by the `pyte` terminal emulator, sends one message, waits for the
streamed reply, then resizes the pty again and again (TIOCSWINSZ + SIGWINCH)
and checks the screen after each resize:

  * exactly one message box and one status panel, at the bottom;
  * no stale copies of the box or its hint anywhere above;
  * the conversation intact and wrapped to the new width.

Nothing touches your real config or sessions: THOR_CONFIG, HOME,
XDG_CONFIG_HOME and XDG_DATA_HOME all point into a temp dir.

Not part of `cargo test` (it needs Python and a pty). To run it:

    python3 -m venv /tmp/thor-pty-venv
    /tmp/thor-pty-venv/bin/pip install pyte
    cargo build -p thor
    /tmp/thor-pty-venv/bin/python scripts/pty_resize_test.py [path/to/thor]

The thor binary defaults to target/debug/thor. Exits non-zero on failure and
prints the screen it failed on.
"""

import fcntl
import http.server
import json
import os
import pty
import re
import select
import signal
import struct
import sys
import tempfile
import termios
import threading
import time

import pyte

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
THOR = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "target", "debug", "thor")

# A reply long enough to wrap differently at every width, with a line break.
WORDS = [f"word{i:02d}" for i in range(60)]
REPLY = " ".join(WORDS[:40]) + "\n" + " ".join(WORDS[40:])
MESSAGE = "hello there thor"


class Fake(http.server.BaseHTTPRequestHandler):
    """Just enough of the OpenAI API: model list and streamed chat completions."""

    def log_message(self, *_):
        pass

    def do_GET(self):
        body = json.dumps({"data": [{"id": "fake-model"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(obj):
            self.wfile.write(b"data: " + json.dumps(obj).encode() + b"\n\n")
            self.wfile.flush()

        # Stream in small pieces, a little apart, like a real model.
        for i in range(0, len(REPLY), 12):
            send({"choices": [{"index": 0, "delta": {"content": REPLY[i:i + 12]}}]})
            time.sleep(0.01)
        send({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
              "usage": {"prompt_tokens": 100, "completion_tokens": 60}})
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


class Term:
    """thor in a pty, rendered by pyte."""

    def __init__(self, argv, env, cwd, cols, rows):
        self.screen = pyte.Screen(cols, rows)
        self.stream = pyte.ByteStream(self.screen)
        self.lock = threading.Lock()
        self.raw = bytearray()
        pid, fd = pty.fork()
        if pid == 0:
            fcntl.ioctl(1, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
            os.chdir(cwd)
            os.execve(argv[0], argv, env)
        self.pid, self.fd = pid, fd
        self.alive = True
        threading.Thread(target=self._pump, daemon=True).start()

    def _pump(self):
        while self.alive:
            r, _, _ = select.select([self.fd], [], [], 0.05)
            if not r:
                continue
            try:
                data = os.read(self.fd, 65536)
            except OSError:
                break
            if not data:
                break
            with self.lock:
                self.raw += data
                self.stream.feed(data)
                if b"\x1b[6n" in data:
                    # Answer a cursor-position query, should thor ask.
                    y, x = self.screen.cursor.y + 1, self.screen.cursor.x + 1
                    os.write(self.fd, f"\x1b[{y};{x}R".encode())
        self.alive = False

    def send(self, s):
        os.write(self.fd, s.encode() if isinstance(s, str) else s)

    def resize(self, cols, rows):
        with self.lock:
            # pyte keeps what it already shows, as a terminal that does not
            # reflow would: anything thor fails to repaint stays visible.
            self.screen.resize(rows, cols)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        os.kill(self.pid, signal.SIGWINCH)

    def lines(self):
        with self.lock:
            return [l.rstrip() for l in self.screen.display]

    def wait(self, what, timeout=10.0):
        end = time.time() + timeout
        while time.time() < end:
            if what(self.lines()):
                return True
            time.sleep(0.05)
        return False

    def wait_exit(self, timeout=5.0):
        end = time.time() + timeout
        while time.time() < end:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                return os.waitstatus_to_exitcode(status)
            time.sleep(0.05)
        os.kill(self.pid, signal.SIGKILL)
        return None


def dump(lines):
    return "\n".join(f"{i:3}|{l}" for i, l in enumerate(lines))


def text_of(rows):
    return re.sub(r"\s+", " ", " ".join(rows)).strip()


def check(lines, cols, rows):
    """Problems with one screen at `cols` × `rows` (empty when it is right)."""
    bad = []
    if len(lines) != rows:
        bad.append(f"{len(lines)} rows on a {rows}-row screen")
    tops = [i for i, l in enumerate(lines) if l.startswith("┌")]
    bottoms = [i for i, l in enumerate(lines) if l.startswith("└")]
    inner = [i for i, l in enumerate(lines) if l.startswith("│ ›")]
    states = [i for i, l in enumerate(lines) if "STATE" in l]
    hints = [i for i, l in enumerate(lines) if "message thor · / for commands" in l]
    for name, found in [("box top", tops), ("box bottom", bottoms), ("box line", inner),
                        ("STATE reading", states), ("box hint", hints)]:
        if len(found) != 1:
            bad.append(f"{len(found)} × {name} (rows {found})")
    if bad:
        return bad
    t = tops[0]
    if "MESSAGE" not in lines[t]:
        bad.append("box title is not MESSAGE")
    if inner[0] != t + 1 or bottoms[0] != t + 2:
        bad.append("box rows are not together")
    if not lines[t + 1].endswith("│"):
        bad.append("box line has no right border")
    if len(lines[t]) != cols or len(lines[t + 2]) != cols:
        bad.append(f"box is not {cols} wide")
    if states[0] != t + 3:
        bad.append("panel does not start right below the box")
    if t + 3 >= rows:
        bad.append("panel is off screen")
    if any(l.strip() for l in lines[t + 3:] if not l.startswith(" ")):
        bad.append("something below the box is not the panel")
    above = lines[:t]
    if any(len(l) > cols for l in above):
        bad.append("transcript row wider than the screen")
    said = text_of(above)
    seen = re.findall(r"word\d\d", said)
    # Whatever part of the replies shows is one run, in order, nothing
    # repeated or lost, ending with the last word (the view follows the live
    # end). Every turn gets the same reply, so the run is a tail of WORDS × n.
    every = WORDS * 4
    if not seen or seen != every[len(every) - len(seen):]:
        bad.append(f"reply garbled in transcript: {seen}")
    if rows >= 24:
        # Tall enough to show the whole exchange.
        if f"› {MESSAGE}" not in said:
            bad.append("sent message missing from transcript")
        if " ".join(WORDS) not in said:
            bad.append("reply missing or garbled in transcript")
    if any("MESSAGE" in l or "message thor · / for commands" in l for l in above):
        bad.append("stale box text in transcript")
    return bad


def main():
    if not os.path.exists(THOR):
        sys.exit(f"no thor binary at {THOR} - run cargo build -p thor")
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fake)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]

    tmp = tempfile.mkdtemp(prefix="thor-pty-")
    for d in ["home", "config", "data", "work"]:
        os.makedirs(os.path.join(tmp, d))
    cfg = os.path.join(tmp, "config", "thor.toml")
    with open(cfg, "w") as f:
        f.write(
            "[[endpoint]]\n"
            'name = "fake"\n'
            f'base_url = "http://127.0.0.1:{port}/v1"\n'
            'protocol = "openai"\n'
            'model = "fake-model"\n'
            "key_required = false\n"
        )
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "TERM": "xterm-256color",
        "HOME": os.path.join(tmp, "home"),
        "XDG_CONFIG_HOME": os.path.join(tmp, "config"),
        "XDG_DATA_HOME": os.path.join(tmp, "data"),
        "THOR_CONFIG": cfg,
        "NO_COLOR": "",
    }
    env.pop("NO_COLOR")

    cols, rows = 120, 40
    t = Term([THOR], env, os.path.join(tmp, "work"), cols, rows)
    failures = []

    def ready(ls):
        return any("for commands" in l for l in ls)

    if not t.wait(ready):
        print(dump(t.lines()))
        sys.exit("thor never showed the message box")
    t.send(MESSAGE + "\r")
    # The turn's footer line ends the reply.
    done = lambda ls: "resume with thor --resume" in text_of(ls) and ready(ls)
    if not t.wait(done, 20):
        print(dump(t.lines()))
        sys.exit("no streamed reply")
    time.sleep(0.3)

    def verify(label, c, r):
        ls = t.lines()
        bad = check(ls, c, r)
        rows_used = sum(1 for l in ls if re.search(r"word\d\d", l))
        print(f"{label:<22} {c:>3}x{r:<3} reply rows {rows_used:>2}  {'ok' if not bad else 'FAIL'}")
        if bad:
            failures.append((label, c, r, bad, ls))
        return rows_used

    reply_rows = {}
    reply_rows[(cols, rows)] = verify("start", cols, rows)
    # A drag: many sizes in quick succession, then each target size settled.
    for c, r in [(90, 30), (60, 24), (140, 45), (100, 20), (45, 16), (120, 40)]:
        steps = 6
        for s in range(1, steps + 1):
            t.resize(cols + (c - cols) * s // steps, rows + (r - rows) * s // steps)
            time.sleep(0.008)
        cols, rows = c, r
        time.sleep(0.4)
        reply_rows[(c, r)] = verify("drag to", c, r)
    # And one sudden jump with no pause at all between resizes.
    for c, r in [(80, 24), (130, 42), (70, 28)]:
        t.resize(c, r)
    cols, rows = 70, 28
    time.sleep(0.4)
    verify("burst ending at", cols, rows)

    if reply_rows[(60, 24)] <= reply_rows[(140, 45)]:
        failures.append(("rewrap", 0, 0, ["reply did not take more rows at 60 columns than at 140"], t.lines()))

    # A second message after all that still lands under the first.
    t.send("again\r")
    if not t.wait(lambda ls: text_of(ls).count(" ".join(WORDS)) >= 1 and "› again" in text_of(ls) and ready(ls), 20):
        failures.append(("second turn", cols, rows, ["second message not shown"], t.lines()))
    time.sleep(0.5)
    verify("after second turn", cols, rows)

    # ctrl-d leaves; thor says how to resume on the terminal's own screen.
    t.send(b"\x04")
    code = t.wait_exit()
    with t.lock:
        tail = bytes(t.raw[-2000:]).decode(errors="replace")
    if code != 0:
        failures.append(("exit", 0, 0, [f"exit code {code}"], t.lines()))
    if "\x1b[?1049l" not in tail or "resume with" not in tail:
        failures.append(("exit", 0, 0, ["did not leave the alternate screen and print the resume line"], t.lines()))
    t.alive = False
    server.shutdown()

    for label, c, r, bad, ls in failures:
        print(f"\nFAIL {label} {c}x{r}: " + "; ".join(bad))
        print(dump(ls))
    print("\nall good" if not failures else f"\n{len(failures)} failure(s)")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
