"""Goal ends on the verdict of its own reviewer agent, not on the worker's word.

usage: test-goal-review.py <hya> <dist dir> [<goal archive>]

A scripted model plays the worker and the reviewer. The worker reports
completion through `goal_complete`. The test counts which prompts the host
sends: the reviewer must run once per report and the transcript judge never.

The same goal is then started the way `/goal` starts it: through the bundle's
session API on a running server.
"""
from collections import Counter
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import threading
import time

hya = Path(sys.argv[1]).resolve()
dist = Path(sys.argv[2]).resolve()
support = runpy.run_path(str(Path(__file__).with_name("test-native-v3.py")))


def archive(name):
    found = sorted(dist.glob(f"hya--{name}-*.hyabundle"))
    assert len(found) == 1, (name, found)
    return found[0]


goal = Path(sys.argv[3]).resolve() if len(sys.argv) > 3 else archive("goal")
counts = Counter()
verdicts = []
worker_may_answer = threading.Event()
worker_may_answer.set()


def model(body):
    text = json.dumps(body["messages"])
    if "## WORKER REPORT" in text:
        counts["reviewer"] += 1
        # The reviewer sees the worker's claim and the goal, never the transcript.
        assert "answer.txt holds 42" in text and "wrote answer.txt" in text, text
        met = verdicts.pop(0)
        reason = "answer.txt holds 42" if met else "answer.txt is missing"
        answer = f'I checked the file.\n{json.dumps({"met": met, "reason": reason})}'
    elif "## CONDITION" in text:
        counts["judge"] += 1
        answer = '{"met":true,"reason":"transcript judge"}'
    elif body["messages"][-1]["role"] == "tool":
        counts["worker_final"] += 1
        answer = "I am done."
    else:
        counts["worker"] += 1
        assert worker_may_answer.wait(60), "the worker was never released"
        return list(support["tool_frames"]([("goal_complete", {"summary": "wrote answer.txt"})]))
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

    def cli(*command):
        result = subprocess.run(
            [hya, *command], cwd=project, env=env, text=True, capture_output=True, timeout=120)
        return result.returncode, result.stdout + result.stderr

    (cfg / "permissions.toml").write_text(
        'schema_version = 1\ndefault_mode = "danger"\n'
        f'[projects.{json.dumps(str(project))}]\ntrust = "all"\n')
    (cfg / "config.toml").write_text('schema_version = 3\ndefault_model = "fake/model"\n')
    for package in (archive("core-agents"), archive("provider-openai"), goal):
        code, out = cli("bundle", "install", "-y", str(package))
        assert code == 0 and "installed " in out, out
    with support["model_server"](model) as (url, errors):
        (cfg / "models.toml").write_text(
            'schema_version = 1\n[providers.fake]\nkind = "openai-compatible"\n'
            f'base_url = "{url}/v1"\napi_key = "local-test-key"\n'
            '[[providers.fake.models]]\nid = "model"\nlimit = { context = 200000, output = 32000 }\n')
        (root / "data" / "hya" / "auth.json").write_text(
            json.dumps({"fake": {"type": "api", "token": "local-test-key"}}))

        def run(name, script, iterations, expected):
            verdicts[:] = script
            counts.clear()
            code, out = cli("--bundles", "full", "--yolo", "goal", "answer.txt holds 42",
                            "--max-iterations", "3")
            assert code == 0, out
            assert f"Achieved {{ iterations: {iterations}" in out, out
            assert "answer.txt holds 42" in out, out
            assert dict(counts) == expected, (name, dict(counts), out)
            print(f"ok {name}: {dict(counts)}", flush=True)

        run("confirmed at once", [True], 1,
            {"worker": 1, "reviewer": 1, "worker_final": 1})
        run("refused, then confirmed", [False, True], 2,
            {"worker": 2, "reviewer": 2, "worker_final": 2})

        with support["host_server"](hya, env, project, root / "server.log") as base:
            request = support["request"]
            session = request(f"{base}/v2/sessions", {
                "agent": "", "model": "fake/model", "workdir": str(project),
                "projectId": request(f"{base}/v2/projects", {"name": "Goal", "roots": [str(project)]})["id"],
            })["session"]["id"]
            api = f"{base}/v2/sessions/{session}/bundles/hya%2Fgoal"

            def finished():
                deadline = time.monotonic() + 60
                while time.monotonic() < deadline:
                    state = request(f"{api}/state")
                    if state["status"] != "running":
                        return state
                    time.sleep(0.05)
                raise AssertionError(state)

            assert request(f"{api}/state") == {"status": "idle"}
            verdicts[:] = [False, True]
            counts.clear()
            started = request(f"{api}/start", {"goal": "answer.txt holds 42"})
            assert started == {"status": "running", "summary": "answer.txt holds 42"}, started
            state = finished()
            assert state["status"] == "finished", state
            assert state["outcome"] == "achieved after 2 iteration(s): answer.txt holds 42", state
            assert dict(counts) == {"worker": 2, "reviewer": 2, "worker_final": 2}, dict(counts)
            print(f"ok /goal in a session: {state['outcome']}", flush=True)

            # One goal per session; `/goal stop` ends the one that runs.
            worker_may_answer.clear()
            counts.clear()
            request(f"{api}/start", {"goal": "answer.txt holds 42"})
            try:
                request(f"{api}/start", {"goal": "another goal"})
                raise SystemExit("a second goal started in the same session")
            except AssertionError as refused:
                assert "HTTP 409" in str(refused) and "already running" in str(refused), refused
            try:
                request(f"{api}/start", {"goal": " "})
                raise SystemExit("an empty goal started")
            except AssertionError as refused:
                assert "HTTP 400" in str(refused) and "a goal is required" in str(refused), refused
            assert request(f"{api}/stop", {}) == {"stopping": True}
            state = finished()
            worker_may_answer.set()
            assert state == {"status": "finished", "summary": "answer.txt holds 42",
                             "outcome": "stopped"}, state
            assert counts["reviewer"] == 0, dict(counts)
            assert request(f"{api}/stop", {}) == {"stopping": False}
            print("ok /goal stop and one goal per session", flush=True)
        assert not errors, errors
