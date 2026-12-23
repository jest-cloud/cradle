"""Verify trusted HTTPS, host-only cookies and live edits over a WebSocket on this Mac.

Opens two disposable environments in each selected browser. Chrome uses a temporary profile. No default browser,
Keychain entry, browser settings or real project approvals are changed.
Use --busy-443 to test the normal fallback while another listener owns 443.
"""

import argparse
import json
import secrets
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path
from urllib.parse import urlsplit

BASE = Path(__file__).resolve().parents[1]
COMPOSE = """services:
  web:
    image: python:3.13-alpine
    volumes: [".:/srv"]
    command: python -u /srv/server.py
    ports: ["8000:8000"]
"""
# The page follows a mounted file over a WebSocket and never reloads itself.
PAGE = """<!doctype html>
<title>Cradle environment test</title>
<main style="font:18px system-ui;margin:10vh auto;max-width:620px">
<h1>Cradle environment test</h1>
<p id="state">Waiting for a live edit…</p>
<p id="marker"></p></main>
<script>
const token = new URLSearchParams(location.search).get('test');
const page = crypto.randomUUID();
setTimeout(() => window.close(), 165000);
if (token && location.protocol === 'https:' && window.isSecureContext) {
  new WebSocket('wss://' + location.host + '/live').onmessage = async ({data: marker}) => {
    document.getElementById('marker').textContent = marker;
    const response = await fetch('/api/seen', {method: 'POST',
      headers: {'Content-Type': 'application/json'},
      body: JSON.stringify({token, marker, document: page})});
    if (response.ok && marker.endsWith('after')) {
      document.title = 'Cradle environment test complete';
      document.getElementById('state').textContent = 'The edit arrived. You can close this test tab.';
      setTimeout(() => window.close(), 500);
    }
  };
}
</script>
"""
SERVER = """
import base64, hashlib, json, re, time
from http.cookies import SimpleCookie
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

NAME = '__Host-cradle-RUNID'
seen = []


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def reply(self, code, body=b'', **headers):
        self.send_response(code)
        for name, value in headers.items():
            self.send_header(name.replace('_', '-'), value)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == '/live' and self.headers.get('Upgrade', '').lower() == 'websocket':
            return self.live()
        if self.path == '/api/seen':
            return self.reply(200, json.dumps(seen).encode(), Cache_Control='no-store')
        with open('/srv/index.html', 'rb') as page:
            self.reply(200, page.read(), Content_Type='text/html; charset=utf-8')

    def live(self):
        guid = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
        key = (self.headers['Sec-WebSocket-Key'] + guid).encode()
        self.send_response(101)
        self.send_header('Upgrade', 'websocket')
        self.send_header('Connection', 'Upgrade')
        accept = base64.b64encode(hashlib.sha1(key).digest()).decode()
        self.send_header('Sec-WebSocket-Accept', accept)
        self.end_headers()
        self.close_connection = True
        last = ''
        while True:
            with open('/srv/marker.txt') as file:
                marker = file.read()
            if marker and marker != last:
                last = marker
                self.wfile.write(bytes([0x81, len(marker)]) + marker.encode())
            time.sleep(0.2)

    def do_POST(self):
        event = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        token = event['token']
        if not re.fullmatch('[a-f0-9]{32}', token):
            return self.reply(400)
        first = event['marker'].endswith('-before')
        cookie = SimpleCookie(self.headers.get('Cookie', '')).get(NAME)
        value = cookie and cookie.value
        event['isolated'] = value is None if first else value == token
        seen.append(event)
        age = 180 if first else 0
        self.reply(204, Set_Cookie=
            f'{NAME}={token}; Secure; HttpOnly; Path=/; SameSite=Strict; Max-Age={age}')


ThreadingHTTPServer(('0.0.0.0', 8000), Handler).serve_forever()
"""


def edit(path, suffix):
    (path / "marker.txt").write_text(path.name + "-" + suffix)


def fixture(path, run):
    path.mkdir()
    (path / "compose.yaml").write_text(COMPOSE)
    (path / "index.html").write_text(PAGE)
    (path / "server.py").write_text(SERVER.replace("RUNID", run))
    edit(path, "before")
    sp.run(["/usr/bin/git", "init", "-q", "-b", "main", path], check=True)


def assert_busy():
    # Inspect the listener without making a request to the service on 443.
    result = sp.run(
        ["/usr/sbin/lsof", "-nP", "-Fn", "-iTCP:443", "-sTCP:LISTEN"],
        text=True,
        capture_output=True,
        check=False,
    )
    if not {"n*:443", "n127.0.0.1:443"}.intersection(result.stdout.splitlines()):
        raise RuntimeError("--busy-443 requires an existing IPv4 listener on port 443")


def run(root, browsers, source, busy):
    binary = root / "devstack-mcp"
    shutil.copy2(source, binary)
    if busy:
        assert_busy()
    else:
        (root / ".cradle-worktree").touch()
    state = root / "state"
    state.mkdir(mode=0o700)
    cache = source.parent / "state/cache/lighter.tgz"
    if cache.is_file():
        (state / "cache").mkdir()
        shutil.copyfile(cache, state / "cache/lighter.tgz")
    paths = [root / "steady", root / "feature"]
    # Both environments use one cookie name. Each browser tab gets its own value.
    cookie = secrets.token_hex(8)
    urls = {}
    tokens = {}

    def bridge(*args):
        result = json.loads(sp.check_output([binary, *args]))
        assert result.get("ok", True), result
        return result.get("data", result)

    def observed(path, phase):
        text = sp.check_output(
            [
                "/usr/bin/curl",
                "-q",
                "-fsS",
                "--max-time",
                "10",
                "--noproxy",
                "*",
                urls[path] + "/api/seen",
            ],
            text=True,
        )
        events = json.loads(text)
        for event in events:
            assert event["isolated"], f"Cookie isolation failed on {event['marker']}"
        return {
            v["token"]: v["document"]
            for v in events
            if v["marker"] == path.name + "-" + phase
        }

    def wait_events(phase):
        until = time.monotonic() + 75
        seen = {}
        while time.monotonic() < until:
            for path in {p for p, _ in tokens}:
                for token, doc in observed(path, phase).items():
                    assert (path, token) in tokens
                    seen[(path, token)] = doc
            if seen.keys() == tokens.keys():
                print(
                    len(tokens),
                    "secure pages reached",
                    phase,
                    "in",
                    ", ".join(browsers),
                    flush=True,
                )
                return seen
            time.sleep(1)
        raise RuntimeError(
            f"No {phase} signal from {[(p.name, tokens[p, t]) for p, t in tokens if (p, t) not in seen]}"
        )

    chrome = None
    daemon = sp.Popen([binary, "--daemon"])
    try:
        for _ in range(150):
            if (state / "cradle.sock").is_socket():
                break
            time.sleep(0.05)
        for path in paths:
            fixture(path, cookie)
            bridge("--approve", path, bridge("--discover", path)["approval"])
            bridge("--start", path)
        deadline = time.monotonic() + 400
        while len(urls) < 2 and time.monotonic() < deadline:
            for proj in bridge("--list")["projects"]:
                assert proj["state"] != "failed", proj.get("latest_event")
                if proj.get("url"):
                    urls[Path(proj["root"])] = proj["url"]
            time.sleep(1)
        origins = [urlsplit(urls[path]) for path in paths]
        assert len({o.hostname for o in origins}) == 2
        assert all(o.scheme == "https" and (o.port or 443) > 1023 for o in origins)
        assert origins[0].port == origins[1].port
        if busy:
            assert_busy()
            print(
                "Port 443 busy, both origins share the fallback listener.", flush=True
            )
        for path in paths:
            assert not observed(path, "before")
        # Wait for each page before the next tab can hide this one.
        for path in paths:
            for browser in browsers:
                token = secrets.token_hex(16)
                tokens[path, token] = browser
                url = urls[path] + "/?test=" + token
                if browser == "Google Chrome":
                    # Two tabs in a single, disposable profile. The second
                    # invocation forwards the URL to the first process.
                    cmd = [
                        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                        f"--user-data-dir={root / 'browser'}",
                        "--no-first-run",
                        "--no-default-browser-check",
                        "--disable-sync",
                        url,
                    ]
                    if chrome is None:
                        chrome = sp.Popen(cmd, stderr=sp.DEVNULL)
                    else:
                        assert chrome.poll() is None
                        sp.run(cmd, check=True, timeout=15)
                else:
                    sp.run(["/usr/bin/open", "-g", "-a", browser, url], check=True)
            first = wait_events("before")
        for path in paths:
            edit(path, "after")
        second = wait_events("after")
        assert first == second, "A full page load replaced the original document"
        print(
            "Live edits preserved all secure documents and isolated cookies.",
            flush=True,
        )
    finally:
        try:
            if chrome is not None and chrome.poll() is None:
                chrome.terminate()
                chrome.wait(15)
            for _ in range(15):
                rows = bridge("--list")["projects"]
                for row in rows:
                    if (
                        row["state"] == "ready"
                        and not row["held"]
                        and not row["requests"]
                    ):
                        bridge("--sleep", row["id"])
                if all(
                    row["state"] in ("sleeping", "stopped", "failed") for row in rows
                ):
                    break
                time.sleep(1)
        finally:
            if daemon.poll() is None:
                daemon.terminate()
                daemon.wait(30)
            engine = state / "engine"
            if (engine / "docker.sock").exists():
                (launcher,) = (engine.parent / "cache").glob("lighter-*/bin/lighter")
                sp.run(
                    [launcher, "stop"],
                    cwd=root,
                    timeout=60,
                    check=True,
                    env={
                        "HOME": str(root),
                        "LIGHTER_HOME": str(engine),
                        "PATH": "/usr/bin:/bin",
                    },
                )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--browser", action="append", choices=["Safari", "Google Chrome"]
    )
    parser.add_argument("--binary", type=Path, default=BASE / "dist/devstack-mcp")
    parser.add_argument("--busy-443", action="store_true")
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="cr-ui-"))
    print("Temporary test", root, flush=True)
    try:
        run(
            root,
            args.browser or ["Safari", "Google Chrome"],
            args.binary.resolve(),
            args.busy_443,
        )
    finally:
        if (
            not (root / "state/engine/docker.sock").exists()
            and not (root / "state/engine/lighter.pid").exists()
        ):
            shutil.rmtree(root)
