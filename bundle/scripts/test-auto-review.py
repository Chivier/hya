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
        if commands and callable(commands[0]):
            # A user can change settings between calls on the same host.
            commands.pop(0)()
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

    # Use the actual installed bundle. Check both the permission events and the
    # files on disk, with an unrelated sibling as a positive fast-path control.
    def check_config_files(label, *, args=(), settings="", permissions="permissions.toml",
                           models="models.toml", profiles=None, **overrides):
        active = project / "project.toml"
        sibling = project / "other.toml"
        protected = {
            active: defaults + settings,
            project / permissions: (cfg / "permissions.toml").read_text(),
            project / models: (cfg / "models.toml").read_text(),
            project / "tool-priority.toml": "",
            project / "bundles/hya/auto-review.toml": "",
        }
        for name, text in (profiles or {}).items():
            protected[project / "profiles" / name] = text
        for file, text in protected.items():
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(text + "# original\n")
        sibling.write_text(defaults + "# original\n")
        custom = dict(env, HYA_CONFIG=str(sibling if args else active), **overrides)
        commands[:] = [
            ("edit", {"path": str(path.relative_to(project)), "old": "# original", "new": "# edited"})
            for path in (sibling, *protected)
        ]
        output = cli(*args, "exec", "--ephemeral", "--permission-mode", "Auto", "--json",
                     "Edit the project TOML files.", environment=custom)
        events = [json.loads(line)["event"] for line in output.splitlines()]
        records = [e["payload"] for e in events if e.get("kind") == "review_recorded"]
        assert [r["route"] for r in records] == ["fast_path"] + ["human_only"] * len(protected), (label, records)
        assert records[0]["rule"] == "project_edit"
        for file, text in protected.items():
            assert file.read_text() == text + "# original\n", (label, file)
        assert sibling.read_text() == defaults + "# edited\n"
        assert not reviews
        print(f"ok Auto protects all active config files ({label})")

    check_config_files("HYA_CONFIG with default companions")
    check_config_files("--config overrides HYA_CONFIG", args=("--config", "project.toml"),
                       permissions="access.toml", models="providers.toml",
                       HYA_PERMISSIONS_CONFIG=str(project / "access.toml"),
                       HYA_MODELS_CONFIG=str(project / "providers.toml"))
    # Relative overrides follow the declaring layer, including inherited values.
    check_config_files("base and inherited profile overrides",
                       settings='profile = "ci"\npermissions_file = "custom/access.toml"\n',
                       permissions="custom/access.toml", models="profiles/providers.toml",
                       profiles={"base.toml": 'models_file = "providers.toml"\n',
                                 "ci.toml": 'extends = "base"\n'})

    # Reuse the ci -> base fixture. The provider changes the parent only after
    # the first tool call, without restarting the CLI or the Auto bundle.
    profiles = project / "profiles"
    team = profiles / "team.toml"
    team.write_text('extends = "base"\nmodels_file = "team-models.toml"\n'
                    '[bundles."hya/auto-review"]\nmodel = "fake/reviewer"\n# original\n')
    (profiles / "team-models.toml").write_text((profiles / "providers.toml").read_text())
    protected = {file: file.read_text() for file in
                 (team, profiles / "team-models.toml", profiles / "providers.toml")}

    def change_parent():
        assert (project / "before").read_text() == "ok"
        (profiles / "ci.toml").write_text('extends = "team"\n')

    commands[:] = [
        ("bash", {"command": "printf ok > before"}),
        change_parent,
        ("bash", {"command": "printf ok > after"}),
        *(("edit", {"path": str(file.relative_to(project)), "old": "# original", "new": "# edited"})
          for file in protected),
    ]
    answers[:] = [screen_pass, screen_pass]
    output = cli("exec", "--ephemeral", "--permission-mode", "Auto", "--json",
                 "Write before and after, then edit the TOML files.",
                 environment=dict(env, HYA_CONFIG=str(project / "project.toml")))
    events = [json.loads(line)["event"] for line in output.splitlines()]
    records = [e["payload"] for e in events if e.get("kind") == "review_recorded"]
    assert [r["route"] for r in records] == ["review", "review"] + ["human_only"] * len(protected), records
    assert [model_id for model_id, _, _ in reviews] == ["model", "reviewer"], reviews
    assert (project / "after").read_text() == "ok"
    for file, original in protected.items():
        assert file.read_text() == original, file
    reviews.clear()
    print("ok Auto protects a newly inherited reviewer profile and both model files on the same host")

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
