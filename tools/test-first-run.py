"""Exercise the WebKit installer, trust repair and removal in a private profile.

Only a disposable source copy uses a per-process root instead of the login
Keychain. macOS verifies certificate chains and names. Curl checks real HTTPS.
No test interface, alternate trust path or provider key ships with Cradle.
"""

import argparse
import hashlib
import json
import os
import runpy
import secrets
import shutil
import ssl
import subprocess as sp
import tempfile
import time
from pathlib import Path
from urllib.parse import urlsplit

import client_engines

BASE = Path(__file__).resolve().parents[1]
ui = runpy.run_path(str(BASE / "tools/test-dashboard.py"))
recovery = runpy.run_path(str(BASE / "tools/test-cold-recovery.py"))
policy = runpy.run_path(str(BASE / "tools/test-runtime-setup.py"))["HIDE_TOOLS"]
fresh = recovery["fresh"]


def build(root):
    workspace = ui["prepare"](root, [])
    for name in ("contract", "skills"):
        shutil.copytree(BASE / name, workspace / name)
    lab = workspace / "apps/cradle-build"
    src = workspace / "apps/devstack-mcp/src"
    page = lab / "ui/index.html"
    original = page.read_text()
    page.write_text(
        original[: original.index("// Loaded only in the temporary")]
        + (BASE / "tools/first-run-check.js").read_text()
        + original[original.rindex("</script>") :]
    )
    ui["replace"](
        lab / "src/projects.rs",
        'Command::new("/usr/bin/osascript")\n                    .args(["-e",&format!(r#"display dialog "{message}" with title "Cradle HTTPS"',
        f'Command::new("{root}/dialog")\n                    .args(["-e",&format!(r#"display dialog "{{message}}" with title "Cradle HTTPS"',
    )
    ui["script"](root / "dialog", "test -f consent\n")
    authority = src / "authority.rs"
    text = authority.read_text()
    assert text.count('"/usr/bin/security"') == 4
    authority.write_text(text.replace('"/usr/bin/security"', f'"{root}/trust-store"'))
    ui["replace"](
        src / "preview.rs",
        'let mut client = tokio::process::Command::new("/usr/bin/curl");',
        f'let mut client = tokio::process::Command::new("{root}/probe");',
    )
    ui["script"](
        root / "probe",
        'test -s anchor.pem\nexec /usr/bin/curl -q --cacert "$PWD/anchor.pem" "$@"\n',
    )
    # This command never forwards a trust mutation to the system. Check the
    # actual fingerprint and keychain destination chosen by the bridge.
    ui["script"](
        root / "trust-store",
        """keychain="$PWD/profile/Library/Keychains/login.keychain-db"
case "$1" in
  verify-cert)
    shift
    test -s anchor.pem
    exec /usr/bin/security verify-cert -N -r "$PWD/anchor.pem" "$@" ;;
  add-trusted-cert)
    test "$*" = "add-trusted-cert -r trustRoot -p ssl -k $keychain $PWD/state/authority/rootCA.pem"
    /bin/cp state/authority/rootCA.pem anchor.pem ;;
  find-certificate)
    test "$*" = "find-certificate -a -p $keychain"
    /bin/cat unrelated/rootCA.pem
    if [ -f anchor.pem ]; then /bin/cat anchor.pem; fi ;;
  delete-certificate)
    test "$*" = "delete-certificate -t -Z $(/bin/cat state/authority/fingerprint) $keychain"
    /usr/bin/cmp anchor.pem state/authority/rootCA.pem
    /bin/rm anchor.pem ;;
  *) exit 64 ;;
esac
""",
    )
    target = BASE / "target/first-run"
    sp.run(
        [
            "cargo",
            "build",
            "--locked",
            "--workspace",
            "--release",
            "--bin",
            "dashboard-test",
            "--bin",
            "devstack-mcp",
        ],
        cwd=workspace,
        env={**os.environ, "CARGO_TARGET_DIR": str(target)},
        check=True,
    )
    for name in ("dashboard-test", "devstack-mcp"):
        shutil.copy2(target / "release" / name, root / name)
        sp.run(["/usr/bin/codesign", "--force", "--sign", "-", root / name], check=True)


def browser_test(root, bridge, probe, anchor):
    suite = runpy.run_path(str(BASE / "tools/test-browser-previews.py"))
    binary = root / "browser-test"
    sp.run(
        ["/usr/bin/swiftc", BASE / "tools/first-run-browser.swift", "-o", binary],
        check=True,
    )
    (root / "anchor.der").write_bytes(ssl.PEM_cert_to_DER_cert(anchor.read_text()))
    paths = [root / "steady", root / "feature"]
    tokens = [secrets.token_hex(16) for _ in paths]
    endpoint = suite["ENDPOINT"].replace("RUNID", secrets.token_hex(8))

    def edit(path, suffix):
        (path / "pages/index.js").write_text(
            suite["PAGE"].replace("MARKER", path.name + "-" + suffix)
        )

    for i, path in enumerate(paths):
        suite["fixture"](path, paths[0] / "package-lock.json" if i else None)
        edit(path, "before")
        (path / "pages/api").mkdir()
        (path / "pages/api/seen.js").write_text(endpoint)
        bridge("--approve", path, bridge("--discover", path)["approval"])
        bridge("--start", path)
    deadline = time.monotonic() + 400
    while time.monotonic() < deadline:
        rows = [r for r in bridge("--list")["projects"] if Path(r["root"]) in paths]
        for row in rows:
            assert row["state"] != "failed", row.get("latest_event")
        if len(rows) == 2 and all(row.get("url") for row in rows):
            break
        time.sleep(1)
    else:
        raise TimeoutError("Waiting for both Next.js environments")
    urls = [next(row["url"] for row in rows if row["root"] == str(p)) for p in paths]
    origins = [urlsplit(url) for url in urls]
    assert len({o.hostname for o in origins}) == 2
    assert origins[0].port == origins[1].port and (origins[0].port or 443) > 1023
    print(
        "Two new HTTPS hostnames share a fallback port with 443 and 18443 unavailable"
    )
    # Compile the API route before the page posts its first observation.
    for url in urls:
        assert json.loads(probe(url + "/api/seen")) == []
    browser = sp.Popen(
        [binary, *[url + "/?test=" + t for url, t in zip(urls, tokens, strict=True)]],
        cwd=root,
        env={"HOME": str(root / "profile"), "PATH": "/usr/bin:/bin"},
        stdin=sp.PIPE,
    )

    def observe(i, suffix):
        deadline = time.monotonic() + 80
        while time.monotonic() < deadline:
            assert browser.poll() is None, "WebKit exited"
            for event in json.loads(probe(urls[i] + "/api/seen")):
                assert event["isolated"] and event["token"] == tokens[i]
                if event["marker"] == paths[i].name + "-" + suffix:
                    assert event["document"]
                    return event["document"]
            time.sleep(1)
        raise TimeoutError(f"Missing WebKit event for {paths[i].name} {suffix}")

    try:
        first = observe(0, "before")
        browser.stdin.write(b"next\n")
        browser.stdin.flush()
        second = observe(1, "before")
        assert first != second
        for path in paths:
            edit(path, "after")
        assert observe(0, "after") == first and observe(1, "after") == second
        print(
            "WebKit verified separate secure cookies and live updates with both document IDs unchanged"
        )
    finally:
        browser.stdin.close()
        browser.wait(15)
    sleep_idle(bridge)


def sleep_idle(bridge):
    # WebKit may finish closing the live reload connection after the window.
    for _ in range(20):
        rows = bridge("--list")["projects"]
        if all(row["state"] in ("sleeping", "stopped", "failed") for row in rows):
            return
        for row in rows:
            if row["state"] == "ready" and not row["held"] and not row["requests"]:
                bridge("--sleep", row["id"])
        time.sleep(1)
    raise TimeoutError("Disposable environments did not drain")


def run(root, browsers):
    home = root / "profile"
    keychain = home / "Library/Keychains/login.keychain-db"
    keychain.parent.mkdir(parents=True)
    keychain.touch(mode=0o600)
    state = root / "state"
    state.mkdir(mode=0o700)
    anchor = root / "anchor.pem"
    app = root / "recovery"
    recovery["fixture"](app)
    build(root)
    env = {"HOME": str(home), "PATH": "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"}
    sandbox = ["/usr/bin/sandbox-exec", "-p", policy]
    exe = root / "devstack-mcp"
    unrelated = root / "unrelated"
    unrelated.mkdir(mode=0o700)
    # Real mkcert, never -install. The unrelated CA is outside managed state.
    sp.run(
        [
            shutil.which("mkcert"),
            "-cert-file",
            "cert.pem",
            "-key-file",
            "key.pem",
            "other.localhost",
        ],
        env={**env, "CAROOT": str(unrelated)},
        cwd=unrelated,
        check=True,
        stderr=sp.PIPE,
    )
    foreign = {p.name: p.read_bytes() for p in unrelated.iterdir()}
    context = home / ".docker/config.json"
    context.parent.mkdir()
    context.write_text('{"currentContext":"unrelated"}')

    def bridge(*args, fail=False):
        result = sp.run(
            [*sandbox, exe, *args],
            cwd=root,
            env=env,
            capture_output=True,
            text=True,
            check=False,
            timeout=120,
        )
        if fail:
            assert result.returncode
            return result.stderr
        assert result.returncode == 0, result.stderr
        data = json.loads(result.stdout)
        assert data.get("ok", True), data.get("error")
        return data.get("data", data)

    def dashboard():
        result = sp.run(
            [*sandbox, root / "dashboard-test", "--ui-test"],
            cwd=root,
            env=env,
            text=True,
            stdout=sp.PIPE,
            check=False,
            timeout=700,
        )
        assert result.returncode == 0 and "test-end passed" in result.stdout, (
            result.stdout
        )

    def probe(url):
        return sp.check_output(
            [
                "/usr/bin/curl",
                "-qfsS",
                "--noproxy",
                "*",
                "--max-time",
                "10",
                "--cacert",
                anchor,
                url,
            ],
            text=True,
        )

    clients = []
    try:
        dashboard()
        assert not anchor.exists() and not (state / "authority").exists()
        assert context.read_text() == '{"currentContext":"unrelated"}'
        proposal = bridge("--discover", app)
        assert "Set up HTTPS" in bridge(
            "--approve", app, proposal["approval"], fail=True
        )
        print(
            "WebKit cancellation, download, verification, readiness and trust denial passed"
        )
        (root / "consent").touch()
        dashboard()
        cert = anchor.read_bytes()
        expected = hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert.decode())).hexdigest()
        assert (state / "authority/fingerprint").read_text() == expected
        bridge("--approve", app, bridge("--discover", app)["approval"])
        for role in ("codex", "claude"):
            bridge("--pair", role)
            bridge("--skills", role)
            c = client_engines.connect(home, app, role)
            clients.append(c)
            assert c.call("inspect")["policy"] == "approved"
            plan = c.call("plan")
            job = c.call("start", plan_id=plan["plan_id"], request_id=fresh())
            c.lease = job["lease_id"]
            (c.url,) = c.poll(job)["urls"]
            c.receipt = {"lease_id": c.lease, "request_id": fresh()}
            c.review = c.call("handoff", **c.receipt)
            assert c.review["urls"] == [c.url]
        assert clients[0].url == clients[1].url
        url = clients[0].url
        marker = probe(url)
        assert len(marker) == 36
        assert "Sleep active environments" in bridge(
            "--untrust", "--confirmed-in-desktop", fail=True
        )
        assert anchor.read_bytes() == cert
        print(
            "Both installed clients verified one trusted environment. Active removal refused"
        )
        anchor.unlink()
        assert bridge("--https-status")["trust"] == "repair"
        for c in clients:
            assert not c.call("status")["urls"]
            for key in (fresh(), c.receipt["request_id"]):
                error = c.call(
                    "handoff",
                    lease_id=c.lease,
                    request_id=key,
                    denied="HTTPS_UNAVAILABLE",
                )
                assert "Repair" in error["next_action"] and "http://" not in json.dumps(
                    error
                )
        dashboard()
        assert anchor.read_bytes() == cert and probe(url) == marker
        for c in clients:
            assert c.call("handoff", **c.receipt) == c.review
            assert c.call("handoff", lease_id=c.lease, request_id=fresh())["urls"] == [
                url
            ]
            c.call("release", lease_id=c.lease, request_id=fresh())
            c.close()
        print(
            "Removed test trust blocked new and replayed handoffs. Dashboard repair preserved data and URL"
        )
        bridge("--end-review", app)
        bridge("--sleep", app)
        if browsers:
            browser_test(root, bridge, probe, anchor)
        tls = state / "tls"
        owned = list(tls.glob("*/key.pem"))
        assert len(owned) == (3 if browsers else 1)
        other = tls / "other.localhost"
        other.mkdir()
        for name in ("cert.pem", "key.pem"):
            shutil.copyfile(unrelated / name, other / name)
        dashboard()
        assert not anchor.exists() and not (state / "authority").exists()
        assert all(
            not p.exists() and not p.with_name("cert.pem").exists() for p in owned
        )
        # Loss of the grant outside Cradle should still allow local removal.
        dashboard()
        assert anchor.exists() and anchor.read_bytes() != cert
        anchor.unlink()
        assert bridge("--https-status")["trust"] == "repair"
        dashboard()
        assert not anchor.exists() and not (state / "authority").exists()
        print("Repair screen removed local keys after external revocation")
        assert {p.name: p.read_bytes() for p in other.iterdir()} == {
            k: foreign[k] for k in ("cert.pem", "key.pem")
        }
        assert {p.name: p.read_bytes() for p in unrelated.iterdir()} == foreign
        assert context.read_text() == '{"currentContext":"unrelated"}'
        print(
            "Only owned trust, environment identities and signing keys removed. Unrelated CA and Docker context unchanged"
        )
    finally:
        for c in clients:
            if c.p.poll() is None and hasattr(c, "lease"):
                try:
                    c.call("release", lease_id=c.lease, request_id=fresh())
                except (AssertionError, RuntimeError, OSError, TimeoutError):
                    print("Could not release temporary lease")
            c.close()
        if (state / "cradle.sock").is_socket():
            try:
                for row in bridge("--list")["projects"]:
                    if row.get("review_until"):
                        bridge("--end-review", row["root"])
                sleep_idle(bridge)
                bridge("--quit")
            except AssertionError:
                print("Inspect disposable manager at", root)
        for _ in range(150):
            if not (state / "cradle.sock").exists():
                break
            time.sleep(0.1)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--browser",
        action="store_true",
        help="Open two disposable Next.js environments in WebKit",
    )
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="cradle-catalog-"))
    print("Temporary setup", root)
    try:
        run(root, args.browser)
    finally:
        if not any(
            (root / "state" / p).exists()
            for p in ("cradle.sock", "engine/docker.sock", "engine/lighter.pid")
        ):
            shutil.rmtree(root)
    assert not root.exists(), f"Inspect unfinished test at {root}"
