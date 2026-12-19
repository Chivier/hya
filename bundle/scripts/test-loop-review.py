"""Loop ends on the verdict of its own verifier agent, and `/loop` runs in a session.

usage: test-loop-review.py <hya> <dist dir> [<loop archive>]

A scripted model plays the worker, the verifier agent and the planner. The
test counts which prompts the host sends. Later rounds must restate the
target. The same loop is then started the way `/loop` starts it: through the
bundle's session API on a running server.
"""
from collections import Counter
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import time

hya = Path(sys.argv[1]).resolve()
dist = Path(sys.argv[2]).resolve()
support = runpy.run_path(str(Path(__file__).with_name("test-native-v3.py")))
TARGET = "answer.txt holds 42"


def archive(name):
    found = sorted(dist.glob(f"hya--{name}-*.hyabundle"))
    assert len(found) == 1, (name, found)
    return found[0]


loop = Path(sys.argv[3]).resolve() if len(sys.argv) > 3 else archive("loop")
counts = Counter()
verdicts = []
on_worker = []


def verdict(satisfied):
    return {
        "score": 96 if satisfied else 40, "satisfied": satisfied,
        "evidence_quality": "verified" if satisfied else "supported",
        "critical_gaps": [] if satisfied else ["answer.txt is missing"],
        "iteration_summary": "checked answer.txt",
        "reason": "read answer.txt" if satisfied else "answer.txt is missing",
    }


def model(body):
    text = json.dumps(body["messages"])
    if "## RUBRIC" in text:
        counts["verifier"] += 1
        # The verifier gets the target and the worker's report to check itself.
        assert TARGET in text and "## WORKER REPORT" in text, text
        answer = f"I checked the workspace.\n{json.dumps(verdict(verdicts.pop(0)))}"
    elif "## ITERATION SUMMARIES" in text:
        counts["planner"] += 1
        answer = json.dumps({
            "directive": "write the file", "continuity_brief": "round one left it missing",
            "planner_notes": "", "strategy_change": False, "change_note": "",
        })
    else:
        if "## THIS ROUND" in text:
            # A fresh worker session must still learn what done means.
            assert "## TARGET" in text and TARGET in text and "write the file" in text, text
            counts["later_worker"] += 1
        else:
            counts["first_worker"] += 1
        for action in on_worker:
            action()
        answer = "I wrote answer.txt."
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
    for package in (archive("core-agents"), archive("provider-openai"), loop):
        code, out = cli("bundle", "install", "-y", str(package))
        assert code == 0 and "installed " in out, out
    with support["model_server"](model) as (url, errors):
        (cfg / "models.toml").write_text(
            'schema_version = 1\n[providers.fake]\nkind = "openai-compatible"\n'
            f'base_url = "{url}/v1"\napi_key = "local-test-key"\n'
            '[[providers.fake.models]]\nid = "model"\nlimit = { context = 200000, output = 32000 }\n')
        (root / "data" / "hya" / "auth.json").write_text(
            json.dumps({"fake": {"type": "api", "token": "local-test-key"}}))
        refused_then_met = {"first_worker": 1, "later_worker": 1, "verifier": 2, "planner": 1}

        verdicts[:] = [False, True]
        code, out = cli("--bundles", "full", "--yolo", "loop", "--target", TARGET, "--budget", "3")
        assert code == 0 and "Achieved { iterations: 2" in out and "score 96" in out, out
        assert dict(counts) == refused_then_met, (dict(counts), out)
        print(f"ok hya loop: {dict(counts)}", flush=True)

        with support["host_server"](hya, env, project, root / "server.log") as base:
            request = support["request"]
            session = request(f"{base}/v2/sessions", {
                "agent": "", "model": "fake/model", "workdir": str(project),
                "projectId": request(f"{base}/v2/projects", {"name": "Loop", "roots": [str(project)]})["id"],
            })["session"]["id"]
            api = f"{base}/v2/sessions/{session}/bundles/hya%2Floop"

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
            started = request(f"{api}/start", {"target": TARGET, "budget": 3})
            assert started == {"status": "running", "summary": TARGET}, started
            state = finished()
            assert state == {"status": "finished", "summary": TARGET,
                             "outcome": "achieved after 2 iteration(s): satisfied: score 96"}, state
            assert dict(counts) == refused_then_met, dict(counts)
            print(f"ok /loop in a session: {state['outcome']}", flush=True)

            # `--until` runs in the session's workdir and ends the loop by itself.
            on_worker.append(lambda: (project / "done.flag").write_text("done"))
            verdicts[:] = [False, False, False]
            counts.clear()
            request(f"{api}/start", {"target": TARGET, "budget": 3, "until": "test -f done.flag"})
            state = finished()
            assert state["status"] == "finished" and state["outcome"].startswith(
                "achieved after 1 iteration(s)"), state
            assert counts["first_worker"] == 1 and counts["later_worker"] == 0, dict(counts)
            print(f"ok /loop --until: {state['outcome']}", flush=True)

            try:
                request(f"{api}/start", {"target": TARGET, "until": "true", "while": "true"})
                raise SystemExit("a loop with two conditions started")
            except AssertionError as refused:
                assert "HTTP 400" in str(refused) and "mutually exclusive" in str(refused), refused
            assert request(f"{api}/stop", {}) == {"stopping": False}
            print("ok /loop refuses two conditions", flush=True)
        assert not errors, errors
