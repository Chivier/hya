"""`/plan` plans read-only, and an approved plan is implemented by the session's agent.

usage: test-plan-command.py <hya> <dist dir> [<plan archive>]

A scripted model plays both agents. The plan turn must run as `hya-plan`
(no `write` tool, `plan_exit` offered) in a child session, and the
implementation turn as the session's own agent (`write` offered), with the
approved plan in its prompt. The plan is started the way `/plan`
starts it: through the bundle's session API on a running server.
"""
from collections import Counter
import json
import os
from pathlib import Path
import runpy
import sys
import tempfile
import subprocess
import time

hya = Path(sys.argv[1]).resolve()
dist = Path(sys.argv[2]).resolve()
support = runpy.run_path(str(Path(__file__).with_name("test-native-v3.py")))


def archive(name):
    found = sorted(dist.glob(f"hya--{name}-*.hyabundle"))
    assert len(found) == 1, (name, found)
    return found[0]


plan = Path(sys.argv[3]).resolve() if len(sys.argv) > 3 else archive("plan")
counts = Counter()
IMPLEMENT = "The user approved this plan. Implement it now."


def model(body):
    tools = {tool["function"]["name"] for tool in body.get("tools", [])}
    last = body["messages"][-1]
    text = json.dumps(last)
    if last["role"] == "tool":
        counts["after_approval" if "approved the plan" in text else "after_refusal"] += 1
        answer = "The plan is ready."
    elif IMPLEMENT in text:
        # The session's own agent implements: it can write.
        assert "write" in tools and "1. add the retry loop" in text, (sorted(tools), text)
        counts["implement"] += 1
        answer = "Implemented."
    else:
        # The plan turn runs as the read-only plan agent.
        assert "add a retry" in text, text
        assert "plan_exit" in tools and not tools & {"write", "edit", "bash"}, sorted(tools)
        counts["plan"] += 1
        return list(support["tool_frames"]([("plan_exit", {"plan": "1. add the retry loop"})]))
    return [support["chunk"]({"role": "assistant", "content": answer}, "stop")]


with tempfile.TemporaryDirectory() as scratch:
    root = Path(scratch).resolve()
    project, cfg = root / "project", root / "config" / "hya"
    for directory in (project, cfg, root / "home", root / "data" / "hya"):
        directory.mkdir(parents=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith("HYA_")}
    env.update(
        HOME=str(root / "home"), XDG_CONFIG_HOME=str(cfg.parent), XDG_DATA_HOME=str(root / "data"),
        XDG_STATE_HOME=str(root / "state"), XDG_CACHE_HOME=str(root / "cache"),
        HYA_DISABLE_LOCAL_DISCOVERY="1", HYA_DISABLE_MODELS_FETCH="1",
    )
    (cfg / "permissions.toml").write_text(
        'schema_version = 1\ndefault_mode = "danger"\n'
        f'[projects.{json.dumps(str(project))}]\ntrust = "all"\n')
    (cfg / "config.toml").write_text('schema_version = 3\ndefault_model = "fake/model"\n')
    for package in (archive("core-agents"), archive("provider-openai"), plan):
        result = subprocess.run([hya, "bundle", "install", "-y", str(package)], cwd=project, env=env,
                                text=True, capture_output=True, timeout=120)
        assert result.returncode == 0 and "installed " in result.stdout + result.stderr, result
    with support["model_server"](model) as (url, errors):
        (cfg / "models.toml").write_text(
            'schema_version = 1\n[providers.fake]\nkind = "openai-compatible"\n'
            f'base_url = "{url}/v1"\napi_key = "local-test-key"\n'
            '[[providers.fake.models]]\nid = "model"\nlimit = { context = 200000, output = 32000 }\n')
        (root / "data" / "hya" / "auth.json").write_text(
            json.dumps({"fake": {"type": "api", "token": "local-test-key"}}))
        with support["host_server"](hya, env, project, root / "server.log") as base:
            request = support["request"]
            project_id = request(f"{base}/v2/projects", {"name": "Plan", "roots": [str(project)]})["id"]

            def session(agent):
                return request(f"{base}/v2/sessions", {
                    "agent": agent, "model": "fake/model", "workdir": str(project),
                    "projectId": project_id})["session"]["id"]

            def plan_run(sid, answer):
                api = f"{base}/v2/sessions/{sid}/bundles/hya%2Fplan"
                assert request(f"{api}/state") == {"status": "idle"}
                counts.clear()
                started = request(f"{api}/start", {"request": "add a retry"})
                assert started == {"status": "running", "summary": "add a retry"}, started
                deadline = time.monotonic() + 60
                answered = False
                while time.monotonic() < deadline:
                    if not answered:
                        # The question is asked in the plan agent's child session.
                        pending = request(f"{base}/v2/interactions").get("interactions", [])
                        if pending:
                            assert pending[0].get("session") != sid, pending
                            assert pending[0]["options"] == ["Yes", "No"], pending
                            assert "Approve it and start implementing?" in json.dumps(pending[0]), pending
                            assert "1. add the retry loop" in json.dumps(pending[0]), pending
                            reply = {"question": {"answer": answer}}
                            assert request(f"{base}/v2/interactions/{pending[0]['id']}/respond", reply)["applied"]
                            answered = True
                    state = request(f"{api}/state")
                    if state["status"] != "running":
                        assert answered, state
                        return state, request(f"{base}/v2/sessions/{sid}")
                    time.sleep(0.05)
                raise AssertionError(state)

            state, info = plan_run(session(""), "Yes")
            assert state["outcome"] == "plan approved and implemented", state
            assert dict(counts) == {"plan": 1, "after_approval": 1, "implement": 1}, dict(counts)
            print(f"ok /plan approved: {state['outcome']}; session agent {info.get('agent')}", flush=True)

            state, _ = plan_run(session(""), "No")
            assert state["outcome"] == "plan ready, not approved: nothing was changed", state
            assert dict(counts) == {"plan": 1, "after_refusal": 1}, dict(counts)
            print(f"ok /plan refused: {state['outcome']}", flush=True)

            # A session whose own agent is the plan agent has nobody to implement.
            state, _ = plan_run(session("hya-plan"), "Yes")
            assert state["outcome"].startswith("plan approved, but this session runs the read-only"), state
            assert counts["implement"] == 0, dict(counts)
            print(f"ok /plan in a plan-agent session: {state['outcome']}", flush=True)

            api = f"{base}/v2/sessions/{session('')}/bundles/hya%2Fplan"
            try:
                request(f"{api}/start", {"request": " "})
                raise SystemExit("an empty plan request started")
            except AssertionError as refused:
                assert "HTTP 400" in str(refused) and "say what to plan" in str(refused), refused
        assert not errors, errors
