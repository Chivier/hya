"""Check packaged Goal and Loop drivers against the pinned host application."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys


def check_runs(driver, scenario, log):
    revision = {"goal": 2, "loop": 1}[driver]
    runs = scenario["runs"]
    if (scenario.get("binary", {}).get("revision") != revision
            or [r["provider"] for r in runs] != [True, False, True]):
        raise ValueError(f"{driver}: missing binary case or enable/disable/enable scenario")
    expected = []
    for run in runs:
        provider = json.dumps(run["provider"])
        expected.extend([
            f"binary provider={provider} revision={revision} verified",
            f"provider={provider} {driver} outcome: {run['expected_stdout']}",
        ])
    # Cargo's serial harness may emit the test name before the first diagnostic.
    markers = re.findall(r"(?:binary )?provider=.*", log)
    if markers != expected or "test result: ok. 1 passed; 0 failed;" not in log:
        raise ValueError(f"{driver}: incomplete binary or ordinary driver evidence: {markers!r}")


def verify(host: Path, dist: Path, out: Path) -> None:
    subprocess.run([sys.executable, "scripts/prepare-bus-sdk.py", "--require-release"], check=True)
    sdk = json.loads(Path(".abi-sdk-v3/abi-manifest.json").read_bytes())
    host_target = Path(os.environ.get("HYA_HOST_TARGET", host / "target")).resolve()
    xtask = host_target / "debug/xtask"
    for script in ("tests/hya-bus/build.sh", "tests/hya-bus/loop-evaluator/build.sh"):
        subprocess.run(["bash", script, xtask, out], check=True)
    env = dict(os.environ, CARGO_TARGET_DIR=str(host_target))
    subprocess.run(["cargo", "build", "--locked", "-p", "hya-app", "--example", "test_v3_host_peer"],
                   cwd=host, env=env, check=True)
    for driver, prefix in (("goal", ""), ("loop", "loop-")):
        scenario = out / f"{prefix}scenario.json"
        env.update(
            HYA_BUS_CONSUMER=str(dist / f"hya--{driver}-{sdk['target']}.hyabundle"),
            HYA_BUS_PROVIDER=str(out / f"{prefix}evaluator.hyabundle"),
            HYA_BUS_SCENARIO=str(scenario),
        )
        # The run markers are emitted on stderr. Preserve diagnostics even on failure.
        result = subprocess.run(
            ["cargo", "test", "--locked", "-p", "hya-app", "--lib",
             "hya_bus_external_driver", "--", "--ignored", "--nocapture"],
            cwd=host, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        print(result.stdout)
        (out / f"{driver}-engine.log").write_text(result.stdout)
        result.check_returncode()
        check_runs(driver, json.loads(scenario.read_bytes()), result.stdout)


if __name__ == "__main__":
    verify(*(Path(path).resolve() for path in sys.argv[1:]))
