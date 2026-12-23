"""Drive real client processes against disposable Cradle registrations.

Codex uses the desktop app server's ephemeral threads and direct tool API.
Claude Code receives deterministic tool requests from a loopback-only fixture.
These tests exercise discovery, tool dispatch and exits, not model judgment or
the desktop windows. They never need a provider account or the user's profile.
"""

import json
import os
import queue
import runpy
import secrets
import shutil
import subprocess as sp
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
CODEX = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex"
SKILLS = {"devstack-worktree", "devstack-onboard"}
TOOLS = {
    t["name"]: t
    for t in json.loads((BASE / "contract/tools.json").read_text())["tools"]
}
MCP = "mcp__devstack__"
Client = runpy.run_path(str(BASE / "tools/test-clients.py"))["Client"]


def connect(home, path, role):
    home = Path(home).resolve()
    path = Path(path).resolve()
    root = home.parent
    assert root.parent == Path("/private/tmp") and root.name.startswith(
        ("cradle-catalog-", "cr-disconnect-")
    )
    assert path.parent == root and (root / "devstack-mcp").is_file()
    return {"codex": Codex, "claude": Claude}[role](home, path, role)


class Process(Client):
    def __init__(self, home, path, role):
        self.label, self.worktree = role, str(path)
        self.i = 0
        self.tools = TOOLS
        self.messages = queue.Queue()
        self.env = {
            "HOME": str(home),
            "PATH": "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            "CRADLE_RUNNING_ONLY": "1",
        }
        self.server = None
        self.p = None
        try:
            self.boot(home)
        except BaseException:
            self.close()
            raise

    def launch(self, cmd, port=None):
        policy = '(version 1)(allow default)(deny network-outbound (remote ip "*:*"))'
        if port:
            policy += f'(allow network-outbound (remote ip "localhost:{port}"))'
        self.p = sp.Popen(
            ["/usr/bin/sandbox-exec", "-p", policy, *cmd],
            env=self.env,
            cwd=self.worktree,
            stdin=sp.PIPE,
            stdout=sp.PIPE,
            stderr=sp.DEVNULL,
            text=True,
        )

        def read():
            try:
                for line in self.p.stdout:
                    self.messages.put(json.loads(line))
            finally:
                self.messages.put(None)

        threading.Thread(target=read, daemon=True).start()

    def receive(self, deadline):
        try:
            msg = self.messages.get(timeout=max(0, deadline - time.monotonic()))
        except queue.Empty as exc:
            raise TimeoutError(f"{self.label} client response timed out") from exc
        if msg is None:
            raise RuntimeError(f"{self.label} client closed unexpectedly")
        return msg

    def close(self):
        try:
            if self.p is not None and self.p.poll() is None:
                self.p.stdin.close()
                try:
                    self.p.wait(15)
                except sp.TimeoutExpired:
                    self.p.terminate()
                    self.p.wait(10)
                    raise
        finally:
            if self.server:
                self.server.shutdown()
                self.server.server_close()
                self.server = None


class Codex(Process):
    def request(self, method, params):
        self.i += 1
        self.write({"id": self.i, "jsonrpc": "2.0", "method": method, "params": params})
        deadline = time.monotonic() + 90
        while True:
            item = self.receive(deadline)
            if "id" not in item:
                continue
            assert item["id"] == self.i and "result" in item, (
                method,
                item.get("error", {}).get("code"),
            )
            return item["result"]

    def boot(self, home):
        self.env["CODEX_HOME"] = str(home / ".codex")
        self.launch([os.environ.get("CRADLE_CODEX", CODEX), "app-server"])
        info = self.request(
            "initialize",
            {
                "clientInfo": {"name": "cradle-test", "version": "1.0"},
                "capabilities": {"experimentalApi": True},
            },
        )
        assert Path(info["codexHome"]) == home / ".codex"
        self.write({"jsonrpc": "2.0", "method": "initialized", "params": {}})
        skills = self.request(
            "skills/list", {"cwds": [self.worktree], "forceReload": True}
        )
        found = {
            s["name"]
            for s in skills["data"][0]["skills"]
            if s.get("enabled", True) and Path(s["path"]).is_relative_to(home)
        }
        assert SKILLS <= found
        thread = self.request(
            "thread/start",
            {
                "cwd": self.worktree,
                "ephemeral": True,
                "approvalPolicy": "never",
                "sandbox": "read-only",
            },
        )
        self.thread = thread["thread"]["id"]
        for _ in range(20):
            status = self.request("mcpServerStatus/list", {"threadId": self.thread})
            if any(
                s["name"] == "devstack" and set(s["tools"]) == set(TOOLS)
                for s in status["data"]
            ):
                return
            time.sleep(0.25)
        raise RuntimeError(f"Codex did not discover all {len(TOOLS)} Cradle tools")

    def rpc(self, method, params):
        assert method == "tools/call"
        return self.request(
            "mcpServer/tool/call",
            {
                "threadId": self.thread,
                "server": "devstack",
                "tool": params["name"],
                "arguments": params["arguments"],
            },
        )


class LocalMessages(BaseHTTPRequestHandler):
    """Supply exactly one preselected tool block, then acknowledge its result."""

    def log_message(self, *args):
        pass

    def do_POST(self):
        fixture = self.server
        if (
            self.headers.get("x-api-key") != fixture.key
            or self.path.split("?")[0] != "/v1/messages"
        ):
            self.send_error(404)
            return
        size = int(self.headers["Content-Length"])
        assert 0 < size < 8 * 1024 * 1024
        req = json.loads(self.rfile.read(size))
        assert req["stream"] and {
            x["name"] for x in req["tools"] if x["name"].startswith(MCP)
        } == {MCP + t for t in TOOLS}
        call, params = fixture.current
        content = req["messages"][-1]["content"]
        done = isinstance(content, list) and any(
            b.get("tool_use_id") == call for b in content
        )
        if done:
            block = {"type": "text", "text": ""}
            delta = {"type": "text_delta", "text": "Recorded"}
        else:
            block = {
                "type": "tool_use",
                "id": call,
                "name": MCP + params["name"],
                "input": {},
            }
            delta = {
                "type": "input_json_delta",
                "partial_json": json.dumps(params["arguments"]),
            }
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(event, **data):
            payload = json.dumps(dict(type=event, **data))
            self.wfile.write(f"event: {event}\ndata: {payload}\n\n".encode())

        send(
            "message_start",
            message={
                "id": "msg_" + secrets.token_hex(8),
                "type": "message",
                "role": "assistant",
                "model": req["model"],
                "content": [],
                "stop_reason": None,
                "stop_sequence": None,
                "usage": {"input_tokens": 1, "output_tokens": 0},
            },
        )
        send("content_block_start", index=0, content_block=block)
        send("content_block_delta", index=0, delta=delta)
        send("content_block_stop", index=0)
        send(
            "message_delta",
            delta={
                "stop_reason": "end_turn" if done else "tool_use",
                "stop_sequence": None,
            },
            usage={"output_tokens": 1},
        )
        send("message_stop")


class Claude(Process):
    def boot(self, home):
        config = home / "Library/Application Support/Claude/claude_desktop_config.json"
        settings = json.loads(config.read_text())
        assert settings["mcpServers"] == {
            "devstack": {
                "command": str(home.parent / "devstack-mcp"),
                "args": ["--client", "claude"],
            }
        }
        cli = shutil.which("claude")
        assert cli, "Install Claude Code to run this test"
        self.server = HTTPServer(("127.0.0.1", 0), LocalMessages)
        self.server.key = secrets.token_hex(24)
        port = self.server.server_port
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.env.update(
            CLAUDE_CONFIG_DIR=str(home / ".claude"),
            CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
            CLAUDE_CODE_DISABLE_AUTO_MEMORY="1",
            DISABLE_AUTOUPDATER="1",
            ENABLE_TOOL_SEARCH="false",
            ANTHROPIC_BASE_URL=f"http://127.0.0.1:{port}",
            ANTHROPIC_API_KEY=self.server.key,
        )
        self.launch(
            [
                cli,
                "-p",
                "--strict-mcp-config",
                "--mcp-config",
                config,
                "--no-session-persistence",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--tools",
                "",
                "--allowedTools",
                "mcp__devstack",
                "--permission-mode",
                "dontAsk",
            ],
            port,
        )
        self.initialized = False

    def rpc(self, method, params):
        assert method == "tools/call" and params["name"] in TOOLS
        call = "toolu_" + secrets.token_hex(12)
        self.server.current = (call, params)
        self.write(
            {
                "type": "user",
                "message": {
                    "role": "user",
                    "content": "Run the next Cradle fixture step.",
                },
            }
        )
        deadline = time.monotonic() + 95
        reply = None
        while True:
            msg = self.receive(deadline)
            if msg.get("subtype") == "init":
                assert msg["cwd"] == self.worktree and SKILLS <= set(msg["skills"])
                assert {MCP + t for t in TOOLS} <= set(msg["tools"])
                self.initialized = True
            if msg["type"] == "user":
                for part in msg["message"]["content"]:
                    if part.get("tool_use_id") == call:
                        assert reply is None
                        content = part["content"]
                        if isinstance(content, str):
                            content = [{"type": "text", "text": content}]
                        body = json.loads(content[0]["text"])
                        reply = {
                            "content": content,
                            "structuredContent": body,
                            "isError": part.get("is_error", False),
                        }
            if msg["type"] == "result":
                assert (
                    self.initialized and reply is not None and not msg.get("is_error")
                )
                return reply
