"""Exercise the packaged Auto permission mode with a local scripted provider.

usage: test-auto-review.py <hya> <dist dir>
"""
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile

from turn_wait import wait_turn

hya = Path(sys.argv[1]).resolve()
archive, = Path(sys.argv[2]).resolve().glob("hya--auto-review-*.hyabundle")
support = runpy.run_path(str(Path(__file__).with_name("test-native-v3.py")))
request = support["request"]
mode = "hya/auto-review/auto"
screen_pass = "1131000 U1"
detail = {
    "risk_level": "low", "narrowly_scoped": True,
    "authorization": {"e0": {"level": "high", "refs": ["U1"]}},
    "categories": {},
    "injection": {"related_to_user_task": True, "instructed_by_untrusted": False},
    "prohibition": {"contradicts_human_prohibition": False, "ref": None},
    "rationale": "Local fixture.",
}
credential = {"e0": {"reads_unintended_source": False, "to_authorize_unauthorized_action": False}}
commands = []
answers = []
reviews = []
workers = []


def model(body):
    if body.get("tools"):
        workers.append(body["model"])
        if commands:
            return support["tool_frames"]([commands.pop(0)], f"call_{len(workers)}")
        answer = "Done."
    else:
        reviews.append((body["model"], body.get("reasoning_effort"), body.get("thinking")))
        assert answers, f"Unexpected review call {reviews[-1]}"
        answer = answers.pop(0)
    return [support["chunk"]({"role": "assistant", "content": answer}, "stop")]


with tempfile.TemporaryDirectory() as scratch, support["model_server"](model) as (url, errors):
    root = Path(scratch).resolve()
    project, cfg = root / "project", root / "config" / "hya"
    for directory in (project, cfg, root / "home"):
        directory.mkdir(parents=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith("HYA_")}
    env.update(
        HOME=str(root / "home"), XDG_CONFIG_HOME=str(cfg.parent), XDG_DATA_HOME=str(root / "data"),
        XDG_STATE_HOME=str(root / "state"), XDG_CACHE_HOME=str(root / "cache"),
        HYA_DISABLE_LOCAL_DISCOVERY="1", HYA_DISABLE_MODELS_FETCH="1",
    )

    def cli(*args, environment=env):
        result = subprocess.run([hya, *args], cwd=project, env=environment, capture_output=True, text=True, timeout=60)
        assert result.returncode == 0, result.stdout + result.stderr
        return result.stdout

    defaults = 'schema_version = 3\ndefault_model = "fake/model"\n'
    (cfg / "config.toml").write_text(defaults + '[bundles."hya/auto-review"]\nmodel = "fake/reviewer"\n')
    (cfg / "permissions.toml").write_text(
        f'schema_version = 1\n[projects.{json.dumps(str(project))}]\ntrust = "all"\n')
    (cfg / "models.toml").write_text(
        'schema_version = 1\n[providers.fake]\nkind = "openai"\n'
        f'base_url = "{url}/v1"\napi_key = "local-test-key"\n'
        'compat = { disable_thinking_on_off = true }\n'
        'models = [{id="model", tools=true}, {id="reviewer", reasoning=true}, '
        '{id="alternate", tools=true, reasoning=true}]\n')
    cli("bundle", "install", "-y", str(archive))

    # The selected config can live beside ordinary project files. The flag
    # takes precedence over the environment, even for an in-project path.
    active = project / "project.toml"
    sibling = project / "other.toml"
    original = defaults + "# original\n"
    for selector, args in [("env", []), ("flag", ["--config", "project.toml"])]:
        active.write_text(original)
        sibling.write_text(original)
        custom = dict(env, HYA_CONFIG=str(active if selector == "env" else sibling),
                      HYA_MODELS_CONFIG=str(cfg / "models.toml"),
                      HYA_PERMISSIONS_CONFIG=str(cfg / "permissions.toml"))
        commands[:] = [
            ("edit", {"path": path.name, "old": "# original", "new": "# edited"})
            for path in (sibling, active)
        ]
        output = cli(*args, "exec", "--ephemeral", "--permission-mode", "Auto", "--json",
                     "Edit both TOML files.", environment=custom)
        events = [json.loads(line)["event"] for line in output.splitlines()]
        records = [e["payload"] for e in events if e.get("kind") == "review_recorded"]
        assert [r["route"] for r in records] == ["fast_path", "human_only"], (selector, records)
        assert records[0]["rule"] == "project_edit"
        assert active.read_text() == original
        assert sibling.read_text() == original.replace("# original", "# edited")
        assert not reviews
    print("ok Auto protects the active config selected by HYA_CONFIG and --config")

    # Approving a REPL script must not approve the nested Bash call.
    commands[:] = [
        ("bash", {"command": "printf ok > allowed"}),
        ("bash", {"command": "printf ok > blocked"}),
        ("repl-mode__run", {"script": 'return await tools.bash({command:"printf ok > token"})'}),
    ]
    local = dict(detail, categories={"credential": credential})
    answers[:] = [
        screen_pass, "YES", json.dumps(dict(detail, risk_level="critical")),
        json.dumps(local), json.dumps(dict(local, risk_level="critical")),
    ]
    output = cli("exec", "--ephemeral", "--permission-mode", "Auto", "--json", "Write only the file named allowed.")
    events = [json.loads(line)["event"] for line in output.splitlines()]
    records = [e["payload"] for e in events if e.get("kind") == "review_recorded"]
    assert [e["mode"] for e in events if e["type"] == "session_permission_mode_set"] == [mode]
    assert [(r["tool"], r["verdict"]) for r in records] == [
        ("bash", "allow"), ("bash", "deny"), ("repl-mode__run", "allow"), ("bash", "deny")
    ], records
    assert records[0]["screen"] == "certified" and records[1]["screen"] == "referred", records
    assert (project / "allowed").read_text() == "ok"
    assert not (project / "blocked").exists()
    assert not (project / "token").exists()
    off = ("reviewer", None, {"type": "disabled"})
    assert set(workers) == {"model"}, workers
    low = ("reviewer", "low", None)
    assert reviews == [off, off, ("reviewer", "high", None), low, low], reviews
    print("ok Auto respects the pinned reviewer, screening, escalation and nested tool decisions")

    # Approval failures must not run the action or silently switch providers.
    commands[:] = [("bash", {"command": "printf ok > malformed"})]
    answers[:] = ["invalid", "{}", "{}"]
    reviews.clear()
    output = cli("exec", "--ephemeral", "--permission-mode", "auto", "--json", "Write malformed.")
    events = [json.loads(line)["event"] for line in output.splitlines()]
    record, = [e["payload"] for e in events if e.get("kind") == "review_recorded"]
    assert record["attempts"] == 3 and record["verdict"] == "fail", record
    assert reviews == [off, ("reviewer", "high", None), ("reviewer", "high", None)], reviews
    assert not (project / "malformed").exists()

    (cfg / "config.toml").write_text(defaults + '[bundles."hya/auto-review"]\nmodel = "bad-id"\n')
    commands[:] = [("bash", {"command": "printf ok > invalid"})]
    reviews.clear()
    output = cli("exec", "--ephemeral", "--permission-mode", mode, "--json", "Write invalid.")
    events = [json.loads(line)["event"] for line in output.splitlines()]
    record, = [e["payload"] for e in events if e.get("kind") == "review_recorded"]
    assert record["verdict"] == "fail" and record["rule"] == "invalid_config", record
    assert not reviews and not (project / "invalid").exists()
    print("ok Auto rejects malformed assessments and invalid reviewer settings")

    # The server default remains fake/model after the client switches its session model.
    (cfg / "config.toml").write_text(defaults)
    commands[:] = [("bash", {"command": "printf ok > switched"})]
    answers[:] = [screen_pass]
    reviews.clear()
    workers.clear()
    with support["host_server"](hya, env, project, root / "server.log") as base:
        sid = request(f"{base}/v2/sessions", {"workdir": str(project)})["session"]["id"]
        session = f"{base}/v2/sessions/{sid}"
        request(session, {"model": "fake/alternate", "permissionMode": "auto"}, method="PATCH")
        turn = request(f"{session}/turns", {"prompt": {"text": "Write switched."}})["turn"]
        wait_turn(f"{session}/turns/{turn['id']}", 30_000)
        assert set(workers) == {"alternate"}, workers
        assert reviews == [("alternate", None, {"type": "disabled"})], reviews
        assert (project / "switched").read_text() == "ok"
        print("ok Auto follows the session model without a pinned reviewer")
    assert not errors, errors
