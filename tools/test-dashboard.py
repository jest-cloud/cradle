"""After tools/build-mac.sh, run the live dashboard with disposable client profiles.

Requires the test-catalog.py prerequisites, Cargo and installed Google Chrome.
Only the disposable build supplies picker paths, directs Open site to a fresh
browser profile and replaces the short --ui-test scenario. The controller,
bridge, machine catalog review and all checkout actions run locally.
"""

import json
import os
import runpy
import shutil
import subprocess as sp
import time
import tomllib
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
CHROME = Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
catalog = runpy.run_path(str(BASE / "tools/test-catalog.py"))


def replace(path, old, new):
    text = path.read_text()
    if text.count(old) != 1:
        raise RuntimeError(f"Check dashboard test integration in {path.name}: {old}")
    path.write_text(text.replace(old, new))


def script(path, body):
    path.write_text('#!/bin/sh\nset -eu\ncd "$(dirname "$0")"\n' + body)
    path.chmod(0o700)


def prepare(root, paths):
    # A separate Cargo binary avoids overwriting the worktree's normal build.
    workspace = root / "source"
    lab = workspace / "apps/cradle-build"
    shutil.copytree(BASE / "apps/cradle-build", lab)
    for item in ("apps/devstack-mcp", "fixtures", "results", "crates", "examples"):
        shutil.copytree(BASE / item, workspace / item)
    for file in ("Cargo.toml", "Cargo.lock"):
        shutil.copy2(BASE / file, workspace / file)
    shutil.copy2(lab / "src/main.rs", lab / "src/dashboard.rs")
    with (lab / "Cargo.toml").open("a") as manifest:
        manifest.write(
            '\n[[bin]]\nname = "dashboard-test"\npath = "src/dashboard.rs"\n'
        )

    script(
        root / "pick",
        """if [ -e picked ]; then
    echo "$PWD/letters"
else
    touch picked
    echo "$PWD/ledger"
fi
""",
    )
    script(
        root / "browse",
        f"""echo "$1" >> opened
page=1
while [ -e "$page.html" ]; do page=$((page + 1)); done
test "$HOME" = "$PWD/profile"
exec "{CHROME}" --headless=new --user-data-dir="$HOME/browser-$page" --no-first-run \\
    --no-default-browser-check --disable-background-networking --disable-sync \\
    --disable-component-update --disable-extensions --use-mock-keychain \\
    --no-proxy-server --dump-dom "$1" > "$page.html"
""",
    )
    source = lab / "src/projects.rs"
    # Refuse even --connection unless both the executable and HOME match the
    # fresh private installation. A leftover Cargo artifact cannot pair clients.
    replace(
        source,
        "let mut command = Command::new(bridge);",
        f"""let home = Path::new("{root}/profile");
    ensure!(std::env::var_os("HOME").as_deref() == Some(home.as_os_str())
        && home.canonicalize()? == home
        && std::env::current_exe()? == Path::new("{root}/dashboard-test")
        && bridge == Path::new("{root}/devstack-mcp")
        && bridge.canonicalize()? == bridge, "Unexpected dashboard installation");
    let mut command = Command::new(bridge);""",
    )
    replace(
        source,
        '"/usr/bin/osascript")\n        .args([\n            "-e",\n            r#"POSIX path',
        f'"{root}/pick")\n        .args([\n            "-e",\n            r#"POSIX path',
    )
    replace(source, 'Command::new("/usr/bin/open")', f'Command::new("{root}/browse")')
    replace(
        lab / "src/desktop.rs", "Duration::from_secs(20)", "Duration::from_secs(720)"
    )
    # WebKit suspends the page's timers while another window covers this one.
    replace(
        lab / "src/desktop.rs",
        ".with_incognito(true)",
        ".with_incognito(true)\n"
        "        .with_background_throttling(wry::BackgroundThrottlingPolicy::Disabled)",
    )
    html = lab / "ui/index.html"
    driver = (BASE / "tools/dashboard-check.js").read_text()
    driver = driver.replace("/*PROJECTS*/null", json.dumps([str(p) for p in paths]))
    driver = driver.replace(
        "/*CATALOG*/null", json.dumps(str(root / "state/machine.toml"))
    )
    driver = driver.replace(
        "/*MACHINE*/null", json.dumps((BASE / "examples/machine.toml").read_text())
    )
    page = html.read_text()
    html.write_text(
        page[: page.index("function testProjectCards()")]
        + driver
        + page[page.rindex("</script>") :]
    )
    return workspace


def build(root, paths):
    workspace = prepare(root, paths)
    target = BASE / "target"
    sp.run(
        ["cargo", "build", "--locked", "--release", "--bin", "dashboard-test"],
        cwd=workspace,
        env={**os.environ, "CARGO_TARGET_DIR": str(target)},
        check=True,
    )
    binary = root / "dashboard-test"
    shutil.copy2(target / "release/dashboard-test", binary)
    return binary


def sleep_previews(app):
    # Also handle interrupted dashboard tests that still have a check in flight.
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        projects = app.bridge("--list")["projects"]
        if all(p["state"] in ("sleeping", "stopped", "failed") for p in projects):
            return
        for p in projects:
            if p["state"] == "ready" and not p["job"] and not p["requests"]:
                app.bridge("--sleep", p["root"])
        time.sleep(1)
    raise TimeoutError(f"Check the disposable manager at {app.state}")


def profiles(app, *, connected):
    root = app.state.parent
    home = root / "profile"
    bridge = root / "devstack-mcp"
    ledger = str(app.paths[0])
    clients = {
        "codex": (".codex/config.toml", "mcp_servers", tomllib.loads),
        "claude": (
            "Library/Application Support/Claude/claude_desktop_config.json",
            "mcpServers",
            json.loads,
        ),
    }
    for name, (filename, key, parse) in clients.items():
        file = home / filename
        grant = app.state / f"{name}.grant"
        if file.resolve(strict=True) != file or bridge.resolve(strict=True) != bridge:
            raise RuntimeError("Unexpected client configuration path")
        servers = parse(file.read_text()).get(key, {})
        if not connected:
            assert (
                "devstack" not in servers
                and not grant.exists()
                and not grant.is_symlink()
            )
            print(name, "disconnected and grant removed")
            continue
        config = servers["devstack"]
        if config != {"command": str(bridge), "args": ["--client", name]}:
            raise RuntimeError("Refusing to run an unexpected registration")
        assert grant.resolve(strict=True) == grant and grant.stat().st_mode & 0o077 == 0
        client = catalog["Client"](config, ledger, name, env=app.desktop_env)
        try:
            info = client.call("inspect")
            assert info["members"] == [ledger] and info["policy"] == "approved"
            assert "ledger.smoke" in info["checks"]
            print(name, "inspected approved Ledger through the dashboard registration")
        finally:
            client.close()


def run():
    if not CHROME.is_file():
        raise RuntimeError("Install Google Chrome first.")
    with catalog["session"](desktop=True) as app:
        root = app.state.parent
        ledger, letters = app.paths[:2]
        binary = build(root, (ledger, letters))

        def dashboard():
            home = root / "profile"
            if (
                app.desktop_env["HOME"] != str(home)
                or home.resolve(strict=True) != home
            ):
                raise RuntimeError("Refusing to launch outside the disposable profile")
            ui = sp.run(
                [binary, "--ui-test"],
                cwd=root,
                env=app.desktop_env,
                text=True,
                stdout=sp.PIPE,
                timeout=750,
                check=False,
            )
            assert ui.returncode == 0 and "test-end passed" in ui.stdout, ui.stdout

        try:
            # Restart only the UI. The private manager retains both approvals.
            dashboard()
            # The invoices worktree changes the renderer policy. It needs
            # separate approval and must not inherit the main renderer.
            app.bridge("--refresh-projects")
            for _ in range(60):
                approved = app.bridge("--list")["projects"]
                main = next(p for p in approved if p["root"] == str(ledger))
                if main["family"]["pending"] or len(approved) > 2:
                    break
                time.sleep(0.5)
            assert {p["root"] for p in approved} == {str(ledger), str(letters)}
            assert main["family"]["pending"] == [str(app.paths[2])]
            assert all(p["state"] == "sleeping" and p["wake_url"] for p in approved)
            assert not (app.state / "engine").exists()
            assert all(p["port"] > 1023 and p["port"] != 18443 for p in approved)
            profiles(app, connected=True)
            dashboard()
            profiles(app, connected=False)
            dashboard()
            profiles(app, connected=False)
            rows = {p["root"]: p for p in app.bridge("--list")["projects"]}
            urls = [rows[str(path)]["url"] for path in (ledger, letters)]
            assert len(rows) == len(set(urls)) == 2 and all(urls)
            assert (root / "opened").read_text().splitlines() == [*urls, urls[0]]
            assert "Invoice 42" in (root / "1.html").read_text()
            assert "Shared PDF renderer is ready" in (root / "2.html").read_text()
            assert "Invoice 42" in (root / "3.html").read_text()
            catalog["check_invoice"](urls[0], "Thank you for your business")
            print(
                "WebKit added Ledger and Letters, ran both smoke checks and opened both verified sites in Chrome. "
                "Ledger passed again after confirming both agents disconnected."
            )
        finally:
            sleep_previews(app)


if __name__ == "__main__":
    run()
