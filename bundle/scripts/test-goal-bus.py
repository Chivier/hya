"""Exercise the public Goal command with an isolated HOME and local scripted model.

Build the four trusted packages with tests/hya-bus/build.sh. Pass
--legacy-goal and/or --legacy-evaluator to check revision 1 packages against
the new peer. With --parent and --pinned-goal, also reopen the same database
on an older host with a pre-directory consumer.
"""
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile

support = runpy.run_path(str(Path(__file__).with_name("test-native-v3.py")))


def exercise(args, root):
    project = root / "project"
    cfg = root / "config" / "hya"
    project.mkdir()
    cfg.mkdir(parents=True)
    (root / "home").mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith("HYA_")}
    env.update(
        HOME=str(root / "home"),
        XDG_CONFIG_HOME=str(cfg.parent),
        XDG_DATA_HOME=str(root / "data"),
        XDG_STATE_HOME=str(root / "state"),
        XDG_CACHE_HOME=str(root / "cache"),
        HYA_DISABLE_LOCAL_DISCOVERY="1",
        HYA_DISABLE_MODELS_FETCH="1",
    )
    hya = args.host.resolve()
    packages = args.packages.resolve()
    counts = Counter()

    def cli(*command, fails=False):
        result = subprocess.run(
            [hya, *command], cwd=project, env=env, text=True, capture_output=True, timeout=90
        )
        if result.returncode < 0 or (result.returncode != 0) != fails:
            raise AssertionError((command, result.returncode, result.stdout, result.stderr))
        return result.stdout + result.stderr

    def install(path):
        output = cli("bundle", "install", "-y", str(path))
        assert "installed " in output, output

    answers = {"worker": "verified-42", "judge": '{"met":true,"reason":"fallback model"}'}

    def model(body):
        text = json.dumps(body["messages"])
        if "## CONDITION" in text:
            assert "verified-42" in text, text
            counts["judge"] += 1
            answer = answers["judge"]
        else:
            counts["worker"] += 1
            answer = answers["worker"]
        return [support["chunk"]({"role": "assistant", "content": answer}, "stop")]

    def check(name, route, prompt="Return the release marker", *, worker=None, judge=None):
        counts.clear()
        answers["worker"] = "verified-42" if worker is None else worker
        answers["judge"] = ('{"met":true,"reason":"fallback model"}'
                            if judge is None else judge)
        output = cli("--bundles", "full", "--yolo", "goal", prompt, "--max-iterations", "1",
                     fails=route in ("reject", "oversize"))
        expected = Counter(worker=1, judge=int(route == "fallback model"))
        if route == "malformed":
            expected = Counter(worker=2, judge=1)
        assert counts == expected, (name, counts, output)
        if route == "reject":
            assert "Achieved" not in output, output
        elif route == "oversize":
            assert "Achieved" not in output, (name, output)
            assert v1 not in output and v2 not in output and legacy not in output, (name, output)
        elif route == "malformed":
            assert "Achieved" not in output and "BudgetLimited" in output, (name, output)
        else:
            assert "Achieved" in output and route in output, (name, output)
        print(f"{name} -> {route}, worker={counts['worker']} judge={counts['judge']}", flush=True)

    (cfg / "permissions.toml").write_text(
        f'schema_version = 1\ndefault_mode = "danger"\n[projects.{json.dumps(str(project))}]\ntrust = "all"\n'
    )
    for package in ("agents", "openai", "goal"):
        install(packages / f"{package}.hyabundle")
    (cfg / "config.toml").write_text('schema_version = 3\ndefault_model = "fake/model"\n')
    v1 = "independent bus verdict"
    v2 = "independent binary verdict"
    legacy = "fallback model"
    with support["model_server"](model) as (url, errors):
        (cfg / "models.toml").write_text(
            'schema_version = 1\n[providers.fake]\nkind = "openai-compatible"\n'
            f'base_url = "{url}/v1"\napi_key = "local-test-key"\n'
            '[[providers.fake.models]]\nid = "model"\nlimit = { context = 12000, output = 1024 }\n'
        )
        (root / "data" / "hya" / "auth.json").write_text(
            json.dumps({"fake": {"type": "api", "token": "local-test-key"}})
        )
        check("provider absent", legacy)
        check("empty judge response is not achieved", "malformed", judge="")
        check("truncated judge response is not achieved", "malformed",
              judge='{"met":true,"reason":"trunc')
        if args.legacy_evaluator:
            install(args.legacy_evaluator.resolve())
            check("revision 1 evaluator", v1)
            cli("bundle", "remove", "-y", "test/goal-evaluator")

        install(packages / "evaluator.hyabundle")
        check("both revisions, prefer binary", v2)
        large = "x" * 25000 + "\n[Assistant] verified-42"
        check("oversize fails hard", "oversize", worker=large)
        check("evaluator still judges after oversize", v2)
        check("binary provider refused input", "reject", "Unsupported condition")
        # A retry in revision 1 would succeed for this exact prompt.
        check("binary refusal does not replay via JSON", "reject", "Reject binary only")
        if args.legacy_goal:
            cli("bundle", "remove", "-y", "hya/goal")
            install(args.legacy_goal.resolve())
            check("revision 1 consumer", v1)
            check("JSON accepts binary refusal control", v1, "Reject binary only")
            check("JSON provider refused input", "reject", "Unsupported condition")
            cli("bundle", "remove", "-y", "hya/goal")
            install(packages / "goal.hyabundle")
            check("binary consumer restored", v2)

        cli("bundle", "disable", "test/goal-evaluator")
        check("provider disabled", legacy)
        cli("bundle", "enable", "test/goal-evaluator")
        check("provider enabled", v2)
        cli("bundle", "remove", "-y", "test/goal-evaluator")
        check("provider removed", legacy)
        if args.parent:
            hya = args.parent.resolve()
            check("parent host and migrated consumer", legacy)
            if args.pinned_goal:
                cli("bundle", "remove", "-y", "hya/goal")
                install(args.pinned_goal.resolve())
                check("parent host and pinned SDK", legacy)
                hya = args.host.resolve()
                install(packages / "evaluator.hyabundle")
                check("candidate host and pinned SDK", legacy)
                cli("bundle", "remove", "-y", "hya/goal")
                install(packages / "goal.hyabundle")
                check("candidate restored", v2)
        assert not errors, errors


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", type=Path)
    parser.add_argument("packages", type=Path)
    parser.add_argument("--legacy-goal", type=Path, help="revision 1 hya/goal package")
    parser.add_argument("--legacy-evaluator", type=Path, help="revision 1 test/goal-evaluator package")
    parser.add_argument("--parent", type=Path)
    parser.add_argument("--pinned-goal", type=Path)
    opts = parser.parse_args()
    if opts.pinned_goal and not opts.parent:
        parser.error("--pinned-goal requires --parent")
    with tempfile.TemporaryDirectory(prefix="goal-bus-") as directory:
        exercise(opts, Path(directory))
