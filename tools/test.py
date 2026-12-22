import copy
import json
import pathlib
import re
import tomllib

import yaml
from jsonschema import Draft202012Validator as V
from jsonschema import FormatChecker, ValidationError

root = pathlib.Path(".")


def read(p):
    return (root / p).read_text()


def data(p):
    return json.loads(read(p))


def toml(p):
    return tomllib.loads(read(p))


tools = data("contract/tools.json")["tools"]
schemas = {tool["name"]: tool for tool in tools}
assert len(schemas) == len(tools) == 11
for tool in tools:
    for ty in ["inputSchema", "outputSchema"]:
        V.check_schema(tool[ty])
        assert tool[ty]["additionalProperties"] == False


def validate(n, a, t="inputSchema"):
    V(schemas[n][t], format_checker=FormatChecker()).validate(a)


seen = set()
exam = data("contract/walkthrough.json")
errors = data("contract/errors.json")
for row in exam + errors:
    n = row["call"]["name"]
    seen.add(n)
    validate(n, row["call"]["arguments"])
    r = row["result"]
    assert r["isError"] != r["structuredContent"]["ok"]
    assert json.loads(r["content"][0]["text"]) == r["structuredContent"]
    validate(n, r["structuredContent"], "outputSchema")
assert seen == set(schemas)
print(
    len(tools) * 2,
    "schemas, all tools,",
    len(exam),
    "success examples and",
    len(errors),
    "error results OK",
)
p = "/example/app"
bad = [
    ("start", {"worktree": p, "plan_id": "p"}),
    ("logs", {"worktree": p, "service": "api", "lines": 201}),
    ("inspect", {"worktree": "../escape"}),
    ("add", {"worktree": p, "app": "../other"}),
    ("add", {"worktree": p, "app": "/etc"}),
    ("add", {"worktree": p, "app": "apps/../../other"}),
    ("add", {"worktree": p, "confirmed": True}),
    ("retire", {"worktree": p, "into": "--force", "request_id": "x"}),
    ("retire", {"worktree": p, "request_id": "x", "confirmed": True}),
    ("retire", {"worktree": p, "remove_data": True, "request_id": "x"}),
    ("release", {"worktree": p, "lease_id": "a", "request_id": "r", "all": True}),
    (
        "check",
        {
            "worktree": p,
            "lease_id": "a",
            "request_id": "r",
            "check": "api.x",
            "cmd": "echo",
        },
    ),
    ("plan", {"worktree": p, "private_services": ["a", "a"]}),
]
for n, arg in bad:
    try:
        validate("stack_" + n, arg)
    except ValidationError:
        continue
    raise ValueError(n)
print(len(bad), "negative input tests passed")
for key in schemas:
    assert key in read("contract/MCP.md")
for client in ["codex", "claude"]:
    skillfiles = list((root / "skills" / client).rglob("SKILL.md"))
    assert len(skillfiles) == 2
    texts = []
    for file in skillfiles:
        tmp = file.read_text()
        meta = yaml.safe_load(tmp.split("---")[1])
        assert meta["name"] == file.parent.name
        texts.append(tmp)
    assert set(schemas) == set(re.findall(r"\bstack_[a-z]+", " ".join(texts)))
    for y in (root / "skills" / client).rglob("*.yaml"):
        cfg = yaml.safe_load(y.read_text())["interface"]
        assert 25 <= len(cfg["short_description"]) <= 64
        assert "$" + y.parent.parent.name in cfg["default_prompt"]
assert (
    toml("examples/clients/codex.toml")["mcp_servers"]["devstack"]["command"]
    == data("examples/clients/claude.json")["mcpServers"]["devstack"]["command"]
)
print("Skill names, tool coverage and client fragments OK")
catalog = toml("examples/machine.toml")
allsvc = {}
for project in ["ledger", "letters"]:
    src = toml(f"examples/{project}/cradle.toml")
    model = yaml.safe_load(read(f"examples/{project}/compose.yaml"))["services"]
    assert src["project"] == project
    assert set(src["services"]) == set(model)
    assert set(src["entrypoints"]).issubset(model)
    for c in src["checks"].values():
        assert src["services"][c["service"]]["scope"] == "worktree"
    for name, svc in src["services"].items():
        if "provider" in svc:
            assert svc["provider"] in catalog["providers"]
        for key, val in svc.get("env", {}).items():
            for a in re.findall(r"[{]([a-z]+)[.]", val):
                assert a in model[name]["depends_on"]
    allsvc[project] = src["services"]


def simulate(active):
    instances = {}
    for p, w in active:
        for k, svc in allsvc[p].items():
            if svc["scope"] == "worktree" or k == "pdf" and w == "invoices":
                uid = (p, w, k)
            elif svc["scope"] == "machine":
                uid = ("machine", svc["provider"])
                svc = catalog["providers"][svc["provider"]]
            else:
                uid = (p, k)
            instances[uid] = svc["estimate_mib"]
    return len(instances), sum(instances.values())


main = ("ledger", "main")
letters = ("letters", "main")
inv = ("ledger", "invoices")
states = [[main], [main, letters], [main, letters, inv], [main, letters], [letters], []]
last = 0
for active in states:
    count, weight = simulate(active)
    delta = weight - last
    last = weight
    phrase = f"{delta:,}" if delta >= 0 else f"−{-delta:,}"
    assert f"| {phrase} | {count} |" in read("docs/Example-catalog.md"), (phrase, count)
    print("stack totals / MiB", count, weight, delta)
plan = next(row for row in exam if row["call"]["name"] == "stack_plan")["result"][
    "structuredContent"
]["data"]
assert (
    sum(s["additional_mib"] for s in plan["placements"])
    == plan["additional_mib"]
    == simulate(states[2])[1] - simulate(states[1])[1]
)
assert simulate([main, letters, inv, inv]) == simulate([main, letters, inv])
assert (
    simulate([main, letters, ("ledger", "alt")])[1] - simulate([main, letters])[1]
    == 768
)
print("Fixture placement arithmetic, estimate and duplicate acquisition OK")


for f in [
    root / name for name in ("README.md", "AGENTS.md", "CONTRIBUTING.md", "SECURITY.md")
] + [
    p
    for folder in ("docs", "contract", "skills", "results")
    for p in (root / folder).rglob("*.md")
]:
    s = f.read_text()
    assert s.count(chr(96) * 3) % 2 == 0
    for ref in re.findall(r"\]\(([^)]*)\)", s):
        if ref.startswith("https://"):
            continue
        name, _, anchor = ref.partition("#")
        other = (f.parent / name).resolve() if name else f.resolve()
        assert other.is_file() or (other.is_dir() and not anchor), (f, ref)
        if anchor:
            ids = [
                re.sub("[^a-z0-9 -]", "", h.lower()).replace(" ", "-")
                for h in re.findall(r"^#+ (.*)$", other.read_text(), re.MULTILINE)
            ]
            assert anchor in ids, (anchor, ids)
print("Markdown internal links OK")
for tool in ("stack_status", "stack_handoff"):
    val = next(
        z["result"]["structuredContent"]
        for z in exam
        if z["call"]["name"] == tool
        and z["result"]["structuredContent"]["data"].get("urls")
    )
    for link in [
        "https://web-feature.localhost",
        "https://preview-7.localhost:18443",
        "https://api.localhost:65535/",
    ]:
        check = copy.deepcopy(val)
        check["data"]["urls"] = [link]
        validate(tool, check, "outputSchema")
    for link in [
        "http://web-feature.localhost:18080",
        "http://pdf:3000",
        "https://localhost:443",
        "https://.localhost",
        "https://preview.localhost.evil",
        "https://www.example.com",
        "https://user:pass@web.localhost",
        "https://preview.localhost:65536",
        "https://preview.localhost:0",
        "https://preview.localhost?foo",
    ]:
        check = copy.deepcopy(val)
        check["data"]["urls"] = [link]
        try:
            validate(tool, check, "outputSchema")
        except ValidationError:
            continue
        raise ValueError((tool, link))
print(
    "Both app URL schemas accepted 3 canonical URLs and rejected 10 invalid URLs each"
)
