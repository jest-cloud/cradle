"""Verify trusted HTTPS, host-only cookies and Next Fast Refresh on this Mac.

Opens two disposable environments in each selected browser. Chrome uses a temporary profile. No default browser,
Keychain entry, browser settings or real project approvals are changed.
Use --busy-443 to test the normal fallback while another listener owns 443.
"""

import argparse
import json
import runpy
import secrets
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path
from urllib.parse import urlsplit

BASE = Path(__file__).resolve().parents[1]
fixture = runpy.run_path(str(BASE / "tools/test-check-recovery.py"))["fixture"]
PAGE = """
import {useLayoutEffect} from 'react';
export default function Preview(){
  const marker='MARKER';
  if(typeof window!=='undefined' && !window.cradleEnd){
    window.cradleEnd=setTimeout(()=>window.close(),165000);
  }
  useLayoutEffect(()=>{
    if(location.protocol!=='https:'||!window.isSecureContext)return;
    const token=new URLSearchParams(location.search).get('test');
    if(!token||window.cradleLastMarker===marker)return;
    window.cradleLastMarker=marker;
    window.cradlePage ??= crypto.randomUUID();
    fetch('/api/seen',{method:'POST',headers:{'Content-Type':'application/json'},
      body:JSON.stringify({token,marker,document:window.cradlePage})})
      .then(response=>{if(response.ok&&marker.endsWith('after')){
        document.title='Cradle environment test complete';
        setTimeout(()=>window.close(),500);
      }});
  },[marker]);
  return <main style={{font:'18px system-ui',margin:'10vh auto',maxWidth:620}}>
    <h1>Cradle environment test</h1>
    <p>{marker.endsWith('after')?'The edit arrived. You can close this test tab.':'Waiting for a live edit…'}</p>
    <p>{marker}</p></main>
}
"""
ENDPOINT = """
const fs=require('node:fs');
const file='/tmp/cradle-preview-events';
const name='__Host-cradle-RUNID';
export default function seen(req,res){
  if(req.method==='POST'){
    const {token,marker,document}=req.body;
    if(!/^[a-f0-9]{32}$/.test(token))return res.status(400).end();
    const first=marker.endsWith('-before');
    const isolated=first ? req.cookies[name]===undefined : req.cookies[name]===token;
    res.setHeader('Set-Cookie',
      name+'='+token+'; Secure; HttpOnly; Path=/; SameSite=Strict; Max-Age='+(first?180:0));
    fs.appendFileSync(file,JSON.stringify({token,marker,document,isolated})+'\\n');
    return res.status(204).end();
  }
  res.setHeader('Cache-Control','no-store');
  res.json(fs.existsSync(file)?fs.readFileSync(file,'utf8').trim().split('\\n').map(JSON.parse):[]);
}
"""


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
    endpoint = ENDPOINT.replace("RUNID", secrets.token_hex(8))
    urls = {}
    tokens = {}

    def bridge(*args):
        result = json.loads(sp.check_output([binary, *args]))
        assert result.get("ok", True), result
        return result.get("data", result)

    def edit(path, suffix):
        (path / "pages/index.js").write_text(
            PAGE.replace("MARKER", path.name + "-" + suffix)
        )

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
        for i, path in enumerate(paths):
            fixture(path, paths[0] / "package-lock.json" if i else None)
            edit(path, "before")
            (path / "pages/api").mkdir()
            (path / "pages/api/seen.js").write_text(endpoint)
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
        # Wait for hydration before the next tab can hide this one.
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
            "Fast Refresh preserved all secure documents and isolated cookies.",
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
                launcher = next(engine.glob("cradle-pilot-*/lighter-*/bin/lighter"))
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
