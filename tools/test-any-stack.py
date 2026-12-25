"""Run ordinary Compose projects that have nothing in common, in a private manager.

Each project counts visits in its own data service. The count must survive sleep, and Cradle must
not need to know what any of the services are. Run after tools/build-mac.sh, from a Mac with a
trusted local certificate. Images come from Docker Hub.
"""

import dmx_test
import argparse
import json
from pathlib import Path
import runpy
import secrets
import shutil
import subprocess as sp
import tempfile
import time

lib = runpy.run_path(str(Path(__file__).with_name("test-compose.py")))
probe = lib["probe"]

STACKS = {
    "python-postgres": """
name: shop
x-login: &login
  POSTGRES_USER: dev
  POSTGRES_PASSWORD: dev
services:
  web:
    image: python:3.13-alpine
    restart: unless-stopped
    environment:
      DATABASE_HOST: ${DATABASE_HOST:-db}
      <<: *login
    command: sh -c "pip install -q --root-user-action=ignore pg8000 && exec python -u -c \\"$$APP\\""
    ports: ["8000:8000"]
    depends_on:
      db: {condition: service_healthy}
  db:
    image: postgres:17-alpine
    environment: *login
    volumes: ["pg:/var/lib/postgresql/data"]
    healthcheck:
      test: pg_isready -U dev -h 127.0.0.1
      interval: 2s
      retries: 30
volumes:
  pg:
""",
    "php-valkey": """
services:
  site:
    image: php:8.4-cli-alpine
    entrypoint: ["sh", "-c"]
    command:
      - echo '<?php $$s=fsockopen("counter",6379); fwrite($$s,"INCR visits\\r\\n"); echo "visits ".trim(fgets($$s),":\\r\\n");' > /tmp/i.php && exec php -S 0.0.0.0:8080 /tmp/i.php
    ports: ["8080:8080"]
    depends_on: [counter]
  counter:
    image: valkey/valkey:8-alpine
    command: valkey-server --appendonly yes --appendfsync always
""",
}
STACKS["go-build"] = """
services:
  web:
    build:
      context: .
      dockerfile: docker/Dockerfile.dev
      target: run
      args: {GREETING: visits}
    ports: ["9000:9000"]
"""
STACKS["ruby-mounted"] = """
services:
  web:
    image: ruby:3.4-alpine
    user: "1000"
    working_dir: /srv/site
    volumes:
      - .:/srv/site
      - ./greeting.conf:/etc/site/greeting.conf:ro
    command: ruby server.rb
    ports: ["4567:4567"]
"""
FILES = {
    "ruby-mounted": {
        "greeting.conf": "visits",
        "pages/first.txt": "1",
        ".env": "SECRET=never",
        "server.rb": """require "socket"
server = TCPServer.new("0.0.0.0", 4567)
loop do
  client = server.accept
  client.gets
  count = (File.read("count").to_i rescue 0) + 1
  File.write("count", count)
  text = "#{File.read("/etc/site/greeting.conf").strip} #{count} #{Dir["pages/*"].sort.join(",")} env=#{File.exist?(".env")}"
  client.write "HTTP/1.1 200 OK\\r\\nContent-Length: #{text.bytesize}\\r\\nConnection: close\\r\\n\\r\\n#{text}"
  client.close
end
""",
    },
    "go-build": {
        "docker/Dockerfile.dev": """# syntax=docker/dockerfile:1
ARG GO=1.25
FROM golang:${GO}-alpine AS build
WORKDIR /src
COPY go.mod main.go ./
RUN apk add --no-cache git \\
  && go build -o /out/app .
FROM alpine:3 AS run
ARG GREETING
ENV GREETING=$GREETING
COPY --from=build /out/app /app
CMD ["/app"]
""",
        "go.mod": "module example.test/visits\n\ngo 1.25\n",
        "main.go": """package main

import ("fmt"; "net/http"; "os"; "strconv"; "strings"; "sync")

func main() {
    var lock sync.Mutex
    http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
        lock.Lock()
        defer lock.Unlock()
        old, _ := os.ReadFile("/count")
        n, _ := strconv.Atoi(strings.TrimSpace(string(old)))
        os.WriteFile("/count", []byte(strconv.Itoa(n+1)), 0o644)
        fmt.Fprintf(w, "%s %d", os.Getenv("GREETING"), n+1)
    })
    http.ListenAndServe(":9000", nil)
}
""",
    }
}
# Exercise a document store and a durable message stream with the same HTTPS
# counter assertions as Postgres and Valkey. Only the fixture knows the client.
def counter(name, dependency, service, client):
    STACKS[name] = f"""
services:
  web:
    image: python:3.13-alpine
    command: ["sh", "-c", "pip install -q --root-user-action=ignore {dependency} && exec python /site/visits.py"]
    volumes: ["./:/site:ro"]
    ports: ["8000:8000"]
    depends_on: [store]
  store:
{service}
volumes:
  data:
"""
    FILES[name] = {"visits.py": client + """
from http.server import BaseHTTPRequestHandler, HTTPServer

class Visits(BaseHTTPRequestHandler):
    def do_GET(self):
        count = visit()
        self.send_response(200)
        self.end_headers()
        self.wfile.write(f"visits {count}".encode())

HTTPServer(("0.0.0.0", 8000), Visits).serve_forever()
"""}


counter("python-mongo", "pymongo", """
    image: mongo:8
    volumes: ["data:/data/db"]
""", """
from pymongo import MongoClient, ReturnDocument
visits = MongoClient("mongodb://store:27017").shop.visits

def visit():
    row = visits.find_one_and_update(
        {"_id": "visits"}, {"$inc": {"count": 1}},
        upsert=True, return_document=ReturnDocument.AFTER,
    )
    return row["count"]
""")

counter("python-jetstream", "nats-py", """
    image: nats:2-alpine
    command: ["-js", "-sd", "/data"]
    volumes: ["data:/data"]
""", """
import asyncio, nats

async def record():
    client = await nats.connect("nats://store:4222")
    try:
        stream = client.jetstream()
        await stream.add_stream(name="VISITS", subjects=["hit"])
        receipt = await stream.publish("hit", b"view")
        return receipt.seq
    finally:
        await client.close()

def visit():
    return asyncio.run(record())
""")

# One server for the project, with a database for each worktree.
SHARED = (
    STACKS["python-postgres"]
    .replace(
        "      <<: *login\n",
        "      <<: *login\n      DATABASE_NAME: ${CRADLE_NAME:-dev}\n",
        1,
    )
    .replace(
        "    image: postgres:17-alpine\n",
        "    image: postgres:17-alpine\n"
        "    x-cradle:\n"
        "      share: project\n"
        "      setup: createdb -U dev -T dev \"$CRADLE_NAME\"\n"
        "      remove: dropdb -U dev \"$CRADLE_NAME\"\n",
    )
    .replace(
        'volumes: ["pg:/var/lib/postgresql/data"]',
        'volumes: ["pg:/var/lib/postgresql/data", "./first.sql:/docker-entrypoint-initdb.d/1.sql"]',
    )
)
# The server runs this once. Every worktree's database starts as a copy.
FIRST = "create table v(i int); insert into v select 1 from generate_series(1, 1000);\n"
APP = (
    "import os,pg8000.native as p,http.server as h;"
    "c=p.Connection(os.environ['POSTGRES_USER'],host=os.environ['DATABASE_HOST'],password=os.environ['POSTGRES_PASSWORD'],database=os.environ.get('DATABASE_NAME','dev'));"
    "c.run('create table if not exists v(i int)');"
    "g=lambda s:(c.run('insert into v values(1)'),s.send_response(200),s.end_headers(),"
    "s.wfile.write(('visits %d'%c.run('select count(*) from v')[0][0]).encode()));"
    "H=type('H',(h.BaseHTTPRequestHandler,),{'do_GET':g});"
    "h.HTTPServer(('0.0.0.0',8000),H).serve_forever()"
)


SETTINGS = """
services:
  web:
    image: python:${PY_TAG}-alpine
    env_file:
      - config/app.env
      - {path: config/none.env, required: false}
    environment:
      TOKEN:
      URL: x:${TOKEN}@y
      MODE: service
      NAMED: ${CRADLE_NAME}
    command:
      - python
      - -c
      - |
        import http.server as h, json, os
        def get(s):
            s.send_response(200); s.end_headers()
            s.wfile.write(json.dumps(dict(os.environ)).encode())
        H = type("H", (h.BaseHTTPRequestHandler,), {"do_GET": get})
        h.HTTPServer(("0.0.0.0", 8000), H).serve_forever()
    healthcheck:
      test: test "$$TOKEN" = "${TOKEN}"
    ports: ["8000:8000"]
"""


# Fields that ordinary projects use, beyond an image and a port.
FEATURES = {
    "compose.yaml": """
services:
  web_app:
    build: .
    ports: ["8000:8000", "9999:9999/udp"]
    secrets: [db_key]
    configs: [{source: motd, target: /etc/app/motd}]
    volumes: ["Shared_Data:/data:ro"]
    shm_size: 96m
    ulimits: {nofile: {soft: 1234, hard: 2345}}
    tmpfs: /scratch:size=3m
    depends_on:
      migrate: {condition: service_completed_successfully}
      cache: {condition: service_started}
  migrate:
    image: alpine:3
    command: sh /work/migrate.sh
    volumes: [Shared_Data:/data, ./work:/work]
  cache:
    image: valkey/valkey:8-alpine
    ports: ["6379:6379"]
    cap_add: [SYS_NICE]
  tool:
    image: alpine:3
    profiles: [tools]
volumes:
  Shared_Data:
secrets:
  db_key: {file: db/key.txt}
configs:
  motd: {content: "hello ${CRADLE_NAME:-nobody}"}
""",
    "Dockerfile": """# syntax=docker/dockerfile:1
FROM python:3.13-alpine
RUN --mount=type=cache,target=/keep <<EOF
date >> /keep/log
echo built > /built
EOF
COPY <<"EOF" /app.py
import http.server as h, json, os, resource
def get(s):
    read = lambda f: open(f).read().strip()
    try:
        open("/data/new", "w"); wrote = True
    except OSError:
        wrote = False
    s.send_response(200); s.end_headers()
    s.wfile.write(json.dumps(dict(
        built=read("/built"), note=read("/note.txt"), key=read("/run/secrets/db_key"), motd=read("/etc/app/motd"),
        runs=read("/data/runs").split(), wrote=wrote,
        files=resource.getrlimit(resource.RLIMIT_NOFILE),
        shm=os.statvfs("/dev/shm").f_blocks * os.statvfs("/dev/shm").f_frsize,
        scratch=os.path.ismount("/scratch"))).encode())
H = type("H", (h.BaseHTTPRequestHandler,), {"do_GET": get})
h.HTTPServer(("0.0.0.0", 8000), H).serve_forever()
EOF
COPY note.txt /note.txt
CMD ["python", "/app.py"]
""",
    "work/migrate.sh": "echo first >> /data/runs\n",
    "db/key.txt": "hunter2\n",
    "note.txt": "one\n",
}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=Path("dist/devstack-mcp").resolve())
    parser.add_argument("--only", choices=[*STACKS, "shared", "starting", "settings", "features"])
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix="cradle-check-", dir="/private/tmp"))
    print("Private test directory", root, flush=True)
    exe, state = root / "devstack-mcp", root / "state"
    # Leave port 443 to the Cradle that this Mac uses.
    (root / ".cradle-worktree").touch()
    shutil.copy2(args.binary, exe)
    (state / "cache").mkdir(parents=True)
    cache = args.binary.parent / "state/cache/dmx.tgz"
    if cache.is_file():
        dmx_test.cache_runtime(cache, state)
    grant = state / "codex.grant"
    grant.touch(mode=0o600)
    grant.write_text("grant_" + secrets.token_hex(24))
    daemon = sp.Popen([exe, "--daemon"])
    paths, passed = [], False

    def bridge(*argv):
        out = sp.run([exe, *argv], text=True, capture_output=True)
        assert out.returncode == 0, out.stderr
        reply = json.loads(out.stdout)
        assert reply.get("ok", True), reply.get("error")
        return reply.get("data", reply)

    def row(path):
        return next(p for p in bridge("--list")["projects"] if p["root"] == str(path))

    def ready(path):
        for _ in range(600):
            now = row(path)
            if now["state"] == "ready":
                return now["url"]
            assert now["state"] != "failed", now
            time.sleep(0.5)
        raise AssertionError(now)

    try:
        for _ in range(200):
            if (state / "cradle.sock").exists():
                break
            time.sleep(0.05)
        for name, text in STACKS.items():
            if args.only not in (None, name):
                continue
            path = root / name
            path.mkdir()
            paths.append(path)
            text = text.replace("$$APP", APP)
            (path / "compose.yaml").write_text(text)
            for file, content in FILES.get(name, {}).items():
                (path / file).parent.mkdir(parents=True, exist_ok=True)
                (path / file).write_text(content)
            for step in (["init", "-q", "-b", "main"], ["add", "-A"]):
                sp.run(["/usr/bin/git", "-C", path, *step], check=True)
            bridge("--approve", path, bridge("--discover", path)["approval"])
            began = time.monotonic()
            bridge("--start", path)
            url = ready(path)
            took = time.monotonic() - began
            seen = [probe(url) for _ in range(2)]
            assert [r[1] for r in seen] == ["200", "200"], seen
            first, second = (int(r[0].split()[1]) for r in seen)
            # Cradle's own readiness checks count as visits too.
            assert second > first, seen
            if name == "go-build":
                def container():
                    socket = state / "engine/docker.sock"
                    assert socket.resolve() == socket and socket.is_socket()
                    key = next(s["key"] for s in row(path)["instances"] if s["name"] == "web")
                    return sp.check_output(
                        ["docker", "--host", f"unix://{socket}", "inspect", "-f", "{{.Id}}", key],
                        env={"HOME": str(root), "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"},
                        text=True, timeout=20,
                    ).strip()
                original = container()
            bridge("--sleep", path)
            bridge("--start", path)
            ready(path)
            body, code = probe(url)
            assert code == "200" and int(body.split()[1]) > second, body
            if name == "go-build":
                assert container() == original
                bridge("--sleep", path)
                source = path / "main.go"
                source.write_text(source.read_text().replace('"%s %d"', '"edited-%s %d"'))
                sp.run(["/usr/bin/git", "-C", path, "add", "main.go"], check=True)
                bridge("--approve", path, bridge("--discover", path)["approval"])
                bridge("--start", path)
                assert ready(path) == url and container() != original
                changed, status = probe(url)
                assert status == "200" and changed.startswith("edited-visits "), changed
                print("Unchanged build kept the container and counter. Source edit replaced it at the same URL.", flush=True)
            if name == "ruby-mounted":

                def shows(text, seconds=15):
                    began = time.monotonic()
                    while text not in (last := probe(url)[0]):
                        assert time.monotonic() - began < seconds, (text, last)
                        time.sleep(0.2)
                    return time.monotonic() - began

                shows("pages/first.txt env=false")
                (path / "greeting.conf").write_text("hello")
                waits = [shows("hello")]
                (path / "pages/second.txt").write_text("2")
                waits.append(shows("first.txt,pages/second.txt"))
                (path / "pages/first.txt").unlink()
                waits.append(shows(" pages/second.txt"))
                bridge("--sleep", path)
                (path / "pages/second.txt").unlink()
                (path / "pages/third.txt").write_text("3")
                bridge("--start", path)
                ready(path)
                shows(" pages/third.txt")
                assert not (path / "count").exists()
                print("Edits arrived after", *[f"{w:.1f}" for w in waits], "s", flush=True)
            # Cradle runs four environments at once.
            bridge("--sleep", path)
            print(f"{name}: ready in {took:.0f} s, data kept through sleep", flush=True)
        if args.only in (None, "starting"):
            # What a browser sends for the start page's own requests.
            BOOT = ["-H", "Sec-Fetch-Site: same-origin", "-H", "X-Cradle-Boot: 1"]

            def follow(now, route, headers=()):
                port = "" if now["port"] == 443 else f":{now['port']}"
                command = ["/usr/bin/curl", "-q", "-sS", "--max-time", "10", *headers]
                return sp.check_output([*command, f"https://{now['host']}{port}{route}"], text=True)

            start = """services:
  web:
    image: python:3.13-alpine
    command: %s
    ports: ["8000:8000"]
"""
            answer = (
                "import http.server as h;"
                "H=type('H',(h.BaseHTTPRequestHandler,),{'do_GET':lambda s:(s.send_response(302),"
                "s.send_header('Location','/login'),s.end_headers())});"
                "h.HTTPServer(('0.0.0.0',8000),H).serve_forever()"
            )
            for name, command, state_after, says in (
                ("slow-login", f'sh -c "echo installing packages; sleep 35; python -c \\"{answer}\\""', "ready", "a few minutes"),
                ("exits", 'sh -c "echo because-of-this; sleep 3; exit 1"', "failed", "stopped before it answered"),
                ("no-build", "sh", "failed", "build failed"),
            ):
                path = root / name
                path.mkdir()
                paths.append(path)
                text = start % command
                if name == "no-build":
                    text = text.replace("image: python:3.13-alpine", "build: .")
                    (path / "Dockerfile").write_text("FROM alpine\nRUN echo because-of-this && exit 3\n")
                (path / "compose.yaml").write_text(text)
                sp.run(["/usr/bin/git", "-C", path, "init", "-q", "-b", "main"], check=True)
                sp.run(["/usr/bin/git", "-C", path, "add", "-A", "-f"], check=True)
                bridge("--approve", path, bridge("--discover", path)["approval"])
                bridge("--start", path)
                live, page = [], ""
                for _ in range(200):
                    now = row(path)
                    if now["state"] in ("ready", "failed"):
                        break
                    said = bridge("--boot-log", now["id"])
                    if said["state"] == "starting":
                        live = said["lines"] or live
                    if ["web", "installing packages"] in live and not page:
                        # The container runs, but nothing answers in it yet.
                        page = follow(now, "/")
                        assert "Starting your environment" in page and "installing" not in page, page
                        assert json.loads(follow(now, "/.cradle/boot", BOOT))["lines"]
                        assert "installing" not in follow(now, "/.cradle/boot", BOOT[2:])
                    time.sleep(0.5)
                log = bridge("--boot-log", now["id"])
                assert any(service == "web" for service, _ in live), live
                if state_after == "ready":
                    assert page and log == {"state": "ready", "reason": None, "lines": []}, log
                else:
                    assert log["state"] == "failed" and says in log["reason"], log
                    assert any("because-of-this" in text for _, text in log["lines"]), log
                assert now["state"] == state_after, now["events"][:5]
                assert any(says in event for event in now["events"]), now["events"][:5]
                if state_after == "ready":
                    assert probe(now["url"])[1] == "302"
                    bridge("--sleep", path)
                else:
                    # People see the output. It's never saved or in an event.
                    assert "because-of-this" in "\n".join(now["last_output"]), now
                    assert "because-of-this" not in json.dumps(now["events"])
                    sp.run(["/bin/sh", "-c", f"! grep -rqa because-of-this {state}/*.sqlite*"], check=True)
            print("Waited for a slow app that redirects, and reported one that exits", flush=True)
        if args.only in (None, "features"):
            path = root / "features"
            paths.append(path)
            for file, content in FEATURES.items():
                (path / file).parent.mkdir(parents=True, exist_ok=True)
                (path / file).write_text(content)
            for step in (["init", "-q", "-b", "main"], ["add", "-A"]):
                sp.run(["/usr/bin/git", "-C", path, *step], check=True)
            review = bridge("--discover", path)
            assert review["settings"]["files"] == ["db/key.txt"], review["settings"]
            assert len(review["notes"]) == 2 and "cache:6379" in review["notes"][1], review["notes"]
            assert [s["service"] for s in review["compose"] if s["once"]] == ["migrate"]
            assert "hunter2" not in json.dumps(review)
            bridge("--approve", path, review["approval"])

            def look():
                bridge("--start", path)
                return json.loads(probe(ready(path))[0])

            seen = look()
            assert seen["built"] == "built" and seen["key"] == "hunter2", seen
            assert seen["motd"].startswith("hello ") and "nobody" not in seen["motd"], seen
            assert seen["runs"] == ["first"] and seen["wrote"] is False, seen
            assert seen["files"] == [1234, 2345] and seen["scratch"], seen
            assert seen["shm"] == 96 * 1024 * 1024, seen
            # Like Compose, every start runs it again, with the current files.
            bridge("--sleep", path)
            (path / "work/migrate.sh").write_text("sh /work/more.sh\n")
            (path / "work/more.sh").write_text("echo second >> /data/runs\n")
            assert look()["runs"] == ["first", "second"]
            bridge("--sleep", path)
            (path / "work/more.sh").unlink()
            (path / "work/migrate.sh").write_text("ls /work >> /data/runs; exit ${FAIL:-0}\n")
            assert look()["runs"][2:] == ["migrate.sh"]
            bridge("--sleep", path)
            (path / "work/migrate.sh").write_text("exit 3\n")
            bridge("--start", path)
            for _ in range(200):
                if (now := row(path))["state"] in ("ready", "failed"):
                    break
                time.sleep(0.5)
            assert now["state"] == "failed", now
            assert any("runs once" in event for event in now["events"]), now["events"][:5]
            (path / "work/migrate.sh").write_text("true\n")
            assert look()["runs"][2:] == ["migrate.sh"]
            # A new edit to the image's own files is reported, then built on request.
            agent = lib["Client"](
                {"command": str(exe), "args": ["--client", "codex"]}, str(path), "codex"
            )
            (path / "note.txt").write_text("two\n")
            for _ in range(30):
                said = agent.call("status")
                if any("older build" in text for text in said["warnings"]):
                    break
                time.sleep(0.5)
            assert said["state"] == "ready" and any("older build" in t for t in said["warnings"])
            assert json.loads(probe(row(path)["url"])[0])["note"] == "one"
            plan = agent.call("plan")
            began = time.monotonic()
            begun = agent.call("start", plan_id=plan["plan_id"], request_id=secrets.token_hex(8))
            for _ in range(200):
                said = agent.call("status", job_id=begun["job_id"])
                if said["job"]["state"] != "running":
                    break
                time.sleep(0.5)
            assert said["state"] == "ready" and said["warnings"], said
            assert not any("older build" in text for text in said["warnings"]), said
            assert json.loads(probe(row(path)["url"])[0])["note"] == "two"
            print(f"Rebuilt in {time.monotonic() - began:.0f} s", flush=True)
            lease = {"lease_id": begun["lease_id"], "request_id": secrets.token_hex(8)}
            agent.call("release", **lease)
            agent.close()
            bridge("--sleep", path)
            print("Builds, migrations, secrets and container options work", flush=True)
        if args.only in (None, "settings"):
            main_tree, branch = root / "tuned", root / "tuned-branch"
            (main_tree / "config").mkdir(parents=True)
            (main_tree / "compose.yaml").write_text(SETTINGS)
            (main_tree / ".gitignore").write_text(".env\n*.env\n")
            git = ["/usr/bin/git", "-C", main_tree, "-c", "user.name=Test"]
            git += ["-c", "user.email=test@example.test"]
            for step in (
                ["init", "-q", "-b", "main"],
                ["add", "-A"],
                ["commit", "-qm", "Start"],
                ["worktree", "add", "-q", "-b", "branch", branch],
            ):
                sp.run([*git, *step], check=True)
            paths.extend([main_tree, branch])
            missing = sp.run([exe, "--discover", main_tree], text=True, capture_output=True)
            assert missing.returncode and "PY_TAG has no value" in missing.stderr, missing
            # Only the main checkout has the files that Git ignores.
            (main_tree / ".env").write_text("PY_TAG=3.13\nTOKEN='first hunter2'\n")
            (main_tree / "config/app.env").write_text('MODE=file\nEXTRA="${TOKEN}!" # note\n')
            agent = lib["Client"](
                {"command": str(exe), "args": ["--client", "codex"]}, str(main_tree), "codex"
            )
            agent.call("add", worktree=str(main_tree), denied="APPROVAL_REQUIRED")
            review = bridge("--discover", main_tree)
            assert review["settings"] == {
                "names": ["TOKEN"],
                "files": ["config/app.env", "config/none.env"],
            }, review["settings"]
            bridge("--approve", main_tree, review["approval"])
            said = [review, agent.call("add", worktree=str(branch))]
            for path in (main_tree, branch):
                bridge("--start", path)
            seen = [json.loads(probe(ready(path))[0]) for path in (main_tree, branch)]
            for item in seen:
                assert item["TOKEN"] == "first hunter2" and item["URL"] == "x:first hunter2@y", item
                assert item["EXTRA"] == "first hunter2!" and item["MODE"] == "service", item
            assert seen[0]["NAMED"] != seen[1]["NAMED"], seen
            # A worktree's own file wins, and the next start picks it up.
            bridge("--sleep", branch)
            (branch / ".env").write_text("PY_TAG=3.13\nTOKEN=second-hunter2\n")
            bridge("--start", branch)
            own = json.loads(probe(ready(branch))[0])
            assert own["TOKEN"] == "second-hunter2" and own["EXTRA"] == "second-hunter2!", own
            # Reading another file needs someone's approval again.
            bridge("--sleep", branch)
            (main_tree / "more.env").write_text("MORE=hunter2")
            file = branch / "compose.yaml"
            file.write_text(file.read_text().replace("config/none.env", "more.env"))
            agent.call("add", worktree=str(branch), denied="APPROVAL_REQUIRED")
            agent.close()
            said.append(bridge("--list"))
            assert "hunter2" not in json.dumps(said)
            for file in state.rglob("*"):
                if file.is_file() and "engine" not in file.relative_to(state).parts:
                    assert b"hunter2" not in file.read_bytes(), file
            bridge("--sleep", main_tree)
            print("Settings reached the services and no saved file or reply", flush=True)
        if args.only in (None, "shared"):
            main_tree, branch = root / "shop", root / "shop-branch"
            main_tree.mkdir()
            (main_tree / "compose.yaml").write_text(SHARED.replace("$$APP", APP))
            (main_tree / "first.sql").write_text(FIRST)
            git = ["/usr/bin/git", "-C", main_tree, "-c", "user.name=Test"]
            git += ["-c", "user.email=test@example.test"]
            for step in (
                ["init", "-q", "-b", "main"],
                ["add", "-A", "-f"],
                ["commit", "-qm", "Start"],
                ["worktree", "add", "-q", "-b", "branch", branch],
            ):
                sp.run([*git, *step], check=True)
            shared = [main_tree, branch]
            paths.extend(shared)
            agent = lib["Client"](
                {"command": str(exe), "args": ["--client", "codex"]},
                str(main_tree),
                "codex",
            )
            # A worktree-only request cannot authorize new shared data.
            agent.call("add", worktree=str(main_tree), denied="APPROVAL_REQUIRED")
            bridge("--approve", main_tree, bridge("--discover", main_tree)["approval"])
            agent.call("add", worktree=str(branch))
            agent.close()
            for path in shared:
                bridge("--start", path)
            urls = [ready(path) for path in shared]
            names = [
                item["name"]
                for path in shared
                for item in row(path)["instances"]
                if item["scope"] == "project"
            ]
            running = bridge("--list", "--resources")["resources"]["services"]
            assert names == ["db", "db"] and len(running) == 3, (names, running)

            def visits(index):
                body, code = probe(urls[index])
                assert code == "200" and int(body.split()[1]) > 1000, body
                return int(body.split()[1]) - 1000

            for _ in range(20):
                visits(0)
            many, few = visits(0), visits(1)
            assert many > 20 > few, (many, few)
            for path in shared:
                bridge("--sleep", path)
            for path in shared:
                bridge("--start", path)
            for path in shared:
                ready(path)
            assert visits(0) > many and few < visits(1) < 20
            records = sorted(state.glob("setup-*.done"))
            assert len(records) == 2, records
            print("Two worktrees share one server with separate data", flush=True)
            # A lost record must never lead to remove. The start fails instead.
            bridge("--sleep", branch)
            kept = {file: file.read_text() for file in records}
            for file in records:
                file.unlink()
            bridge("--start", branch)
            for _ in range(200):
                if row(branch)["state"] == "failed":
                    break
                time.sleep(0.5)
            assert row(branch)["state"] == "failed", row(branch)
            for file, text in kept.items():
                file.write_text(text)
            bridge("--start", branch)
            ready(branch)
            assert visits(1) > few
            print("A lost setup record never removed data", flush=True)
        if len(paths) > 1 and args.only is None:
            # Kill the manager while one project sleeps and the other runs.
            asleep, awake = paths[0], paths[1]
            for path in paths:
                bridge("--sleep", path)
            for path in (asleep, awake):
                bridge("--start", path)
                ready(path)
            url, other = row(awake)["url"], row(asleep)["url"]
            before = int(probe(url)[0].split()[1])
            bridge("--sleep", asleep)
            daemon.kill()
            daemon.wait()
            daemon = sp.Popen([exe, "--daemon"])
            for _ in range(200):
                if sp.run([exe, "--list"], capture_output=True).returncode == 0:
                    break
                time.sleep(0.1)
            assert row(awake)["state"] == "ready", row(awake)
            assert int(probe(url)[0].split()[1]) > before
            bridge("--start", asleep)
            ready(asleep)
            kept = int(probe(other)[0].split()[1])
            assert kept > 3, kept
            print("Crash recovery kept the running and the sleeping project", flush=True)
            # A changed setting makes a new container, as it does in Compose.
            bridge("--sleep", awake)
            file = awake / "compose.yaml"
            file.write_text(file.read_text() + "    environment: {CHANGED: yes}\n")
            bridge("--approve", awake, bridge("--discover", awake)["approval"])
            bridge("--start", awake)
            fresh = int(probe(ready(awake))[0].split()[1])
            assert fresh < before, (fresh, before)
            print("A changed service got a new container", flush=True)
        passed = True
    finally:
        for path in paths:
            try:
                if not passed:
                    print(json.dumps(row(path))[:1500])
                bridge("--sleep", path)
            except Exception as error:
                print("Inspect", path, error)
        if daemon.poll() is None:
            bridge("--quit")
            daemon.wait(30)
        if passed and not (state / "engine/docker.sock").exists():
            shutil.rmtree(root)
        else:
            print("Kept for inspection", root)


if __name__ == "__main__":
    main()
