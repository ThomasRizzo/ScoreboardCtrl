#!/usr/bin/env python3
"""Host emulator for the ScoreboardCtrl web UI.

Serves the repo's index.html and fakes the Pico W HTTP API with the
software scoreboard from the firmware's simulate build, so the page can be
run and tested on a laptop or build server with no hardware.

    python3 scripts/emulator.py [--open] [--port 8080] [--html other/index.html]

Python 3 standard library only.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import threading
import time
import webbrowser
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

REPO = Path(__file__).resolve().parent.parent
PERIOD_MIN, PERIOD_SEC = 7, 30
SCORE_MAX = 99
STOPPED_AFTER_MS = 2000
AGE_NEVER = 0xFFFFFFFF
KEEPALIVE_S = 10.0

CTRL = {
    "/api/ctrl/start": "start",
    "/api/ctrl/stop": "stop",
    "/api/ctrl/start-stop": "start-stop",
    "/api/ctrl/reset": "reset",
    "/api/ctrl/home-inc": "home-inc",
    "/api/ctrl/home-dec": "home-dec",
    "/api/ctrl/away-inc": "away-inc",
    "/api/ctrl/away-dec": "away-dec",
    "/api/ctrl/scores-zero": "scores-zero",
    "/api/ctrl/aux": "aux",
    "/led/on": "led-on",
    "/led/off": "led-off",
}
SET_TIMER = re.compile(r"^/api/timer/set/([^/]+)/([^/]+)$")


def log(msg):
    print(time.strftime("%H:%M:%S"), msg, flush=True)


def git_info():
    def run(*args):
        try:
            return subprocess.run(
                ["git", "-C", str(REPO), *args],
                capture_output=True, text=True, timeout=5, check=True,
            ).stdout.strip()
        except Exception:
            return ""
    return run("rev-parse", "--short=7", "HEAD") or "unknown", run("log", "-1", "--format=%cs") or "unknown"


def crate_version():
    try:
        m = re.search(r'^version\s*=\s*"([^"]+)"', (REPO / "Cargo.toml").read_text(), re.M)
        return m.group(1) if m else "0.0.0"
    except OSError:
        return "0.0.0"


class Scoreboard:
    """Mirrors the simulate build: the clock only runs after /start, ticks at 1 Hz,
    and stops at 00:00. running follows the firmware rule: stopped at 00:00 or when
    the time has not changed for 2 s."""

    def __init__(self, ver, git, date):
        self.lock = threading.Condition()
        self.minutes, self.seconds = PERIOD_MIN, PERIOD_SEC
        self.home = self.away = 0
        self.led = False
        self.last_change = None  # monotonic time, or None
        self.running = False
        self.ver, self.git, self.date = ver, git, date
        self.generation = 0  # bumped on every visible change
        self.announced = None
        self.streams = 0

    def age_ms(self):
        if self.last_change is None:
            return AGE_NEVER
        return min(int((time.monotonic() - self.last_change) * 1000), AGE_NEVER)

    def refresh_running(self):
        total = self.minutes * 60 + self.seconds
        self.running = total != 0 and self.age_ms() < STOPPED_AFTER_MS
        view = (self.minutes, self.seconds, self.running, self.home, self.away, self.led)
        if view != self.announced:
            self.announced = view
            self.generation += 1
            self.lock.notify_all()

    def set_clock(self, minutes, seconds):
        if (minutes, seconds) != (self.minutes, self.seconds):
            self.last_change = time.monotonic()
        self.minutes, self.seconds = minutes, seconds
        self.refresh_running()

    def status(self):
        self.refresh_running()
        return {
            "time": "%02d:%02d" % (self.minutes, self.seconds),
            "running": self.running,
            "home": self.home,
            "away": self.away,
            "led": self.led,
            "sim": True,
            "ver": self.ver,
            "git": self.git,
            "date": self.date,
            "age_ms": self.age_ms(),
        }

    def command(self, name, arg=None):
        with self.lock:
            if name in ("start", "stop", "start-stop"):
                if name == "start":
                    start = True
                elif name == "stop":
                    start = False
                else:
                    self.refresh_running()
                    start = not self.running
                self.last_change = time.monotonic() if start else None
                self.refresh_running()
            elif name == "reset":
                self.last_change = None
                self.refresh_running()
            elif name == "set":
                self.set_clock(min(arg[0], 99), min(arg[1], 59))
                self.last_change = None
                self.refresh_running()
            elif name == "home-inc":
                self.home = min(self.home + 1, SCORE_MAX)
            elif name == "home-dec":
                self.home = max(self.home - 1, 0)
            elif name == "away-inc":
                self.away = min(self.away + 1, SCORE_MAX)
            elif name == "away-dec":
                self.away = max(self.away - 1, 0)
            elif name == "scores-zero":
                self.home = self.away = 0
            elif name == "led-on":
                self.led = True
            elif name == "led-off":
                self.led = False
            # aux (buzzer) only pulses GP13 on hardware; no state change.
            self.refresh_running()
            st = self.status()
        return st

    def tick_loop(self):
        while True:
            time.sleep(1.0)
            with self.lock:
                self.refresh_running()
                if not self.running:
                    continue
                m, s = self.minutes, self.seconds
                if s > 0:
                    self.set_clock(m, s - 1)
                elif m > 0:
                    self.set_clock(m - 1, 59)
                else:
                    self.last_change = None
                    self.refresh_running()
                    log("sim timer done")

    def acquire_stream(self, limit):
        with self.lock:
            if self.streams >= limit:
                return False
            self.streams += 1
            return True

    def release_stream(self):
        with self.lock:
            self.streams -= 1
            n = self.streams
        return n


def make_handler(board, html_path, max_streams):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        server_version = "ScoreboardCtrlEmulator/1.0"

        def log_message(self, fmt, *args):
            pass  # control actions are logged explicitly

        def reply(self, code, body, ctype="text/plain", extra=()):
            if isinstance(body, str):
                body = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            for k, v in extra:
                self.send_header(k, v)
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def drain_body(self):
            n = int(self.headers.get("Content-Length") or 0)
            while n > 0:
                chunk = self.rfile.read(min(n, 65536))
                if not chunk:
                    break
                n -= len(chunk)

        def do_GET(self):
            path = urlsplit(self.path).path
            if path in ("/", "/index.html"):
                try:
                    body = html_path.read_bytes()
                except OSError as e:
                    return self.reply(500, "cannot read %s: %s\n" % (html_path, e))
                return self.reply(200, body, "text/html; charset=utf-8", [("Cache-Control", "no-store")])
            if path.startswith("/api/status"):
                with board.lock:
                    body = json.dumps(board.status(), separators=(",", ":"))
                return self.reply(200, body, "application/json")
            if path == "/api/events":
                return self.events()
            if path == "/favicon.ico":
                return self.reply(204, b"")
            self.reply(404, "not found\n")

        do_HEAD = do_GET

        def do_POST(self):
            path = urlsplit(self.path).path
            self.drain_body()
            if path in CTRL:
                name = CTRL[path]
                st = board.command(name)
                log("POST %s -> %s running=%s score %d-%d led=%s" % (
                    path, st["time"], str(st["running"]).lower(), st["home"], st["away"],
                    "on" if st["led"] else "off"))
                return self.reply(200, "OK")
            m = SET_TIMER.match(path)
            if m:
                try:
                    mins, secs = int(m.group(1)), int(m.group(2))
                except ValueError:
                    mins = secs = -1
                if not (0 <= mins <= 255 and 0 <= secs <= 255):
                    return self.reply(404, "not found\n")
                st = board.command("set", (mins, secs))
                log("POST %s -> %s (stopped)" % (path, st["time"]))
                return self.reply(200, "OK")
            if path == "/api/ota":
                log("POST /api/ota -> 501 (stub: the emulator has no flash)")
                return self.reply(501, "emulator: OTA is not simulated\n")
            self.reply(404, "not found\n")

        def events(self):
            if not board.acquire_stream(max_streams):
                log("GET /api/events -> 503 busy (%d streams open)" % max_streams)
                return self.reply(503, "busy", extra=[("Cache-Control", "no-store")])
            log("GET /api/events open (%d/%d streams)" % (board.streams, max_streams))
            self.close_connection = True
            try:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Connection", "close")
                self.end_headers()
                seen = None
                last_write = time.monotonic()
                while True:
                    with board.lock:
                        if seen is not None and board.generation == seen:
                            board.lock.wait(timeout=0.5)
                        changed = seen is None or board.generation != seen
                        if changed:
                            seen = board.generation
                            body = json.dumps(board.status(), separators=(",", ":"))
                    if changed:
                        self.wfile.write(b"event:status\ndata:" + body.encode() + b"\n\n")
                        self.wfile.flush()
                        last_write = time.monotonic()
                    elif time.monotonic() - last_write >= KEEPALIVE_S:
                        self.wfile.write(b":\n\n")
                        self.wfile.flush()
                        last_write = time.monotonic()
                    # Detect a client that went away without sending anything.
                    if self.client_gone():
                        break
            except OSError:
                pass
            finally:
                n = board.release_stream()
                log("GET /api/events closed (%d/%d streams)" % (n, max_streams))

        def client_gone(self):
            import select
            import socket
            r, _, _ = select.select([self.connection], [], [], 0)
            if not r:
                return False
            try:
                return self.connection.recv(1, socket.MSG_PEEK) == b""
            except (BlockingIOError, InterruptedError):
                return False
            except OSError:
                return True

    return Handler


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def main():
    ap = argparse.ArgumentParser(description="Serve the ScoreboardCtrl web UI with a simulated scoreboard.")
    ap.add_argument("--host", default="127.0.0.1", help="bind address (default 127.0.0.1)")
    ap.add_argument("--port", type=int, default=8080, help="port (default 8080)")
    ap.add_argument("--html", type=Path, default=REPO / "index.html", help="page to serve (default repo index.html)")
    ap.add_argument("--max-streams", type=int, default=4, help="concurrent /api/events streams before 503 busy (default 4)")
    ap.add_argument("--open", dest="open", action="store_true", help="open the page in the default browser")
    ap.add_argument("--no-open", dest="open", action="store_false", help="do not open a browser")
    ap.set_defaults(open=False)
    args = ap.parse_args()

    git, date = git_info()
    board = Scoreboard(crate_version(), git, date)
    html = args.html.resolve()
    if not html.is_file():
        sys.exit("no such page: %s" % html)
    srv = Server((args.host, args.port), make_handler(board, html, args.max_streams))
    threading.Thread(target=board.tick_loop, daemon=True).start()

    shown_host = "127.0.0.1" if args.host in ("0.0.0.0", "::", "") else args.host
    url = "http://%s:%d/" % (shown_host, srv.server_address[1])
    log("emulator serving %s at %s (max %d event streams)" % (html, url, args.max_streams))

    if args.open:
        if sys.platform.startswith("linux") and not (os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")):
            log("no display (DISPLAY and WAYLAND_DISPLAY are empty); not opening a browser")
        else:
            try:
                webbrowser.open(url)
            except Exception as e:
                log("could not open a browser: %s" % e)

    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        log("emulator stopped")
    finally:
        srv.server_close()


if __name__ == "__main__":
    main()
