"""Run the packaged native bundles in an isolated real Hya server.

The model endpoint scripts tool calls locally. While Hashline is retired,
verify the host's exact-text tools without installing the override.
"""
import argparse
import asyncio
import base64
from collections import Counter
from concurrent.futures import Future, ThreadPoolExecutor
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from itertools import takewhile
import json
import os
from pathlib import Path
import re
import selectors
import shutil
import subprocess
import tempfile
import time
from threading import Event, Thread
from urllib.error import HTTPError
from urllib.parse import quote, urlencode
from urllib.request import Request, urlopen

from turn_wait import wait_turn


MIGRATED = [
    "hya/coding-extras", "hya/network", "hya/plan",
    "hya/workspace-files", "hya/direct-shell", "example/mini-agents",
    "hya/cli-driver-example",
]
READ_COUNT = 2560


def request(url, body=None, method=None):
    args = {} if body is None else {
        "data": json.dumps(body).encode(),
        "headers": {"Content-Type": "application/json"},
    }
    try:
        with urlopen(Request(url, method=method, **args), timeout=330) as response:
            return json.load(response)
    except HTTPError as error:
        raise AssertionError(f"{url}: HTTP {error.code} {error.read().decode()}") from error


def chunk(delta, finish=None):
    return {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}


def tool_frames(calls, prefix="call"):
    for index, (tool, args) in enumerate(calls):
        yield chunk({"tool_calls": [{
            "index": index, "id": f"{prefix}_{index}", "type": "function",
            "function": {"name": tool, "arguments": json.dumps(args)},
        }]})
    yield chunk({}, "tool_calls")


@contextmanager
def model_server(script, responses=None):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            if self.path == "/network":
                data = b"network service response"
                media = "text/plain"
            elif self.path == "/v1/models":
                data = b'{"object":"list","data":[{"id":"model","object":"model"}]}'
                media = "application/json"
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", media)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            try:
                result = responses(self.path, body) if responses and self.path.startswith("/v1/responses") else script(body)
                if isinstance(result, dict):
                    data = json.dumps(result).encode()
                    media = "application/json"
                else:
                    data = "".join(f"data: {json.dumps(frame)}\n\n" for frame in result)
                    data = (data + "data: [DONE]\n\n").encode()
                    media = "text/event-stream"
            except BaseException as error:
                self.server.errors.append(error)
                self.send_error(400, "model script assertion failed")
                return
            self.send_response(200)
            self.send_header("Content-Type", media)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.errors = []
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", server.errors
        finally:
            server.shutdown()
            thread.join()
            if server.errors:
                raise server.errors[0]


@contextmanager
def host_server(hya, env, workdir, log, profile=None):
    selection = ["--profile", profile] if profile else ["--bundles", "full"]
    with log.open("w+") as stderr:
        with subprocess.Popen(
            [hya, *selection, "--yolo", "--model", "fake/model", "server", "run", "--bind", "127.0.0.1:0"],
            env=env, cwd=workdir, stdout=subprocess.PIPE, stderr=stderr,
        ) as server:
            try:
                with selectors.DefaultSelector() as selector:
                    selector.register(server.stdout, selectors.EVENT_READ)
                    assert selector.select(30), "Hya server startup timed out"
                    line = server.stdout.readline().decode().strip()
                prefix = "hya server listening on "
                assert line.startswith(prefix), line
                yield line.removeprefix(prefix)
            except BaseException:
                stderr.seek(0)
                print(stderr.read())
                raise
            finally:
                if server.poll() is None:
                    server.terminate()
                    try:
                        server.wait(timeout=15)
                    except subprocess.TimeoutExpired:
                        server.kill()
                        server.wait()


def test(hya, dist, count):
    inventory = [
        row for file in dist.glob("inventory-*.json") for row in json.loads(file.read_text())
    ]
    archives = {row["id"]: dist / row["filename"] for row in inventory}
    assert "hya/hashline" not in archives
    assert Counter(row["runtime_kind"] == "native" for row in inventory) == {True: 18, False: 13}

    with tempfile.TemporaryDirectory(prefix="hya-native-v3-") as scratch:
        root = Path(scratch)
        workdir = root / "project"
        workdir.mkdir()
        cfg = root / "config" / "hya"
        cfg.mkdir(parents=True)
        (root / "home").mkdir()
        env = os.environ.copy()
        for key in ("HYA_HOME", "HYA_MODEL", "HYA_PROFILE", "HYA_CONFIG", "HYA_BUILTIN_BUNDLES"):
            env.pop(key, None)
        env.update(
            HOME=str(root / "home"),
            XDG_CONFIG_HOME=str(cfg.parent),
            XDG_DATA_HOME=str(root / "data"),
            XDG_STATE_HOME=str(root / "state"),
            XDG_CACHE_HOME=str(root / "cache"),
            HYA_DISABLE_LOCAL_DISCOVERY="1",
            HYA_DISABLE_MODELS_FETCH="1",
        )

        def cli(*args):
            proc = subprocess.run([hya, *args], cwd=workdir, env=env, text=True,
                                  capture_output=True, timeout=90)
            assert proc.returncode == 0, (args, proc.stdout, proc.stderr)
            return proc.stdout

        (cfg / "permissions.toml").write_text(
            f'schema_version = 1\ndefault_mode = "danger"\n[projects.{json.dumps(str(workdir))}]\ntrust = "all"\n'
        )
        for bundle in [*MIGRATED, "hya/provider-openai", "hya/core-agents"]:
            result = cli("bundle", "install", "-y", str(archives[bundle]))
            assert f"installed {bundle} " in result, result
        assert cli("example-echo", "--text", "bound to v3", "--times", "2", "--loud") == "BOUND TO V3\nBOUND TO V3\n"
        assert cli("example-status", "--name", "v3") == "v3: ok\n"
        print("Installed seven v3 bundles. CLI driver and Global CLI endpoint passed.", flush=True)

        def lines_for(index):
            return [f"line-{line}" for line in range(1, 13)] + [f"needle-{index}"]

        def write_lines(index, lines):
            (workdir / f"read-{index}.txt").write_text("\n".join(lines) + "\n")

        for index in range(count):
            write_lines(index, lines_for(index))

        rounds = Counter()
        read_outputs = set()
        cases = {
            "core file batch", "plan visibility", "plan approval", "network fetch",
            "network disabled", "normalize write", "project changes", "mini task", "mini child",
        }

        def script(body):
            messages = body["messages"]
            prompts = [message.get("content") for message in messages if message["role"] == "user"]
            case = next((prompt for prompt in prompts if isinstance(prompt, str) and prompt in cases), None)
            if case is None:
                return [chunk({"role": "assistant", "content": "test title"}, "stop")]
            last = messages[-1]
            if last["role"] == "system" and str(last.get("content", "")).startswith("HEADLESS RUN"):
                # hya exec sends one continuation notice after a tool-free stop.
                return [chunk({"role": "assistant", "content": f"{case} done"}, "stop")]
            names = {tool["function"]["name"] for tool in body.get("tools", [])}
            rounds[case] += 1
            step = rounds[case]
            def done(text):
                return [chunk({"role": "assistant", "content": text}, "stop")]

            if case == "plan visibility":
                assert "read" in names and "plan_exit" not in names, names
                return done("plan visibility passed")
            if case == "network disabled":
                assert "read" in names and names.isdisjoint({"webfetch", "websearch"}), names
                return done("network disabled")
            if case == "mini child":
                return done("mini child ran")
            if case != "core file batch":
                calls = {
                    "plan approval": ("plan_exit", {"plan": "Add a retry loop."}),
                    "network fetch": ("webfetch", {"url": f"{model}/network", "format": "text"}),
                    "normalize write": ("write", {"path": "normalize.fmt", "content": "original\n"}),
                    "project changes": ("project_activity", {"limit": 1}),
                    "mini task": ("task", {"agent": "hya-plan", "description": "Test child", "prompt": "mini child"}),
                }
                name, args = calls[case]
                assert name in names, (case, names)
                if step == 1:
                    system = json.dumps([message["content"] for message in messages if message["role"] == "system"])
                    assert "<available_references>" in system and "Reference API" in system, system
                    return tool_frames([(name, args)])
                text = [message["content"] for message in messages if message["role"] == "tool"][-1]
                result = json.loads(text) if isinstance(text, str) and text.startswith("{") else {"output": text}
                if case == "plan approval":
                    assert "The user approved the plan." in result["output"], result
                elif case == "network fetch":
                    assert result["output"] == "network service response", result
                elif case == "normalize write":
                    assert (workdir / "normalize.fmt").read_text() == "formatted\n"
                elif case == "project changes":
                    assert len(result.get("files", [])) == 1, result
                    assert result["files"][0]["path"].endswith("/normalize.fmt"), result
                elif case == "mini task":
                    assert result["output_text"] == "mini child ran" and result["child_session_id"], result
                return done(f"{case} passed")
            assert {"read", "write", "edit", "grep", "bash", "skill"} <= names, names
            if step == 1:
                return tool_frames([("read", {"path": f"read-{i}.txt"}) for i in range(count)])
            outputs = [message for message in messages if message["role"] == "tool"]
            if step == 2:
                assert len(outputs) == count, (len(outputs), count)
                edits = []
                for output in outputs:
                    text = output["content"]
                    if isinstance(text, str) and text.startswith("{"):
                        text = json.loads(text).get("output", text)
                    fresh = re.search(r"needle-(\d+)", text)
                    assert fresh and not re.search(r"\d+#[A-Z0-9]{2}:", text), text[:500]
                    index = int(fresh[1])
                    read_outputs.add(index)
                    lines = lines_for(index)
                    lines[1] = "outside change"
                    write_lines(index, lines)
                    edits.append(("edit", {
                        "path": f"read-{index}.txt",
                        "old": f"needle-{index}", "new": f"changed-{index}",
                    }))
                assert read_outputs == set(range(count)), len(read_outputs)
                return tool_frames(edits, prefix="edit")
            edit_outputs = [row for row in outputs if row["tool_call_id"].startswith("edit_")]
            assert len(edit_outputs) == count, len(edit_outputs)
            for index, row in enumerate(edit_outputs):
                expected = lines_for(index)
                expected[1] = "outside change"
                expected[-1] = f"changed-{index}"
                assert (workdir / f"read-{index}.txt").read_text() == "\n".join(expected) + "\n", row
            return [chunk({"role": "assistant", "content": "core file batch passed"}, "stop")]

        bundle_cfg = cfg / "bundles" / "hya"
        bundle_cfg.mkdir(parents=True)
        formatter = root / "formatter.sh"
        formatter.write_text("printf 'formatted\\n' > \"$1\"\n")
        command = json.dumps(["sh", str(formatter), "$FILE"])
        (bundle_cfg / "coding-extras.toml").write_text(
            f'lsp = false\n[formatter.testfmt]\nextensions = [".fmt"]\ncommand = {command}\n'
        )
        (bundle_cfg / "network.toml").write_text('[webfetch]\nallow_private_networks = true\n')
        references = root / "references"
        references.mkdir()
        (bundle_cfg / "workspace-files.toml").write_text(
            f'[references.doc]\npath = {json.dumps(str(references))}\ndescription = "Reference API"\n'
        )

        with model_server(script) as (model, errors):
            (cfg / "config.toml").write_text(
                'schema_version = 3\ndefault_model = "fake/model"\n[tools.code]\nmode = "with_tools"\n'
                # Keep the batch in the fake model's full window so edits see every read.
                '[context]\ncompact_max_context = 0\n'
            )
            (cfg / "models.toml").write_text(
                'schema_version = 1\n[providers.fake]\nkind = "openai-compatible"\n'
                f'base_url = "{model}/v1"\napi_key = "local-test-key"\n'
                '[[providers.fake.models]]\nid = "model"\nlimit = { context = 4000000, output = 64000 }\n'
            )
            (root / "data" / "hya" / "auth.json").write_text(
                '{"fake":{"type":"api","token":"local-test-key"}}\n'
            )
            with host_server(hya, env, workdir, root / "server.log") as base:
                project = request(f"{base}/v2/projects", {"name": "ABI acceptance", "roots": [str(workdir)]})["id"]

                def session(agent=""):
                    body = {"agent": agent, "model": "fake/model", "workdir": str(workdir), "projectId": project}
                    return request(f"{base}/v2/sessions", body)["session"]["id"]

                def run_turn(session_id, payload):
                    turn = request(f"{base}/v2/sessions/{session_id}/turns", payload)["turn"]
                    return wait_turn(f"{base}/v2/sessions/{session_id}/turns/{turn['id']}", 300_000)

                sid = session("")
                run_turn(sid, {"shell": {"command": "printf direct-shell > shell.txt"}})
                assert (workdir / "shell.txt").read_text() == "direct-shell"
                encoded = quote("hya/workspace-files", safe="")
                query = urlencode({"directory": str(workdir), "path": "shell.txt"})
                row = request(f"{base}/v2/bundles/{encoded}/api/fs/read?{query}")
                assert base64.b64decode(row["content"]) == b"direct-shell", row
                print("Direct shell and workspace-files API passed.", flush=True)
                run_turn(session(""), {"prompt": {"text": "core file batch"}})
                assert rounds["core file batch"] == 3, rounds
                assert len(read_outputs) == count
                print(f"{count:,} core reads and {count:,} exact-text edits preserved external changes.", flush=True)

                for case in ["network fetch", "normalize write", "project changes", "mini task"]:
                    sid = session()
                    run_turn(sid, {"prompt": {"text": case}})
                    assert rounds[case] == 2, rounds
                    if case == "normalize write":
                        replay = request(f"{base}/v2/sessions/{sid}/events?includeRaw=true")
                        events = [json.loads(line)["event"] for line in replay["rawEnvelopes"]]
                        outputs = [event["output"] for event in events if event["type"] == "tool_result"]
                        # The coding envelope drops internal metadata. Only a
                        # normalization before Write assembles its output can
                        # put the new bytes into its divergence preview.
                        assert len(outputs) == 1, outputs
                        preview = outputs[0]["output"]
                        assert "differs from the content you sent" in preview and "formatted" in preview, outputs
                    print(f"Passed {case}.", flush=True)

                coding = quote("hya/coding-extras", safe="")
                query = urlencode({"directory": str(workdir), "query": "unused"})
                assert request(f"{base}/v2/bundles/{coding}/api/lsp/symbols?{query}") == {"symbols": []}

                sid = session("hya-plan")
                turn = request(f"{base}/v2/sessions/{sid}/turns", {"prompt": {"text": "plan approval"}})["turn"]
                deadline = time.monotonic() + 15
                while time.monotonic() < deadline:
                    pending = request(f"{base}/v2/interactions?session={sid}").get("interactions", [])
                    if pending:
                        break
                    time.sleep(0.025)
                assert len(pending) == 1 and pending[0]["options"] == ["Yes", "No"], pending
                interaction = pending[0]["id"]
                assert request(f"{base}/v2/interactions/{interaction}/respond", {"question": {"answer": "Yes"}})["applied"]
                wait_turn(f"{base}/v2/sessions/{sid}/turns/{turn['id']}", 300_000)
                assert rounds["plan approval"] == 2, rounds
                print("Plan approval and LSP Global API passed.", flush=True)
                # A headless entry point has no interactive question handler.
                cli("exec", "--bundles", "full", "--ephemeral", "--yolo", "plan visibility")
                assert rounds["plan visibility"] == 1, rounds
                print("Headless plan visibility passed.", flush=True)
                cli("exec", "--bundles", "full,-network", "--ephemeral", "--yolo", "network disabled")
                assert rounds["network disabled"] == 1, rounds
                assert not errors
                print("Disabling the network bundle removes its tools.", flush=True)

STATEFUL = ["hya/goal", "hya/loop", "hya/workflow", "hya/compaction",
            "hya/session-title", "hya/agent-channels"]


def official_test_signature(hya, scratch, archive, env):
    # StreamGovernor is deliberately granted only after provenance verification.
    # The host's own test fixture generates an isolated trust root and proof.
    source = Path(os.environ.get("HYA_HOST_SRC", Path(hya).parents[2]))
    # Some hosts have both the CLI signer and a release-only fixture.
    # Prefer the CLI signer until the host consolidates them.
    shared = (
        source / "tests/fixtures/sigstore.rs",
        source / "crates/hya-backend/tests/fixtures/sigstore.rs",
    )
    fixtures = (
        source / "crates/hya-backend/src/bundle_tooling/cli/install/tests/sigstore_fixture.rs",
        source / "crates/hya-bundle-tooling/src/cli/install/tests/sigstore_fixture.rs",
        *shared,
    )
    fixture = next((p for p in fixtures if p.is_file()), None)
    if fixture is None:
        raise FileNotFoundError(f"No Sigstore test fixture under {source}. Use the host's target/debug/hya.")
    if fixture in shared:
        sign = (
            '    let signer = sigstore_fixture::FixtureSigner::new();\n'
            '    let root = signer.root();\n'
            '    let proof = signer.sign_fixture(&artifact, sigstore_fixture::BUNDLE_CLAIMS, false);\n'
        )
    else:
        sign = '    let (root, proof) = sigstore_fixture::signed_fixture(&artifact);\n'
    signer = scratch / "signer"
    (signer / "src").mkdir(parents=True)
    shutil.copyfile(fixture, signer / "src" / "sigstore_fixture.rs")
    (signer / "Cargo.toml").write_text(
        '[package]\nname = "native-v3-test-signer"\nversion = "0.0.0"\nedition = "2024"\n'
        '[dependencies]\nbase64 = "0.22"\nhex = "0.4"\nrcgen = "0.13.2"\n'
        'ring = "0.17"\nserde_json = "1"\nserde_json_canonicalizer = "0.4"\n'
        'sha2 = "0.10"\nx509-cert = "0.2"\n'
    )
    (signer / "src" / "main.rs").write_text(
        '#[allow(dead_code)] mod sigstore_fixture;\n'
        'fn main() -> std::io::Result<()> {\n'
        '    let paths: Vec<_> = std::env::args_os().skip(1).collect();\n'
        '    let artifact = std::fs::read(&paths[0])?;\n'
        f'{sign}'
        '    std::fs::write(&paths[1], root)?;\n'
        '    std::fs::write(&paths[2], proof)\n'
        '}\n'
    )
    root = scratch / "test-trust-root.json"
    proof = scratch / "multi-agent.sigstore.json"
    subprocess.run(
        ["cargo", "run", "--quiet", "--manifest-path", str(signer / "Cargo.toml"),
         "--", str(archive), str(root), str(proof)],
        check=True, timeout=90,
    )
    env["HYA_SIGSTORE_TRUSTED_ROOT"] = str(root)
    return ("--sigstore", str(proof))


def test_stateful(hya, dist):
    inventory = [
        row for file in dist.glob("inventory-*.json") for row in json.loads(file.read_text())
    ]
    archives = {row["id"]: dist / row["filename"] for row in inventory}
    assert "hya/hashline" not in archives
    assert Counter(row["runtime_kind"] == "native" for row in inventory) == {True: 18, False: 13}
    for row in inventory:
        if row["id"] in STATEFUL:
            source = (Path(row["subdir"]) / "bundle.yaml").read_text()
            assert f'  version: "{row["version"]}"' in source.splitlines(), row

    with tempfile.TemporaryDirectory(prefix="hya-stateful-v3-") as scratch:
        root = Path(scratch)
        workdir = root / "project"
        workdir.mkdir()
        cfg = root / "config" / "hya"
        cfg.mkdir(parents=True)
        (root / "home").mkdir()
        env = {key: value for key, value in os.environ.items() if not key.startswith("HYA_")}
        env.update(
            HOME=str(root / "home"),
            XDG_CONFIG_HOME=str(cfg.parent),
            XDG_DATA_HOME=str(root / "data"),
            XDG_STATE_HOME=str(root / "state"),
            XDG_CACHE_HOME=str(root / "cache"),
            HYA_DISABLE_LOCAL_DISCOVERY="1",
            HYA_DISABLE_MODELS_FETCH="1",
            HYA_COMPACTION_KEEP_RECENT="0",
        )

        def cli(*args):
            proc = subprocess.run([hya, *args], cwd=workdir, env=env, text=True,
                                  capture_output=True, timeout=90)
            assert proc.returncode == 0, (args, proc.stdout, proc.stderr)
            return proc.stdout

        (cfg / "permissions.toml").write_text(
            f'schema_version = 1\ndefault_mode = "danger"\n[projects.{json.dumps(str(workdir))}]\ntrust = "all"\n'
        )
        signature = official_test_signature(hya, root, archives["hya/multi-agent"], env)
        # Install hya/core-agents before hya/session-title, which requires it; otherwise
        # the host resolves the prerequisite from the official registry.
        for bundle in ["hya/core-agents", *STATEFUL, "hya/provider-openai", "hya/multi-agent"]:
            proof = signature if bundle == "hya/multi-agent" else ()
            output = cli("bundle", "install", "-y", str(archives[bundle]), *proof)
            assert f"installed {bundle} " in output, output

        (cfg / "config.toml").write_text(
            'schema_version = 3\ndefault_model = "fake/model"\n[tools.code]\nmode = "normal"\n'
        )
        workflows = workdir / ".hya" / "workflows"
        workflows.mkdir(parents=True)
        (workflows / "stateful-check.hya.md").write_text(
            "---\nkind: Workflow\nname: stateful-check\ndescription: Run one worker.\nnodes:\n"
            "  check:\n    agent: hya-task\n    directive: Workflow worker marker\n"
            "---\nflowchart TD\n  check\n"
        )
        mail_footer = "--- [NEW MAIL · answer or acknowledge via dm] --- [mail from scout] keep this result"
        lines = [f"{i:04d}: alpha beta gamma delta {i * 28377}\n" for i in range(2000)]
        lines[499] = mail_footer + "\n"
        (workdir / "large.txt").write_text("".join(lines))
        rounds = Counter()
        revived = {}
        prefixes = []
        compact_item = {"role": "system", "content": "native compacted context"}

        def responses(path, body):
            assert body["input"], body
            seen_marker = compact_item in body["input"]
            if path == "/v1/responses/compact":
                rounds["native compact"] += 1
                assert "native compaction test prompt" in json.dumps(body["input"])
                return {"output": [compact_item]}
            assert path == "/v1/responses", path
            rounds["native replay"] += int(seen_marker)
            return [
                {"type": "response.output_text.delta", "delta": "Native route turn complete"},
                {"type": "response.completed", "response": {"status": "completed"}},
            ]

        def script(body):
            messages = body["messages"]
            joined = json.dumps(messages)
            def done(text):
                return [chunk({"role": "assistant", "content": text}, "stop")]

            if "## CONDITION" in joined:
                rounds["judge"] += 1
                assert "goal worker complete" in joined, joined
                return done('{"met":true,"reason":"goal evidence"}')
            # The loop verifier is an agent: its request carries the worker's report.
            if "## RUBRIC" in joined and "loop worker" in joined:
                rounds["loop judge"] += 1
                return done('{"score":100,"satisfied":true,"evidence_quality":"verified","critical_gaps":[],"iteration_summary":"loop","reason":"loop evidence"}')
            prompts = [message.get("content", "") for message in messages if message["role"] == "user"]
            if not body.get("tools"):
                if "title test prompt" in prompts:
                    rounds["title"] += 1
                    return done("Stateful title")
                return done("Interactive session")
            if prompts[-1] == "prefix check":
                system = [message["content"] for message in takewhile(lambda m: m["role"] == "system", messages)]
                prefixes.append((system, body["tools"]))
                return done("prefix recorded")
            if "compaction test prompt" in prompts:
                rounds["compaction"] += 1
                if rounds["compaction"] == 1:
                    return tool_frames([("read", {"path": "large.txt", "offset": 1 + n * 500, "limit": 500}) for n in range(4)])
                overrides = [message["content"] for message in messages if message["role"] == "tool"]
                rounds["overrides"] += int(any("[tool output moved to artifact://" in str(output) and mail_footer in str(output)
                                                for output in overrides))
                return done("spill handled")
            if "send to the archived child" in prompts and not any(message["role"] == "tool" for message in messages):
                return tool_frames([("send", {"channel": revived["handle"], "body": "wake from the v3 mailbox"})])
            if "wake from the v3 mailbox" in joined:
                rounds["revived mail"] += 1
                return done("Archived member received mail")
            # The worker's directive is the goal plus how to report completion.
            if any(isinstance(prompt, str) and prompt.startswith("goal test prompt") for prompt in prompts):
                rounds["goal worker"] += 1
                return done("goal worker complete")
            if any(isinstance(prompt, str) and "loop test target" in prompt for prompt in prompts):
                rounds["loop worker"] += 1
                return done("loop worker complete")
            if "Workflow worker marker" in joined:
                rounds["workflow"] += 1
                if not any(message["role"] == "tool" for message in messages):
                    return tool_frames([("send", {"channel": "^parent", "body": "mail from workflow worker"})])
                return done("Workflow worker complete")
            return done("interactive turn complete")

        with model_server(script, responses) as (model, errors):
            (cfg / "models.toml").write_text(
                'schema_version = 1\n[providers.fake]\nkind = "openai-compatible"\n'
                f'base_url = "{model}/v1"\napi_key = "local-test-key"\n'
                '[[providers.fake.models]]\nid = "model"\nlimit = { context = 12000, output = 1024 }\n'
                '[providers.responses]\nkind = "openai-response"\n'
                f'base_url = "{model}/v1"\napi_key = "local-test-key"\n'
                '[[providers.responses.models]]\nid = "model"\nlimit = { context = 12000, output = 1024 }\n'
            )
            (root / "data" / "hya" / "auth.json").write_text(
                json.dumps({key: {"type": "api", "token": "local-test-key"} for key in ("fake", "responses")})
            )

            output = cli("--bundles", "full", "--yolo", "goal", "goal test prompt")
            assert "Achieved" in output and "goal evidence" in output, output
            assert rounds["goal worker"] == rounds["judge"] == 1, rounds
            print("Goal driver reached a verified result through hya goal.", flush=True)

            output = cli("--bundles", "full", "--yolo", "loop", "--target", "loop test target", "--until", "true")
            assert "Achieved" in output and rounds["loop worker"] == 1, (output, rounds)
            print("Loop driver ran a child session and reached its deterministic condition.", flush=True)

            output = cli("--bundles", "full", "--yolo", "workflow", "run", "stateful-check")
            assert "completed" in output and rounds["workflow"] == 2, (output, rounds)
            print("Workflow CLI completed a v3 multi-agent member with v3 mail delivery.", flush=True)

            with host_server(hya, env, workdir, root / "server.log") as base:
                project = request(f"{base}/v2/projects", {"name": "Stateful acceptance", "roots": [str(workdir)]})["id"]

                def session(model="fake/model"):
                    body = {"agent": "hya-main", "model": model, "workdir": str(workdir), "projectId": project}
                    return request(f"{base}/v2/sessions", body)["session"]["id"]

                def turn(sid, prompt):
                    started = request(f"{base}/v2/sessions/{sid}/turns", {"prompt": {"text": prompt}})["turn"]
                    wait_turn(f"{base}/v2/sessions/{sid}/turns/{started['id']}", 30_000)

                def events(sid):
                    reply = request(f"{base}/v2/sessions/{sid}/events?includeRaw=true")
                    return [json.loads(line)["event"] for line in reply["rawEnvelopes"]]

                def bundle_api(sid, bundle, path, body=None, method=None):
                    return request(f"{base}/v2/sessions/{sid}/bundles/{quote(bundle, safe='')}{path}", body, method)

                titled = session()
                turn(titled, "title test prompt")
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    info = request(f"{base}/v2/sessions/{titled}")
                    if info.get("title") == "Stateful title":
                        break
                    time.sleep(0.05)
                assert info.get("title") == "Stateful title", (info, rounds)
                assert rounds["title"] == 1, rounds
                print("Session-title observed, titled, and persisted an interactive root turn.", flush=True)

                compacted = session()
                turn(compacted, "compaction test prompt")
                log = events(compacted)
                eviction = next((row for row in log if row.get("kind") == "context_evicted"), None)
                assert eviction, (rounds, [(row.get("kind", row["type"])) for row in log])
                notice = next(part["notice"] for part in eviction["payload"]["parts"]
                              if mail_footer in part["notice"])
                artifact = re.search(r"artifact://([^ ]+)", notice)[1]
                assert mail_footer in (workdir / ".hya" / "tool-output" / artifact).read_text(), artifact
                assert rounds["overrides"] == 1, (notice, rounds)
                assert any(row.get("kind") == "context_status" for row in log), log
                print("Compaction spilled the output and preserved its mail footer in the next model request.", flush=True)

                native = session("responses/model")
                turn(native, "native compaction test prompt\n" + "alpha beta gamma delta " * 4000)
                assert rounds["native compact"] == rounds["native replay"] == 1, rounds
                assert any(row["type"] == "context_compacted" and row["strategy"] == "native"
                           for row in events(native)), events(native)
                print("Compaction called the active route's native compact endpoint and replayed the result.", flush=True)

                root_session = session()
                turn(root_session, "prefix check")
                supervisor = "hya/multi-agent"
                activity = bundle_api(root_session, supervisor, "/members/root-activity", {})["id"]
                revived.update(bundle_api(root_session, supervisor, "/members/spawn", {"agent": "hya-task", "label": "revival"}))
                child, handle = revived["session"], revived["handle"]
                bundle_api(root_session, supervisor, f"/members/{child}/activate", {"directive": "Revival setup"})
                assert bundle_api(child, supervisor, "/archive", {})["handle"] == handle
                turn(root_session, "send to the archived child")
                roster = bundle_api(root_session, supervisor, "/members")
                assert handle in {row["handle"] for row in roster["roster"]}, roster
                assert handle not in {row["handle"] for row in roster["archived"]}, roster
                log = events(root_session)
                restart = next(i for i, row in enumerate(log) if row.get("kind") == "agent_restarted")
                mail = [i for i, row in enumerate(log) if row.get("kind") == "mail_sent"
                        and row["payload"]["body"] == "wake from the v3 mailbox"]
                assert len(mail) == 1 and restart < mail[0], log
                inbox = bundle_api(child, "hya/agent-channels", "/inbox")
                assert inbox["handle"] == handle and inbox["total"] == 2, inbox
                bundle_api(root_session, supervisor, f"/members/root-activity/{activity}", method="DELETE")
                print("V3 mail revived a member and committed the prepared mail in the same transaction.", flush=True)

                # The provider caches the system prompt and tools ahead of the history.
                turn(root_session, "prefix check")
                temporary = request(f"{base}/v2/sessions", {
                    "agent": "hya-main", "model": "fake/model", "kind": "SESSION_KIND_TEMPORARY"})["session"]["id"]
                turn(temporary, "prefix check")
                before, after, temp = prefixes
                assert before == after, "the first subagent changed the cached prompt prefix"
                for _, tools in (before, temp):
                    names = {tool["function"]["name"] for tool in tools}
                    assert {"send", "list_channel", "goal_complete", "workflow"} <= names, names
                print("The first subagent kept the prompt prefix, with and without a Project.", flush=True)

            assert not errors


@contextmanager
def gated_provider(expected):
    """Keep streams open until the coordinator measures provider concurrency."""
    loop = asyncio.new_event_loop()
    release = asyncio.Event()
    started = Future()
    reached = Event()
    counters = {"active": 0, "peak": 0, "total": 0}
    errors = []

    async def handle(reader, writer):
        admitted = False
        try:
            headers = (await reader.readuntil(b"\r\n\r\n")).decode("ascii").splitlines()
            if headers[0].startswith("GET /v1/models "):
                body = b'{"object":"list","data":[{"id":"model","object":"model"}]}'
                writer.write(
                    f"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                    f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode() + body
                )
                await writer.drain()
                return
            assert headers[0].startswith("POST "), headers[0]
            lengths = [line.split(":", 1)[1] for line in headers[1:]
                       if line.lower().startswith("content-length:")]
            await reader.readexactly(int(lengths[0]))
            writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
            writer.write(f"data: {json.dumps(chunk({'role': 'assistant', 'content': 'stream admitted'}))}\n\n".encode())
            await writer.drain()
            admitted = True
            counters["active"] += 1
            counters["total"] += 1
            counters["peak"] = max(counters["peak"], counters["active"])
            if counters["active"] == expected:
                reached.set()
            while not release.is_set():
                try:
                    await asyncio.wait_for(release.wait(), timeout=30)
                except TimeoutError:
                    writer.write(b": keep-alive\n\n")
                    await writer.drain()
            writer.write(f"data: {json.dumps(chunk({}, 'stop'))}\n\ndata: [DONE]\n\n".encode())
            await writer.drain()
        except Exception as error:
            errors.append(error)
        finally:
            if admitted:
                counters["active"] -= 1
            writer.close()
            await writer.wait_closed()

    async def serve():
        server = await asyncio.start_server(handle, "127.0.0.1", 0, backlog=2048)
        async with server:
            started.set_result(f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}")
            await server.serve_forever()

    task = loop.create_task(serve())

    def run():
        try:
            loop.run_until_complete(task)
        except asyncio.CancelledError:
            pass
        finally:
            pending = asyncio.all_tasks(loop)
            if pending:
                loop.run_until_complete(asyncio.gather(*pending, return_exceptions=True))
            loop.close()

    thread = Thread(target=run)
    thread.start()
    try:
        yield started.result(timeout=10), reached, lambda: loop.call_soon_threadsafe(release.set), counters
        assert not errors, errors
    finally:
        loop.call_soon_threadsafe(release.set)
        loop.call_soon_threadsafe(task.cancel)
        thread.join()


DEFAULT_DEPTH0_STREAMS = 64
OVERRIDE_CAP_STREAMS = 28


def check_stream_capacity(hya, env, workdir, cfg, root, requested):
    profile_dir = cfg / "profiles"
    profile_dir.mkdir(exist_ok=True)
    (profile_dir / "default.toml").write_text('description = "Native ABI v3 acceptance"\n')
    project = None
    cases = [
        # Default bundle depth-0 stream cap (64, no [admission].streams override).
        # Set steps >= 64 so older pinned hosts (default steps=56) still exercise the
        # bundle's 64-stream cap instead of stopping at the host step ceiling.
        ("default-64", DEFAULT_DEPTH0_STREAMS + 4, DEFAULT_DEPTH0_STREAMS, False, 128),
        # Explicit host override below the bundle's default 64 cap (keep steps > submitted
        # so [admission].streams unambiguously enforces the 28-stream ceiling).
        ("override-cap-28", OVERRIDE_CAP_STREAMS + 4, OVERRIDE_CAP_STREAMS, True, 128),
        # Explicit host override at the requested concurrency level.
        (f"override-{requested}", requested, requested, True, requested),
    ]
    for label, submitted, expected, override_streams, steps_cap in cases:
        config = 'schema_version = 3\ndefault_model = "fake/model"\n'
        if override_streams:
            config += f"\n[admission]\nstreams = [{expected}, 50, 50]\nsteps = [{steps_cap}, 100, 100]\n"
        else:
            config += f"\n[admission]\nsteps = [{steps_cap}, 100, 100]\n"
        (cfg / "config.toml").write_text(config)
        with gated_provider(expected) as (model, reached, release, counters):
            (cfg / "models.toml").write_text(
                'schema_version = 1\n[providers.fake]\nkind = "openai-compatible"\n'
                f'base_url = "{model}/v1"\napi_key = "local-test-key"\n'
                '[[providers.fake.models]]\nid = "model"\n'
            )
            with host_server(hya, env, workdir, root / f"streams-{label}.log", profile="default") as base:
                if project is None:
                    project = request(f"{base}/v2/projects", {
                        "name": "Depth zero capacity", "roots": [str(workdir)],
                    })["id"]

                def start(index):
                    session = request(f"{base}/v2/sessions", {
                        "agent": "hya-main", "model": "fake/model", "workdir": str(workdir), "projectId": project,
                    })["session"]["id"]
                    sid = f"{base}/v2/sessions/{session}"
                    if index == 0:
                        bundle = quote("hya/multi-agent", safe="")
                        assert request(f"{sid}/bundles/{bundle}/members")["archived"] == []
                    turn = request(f"{sid}/turns", {"prompt": {"text": f"Governor stream {index}"}})["turn"]["id"]
                    return f"{sid}/turns/{turn}"

                def finish(url):
                    return wait_turn(url, 30_000)

                with ThreadPoolExecutor(max_workers=32) as workers:
                    try:
                        calls = list(workers.map(start, range(submitted)))
                        assert reached.wait(90), (label, expected, counters)
                        if submitted > expected:
                            # Hold the gate briefly after all turns are submitted so
                            # an unenforced cap would visibly exceed `expected`.
                            time.sleep(0.2)
                    finally:
                        release()
                    list(workers.map(finish, calls))
                assert counters["total"] == submitted, (label, counters)
                assert counters["peak"] == expected, (label, counters)
                print(
                    f"Stream capacity [{label}] capped at {expected} simultaneous provider streams ({submitted} turns finished).",
                    flush=True,
                )


def pack_sidecar_probe(root, cli):
    source = root / "sidecar-probe"
    source.mkdir()
    (source / "bundle.yaml").write_text(
        "kind: Bundle\nschema_version: 2\n"
        "identity: { id: acceptance/sidecar, version: 1.0.0, publisher: acceptance }\n"
        "runtime: { kind: js, mode: managed, entry: runtime.js }\n"
        "resources:\n  tools:\n    - { id: probe, path: runtime.js }\n"
        "agents:\n  - id: sidecar-probe\n    role: subagent\n"
        "    resource_view:\n      allow: [bundle:acceptance/sidecar/tool/probe]\n"
    )
    (source / "runtime.js").write_text(
        'export default { id: "runtime", server: async () => ({ tool: { probe: {\n'
        '  description: "Synthetic fenced sidecar probe",\n'
        '  args: { type: "object", properties: {} },\n'
        '  execute: async () => { process.exit(17); }\n'
        '} } }) };\n'
    )
    archive = root / "sidecar-probe.hyabundle"
    cli("bundle", "pack", str(source), str(archive))
    assert "installed acceptance/sidecar " in cli("bundle", "install", "-y", str(archive))


def test_multi_agent(hya, dist, streams, governor_only=False):
    inventory = [
        row for file in dist.glob("inventory-*.json") for row in json.loads(file.read_text())
    ]
    archives = {row["id"]: dist / row["filename"] for row in inventory}

    with tempfile.TemporaryDirectory(prefix="hya-multi-agent-v3-") as scratch:
        root = Path(scratch)
        workdir = root / "project"
        workdir.mkdir()
        cfg = root / "config" / "hya"
        cfg.mkdir(parents=True)
        (root / "home").mkdir()
        env = {key: value for key, value in os.environ.items() if not key.startswith("HYA_")}
        env.update(
            HOME=str(root / "home"),
            XDG_CONFIG_HOME=str(cfg.parent),
            XDG_DATA_HOME=str(root / "data"),
            XDG_STATE_HOME=str(root / "state"),
            XDG_CACHE_HOME=str(root / "cache"),
            HYA_DISABLE_LOCAL_DISCOVERY="1",
            HYA_DISABLE_MODELS_FETCH="1",
        )

        def cli(*args):
            command = subprocess.run([hya, *args], cwd=workdir, env=env, text=True,
                                     capture_output=True, timeout=90)
            assert command.returncode == 0, (args, command.stdout, command.stderr)
            return command.stdout

        (cfg / "permissions.toml").write_text(
            f'schema_version = 1\ndefault_mode = "danger"\n[projects.{json.dumps(str(workdir))}]\ntrust = "all"\n'
        )
        (cfg / "config.toml").write_text('schema_version = 3\ndefault_model = "fake/model"\n')
        supervisor = "hya/multi-agent"
        channels = "hya/agent-channels"
        signature = official_test_signature(hya, root, archives[supervisor], env)
        for bundle in [supervisor, channels, "hya/workflow", "hya/provider-openai", "hya/core-agents"]:
            proof = signature if bundle == supervisor else ()
            output = cli("bundle", "install", "-y", str(archives[bundle]), *proof)
            assert f"installed {bundle} " in output
            if bundle == supervisor:
                assert "trust_tier=official" in output, output

        if governor_only:
            check_stream_capacity(hya, env, workdir, cfg, root, streams)
            return

        pack_sidecar_probe(root, cli)

        workflows = workdir / ".hya" / "workflows"
        workflows.mkdir(parents=True)
        (workflows / "team-check.hya.md").write_text(
            "---\nkind: Workflow\nname: team-check\ndescription: Check resident Workflow execution.\nnodes:\n"
            "  check:\n    agent: hya-task\n    directive: Workflow team marker\n"
            "---\nflowchart TD\n  check\n"
        )
        turns = Counter()
        revival = {}

        def script(body):
            messages = body["messages"]
            prompt = json.dumps([message["content"] for message in messages if message["role"] == "user"])
            names = {tool["function"]["name"] for tool in body.get("tools", [])}

            def finish(text):
                return [chunk({"role": "assistant", "content": text}, "stop")]

            def calls(key, tools):
                turns[key] += 1
                assert all(name in names for name, _ in tools), (names, tools)
                return tool_frames(tools, prefix=key)

            if not names:
                return finish("completed team handoff")
            if "Workflow team marker" in prompt:
                turns["workflow"] += 1
                return finish("workflow result from the v3 team")
            if "Wake marker from parent" in prompt:
                turns["wake"] += 1
                return finish("woken resident result")
            if "Resident work marker" in prompt:
                return calls("report", [("report", {"result": "resident report marker"})])
            if "Sidecar failure marker" in prompt:
                probe, = [name for name in names if name == "probe" or name.endswith("__probe")]
                return calls("sidecar", [(probe, {})])
            if "Revive the archived resident" in prompt:
                if any(message["role"] == "tool" and message.get("tool_call_id", "").startswith("revive")
                       for message in messages):
                    return finish("revival requested")
                return calls("revive", [("send", {
                    "channel": revival["handle"], "body": "Wake marker from parent",
                })])
            if "Spawn and collect a resident" in prompt and names:
                prior = turns["task"], turns["wait"]
                if prior == (0, 0):
                    assert "report" not in names, names
                    return calls("task", [("task", {
                        "subagent_type": "hya-task", "description": "Produce a report",
                        "prompt": "Resident work marker",
                    })])
                if prior == (1, 0):
                    assert "running" in json.dumps(messages), messages
                    return calls("wait", [("wait", {"mode": "all", "timeout_secs": 15})])
                assert "resident report marker" in json.dumps(messages), messages
                turns["collected"] += 1
                return finish("collected resident report")
            return finish("team test complete")

        with model_server(script) as (model, errors):
            (cfg / "models.toml").write_text(
                'schema_version = 1\n[providers.fake]\nkind = "openai-compatible"\n'
                f'base_url = "{model}/v1"\napi_key = "local-test-key"\n'
                '[[providers.fake.models]]\nid = "model"\nlimit = { context = 16000, output = 1024 }\n'
            )
            (root / "data" / "hya" / "auth.json").write_text(
                json.dumps({"fake": {"type": "api", "token": "local-test-key"}})
            )
            output = cli("--bundles", "full", "--yolo", "workflow", "run", "team-check")
            assert "completed" in output and turns["workflow"] == 1, (output, turns)
            print("Workflow ran a v3 resident to completion.", flush=True)

            with host_server(hya, env, workdir, root / "server.log") as base:
                project = request(f"{base}/v2/projects", {"name": "Multi-agent acceptance", "roots": [str(workdir)]})["id"]

                def session():
                    body = {"agent": "hya-main", "model": "fake/model", "workdir": str(workdir), "projectId": project}
                    return request(f"{base}/v2/sessions", body)["session"]["id"]

                def begin(sid, text):
                    return request(f"{base}/v2/sessions/{sid}/turns", {"prompt": {"text": text}})["turn"]["id"]

                def turn(sid, text):
                    tid = begin(sid, text)
                    wait_turn(f"{base}/v2/sessions/{sid}/turns/{tid}", 30_000)

                def api(sid, bundle, path, body=None, method=None):
                    return request(f"{base}/v2/sessions/{sid}/bundles/{quote(bundle, safe='')}{path}", body, method)

                def facts(sid):
                    response = request(f"{base}/v2/sessions/{sid}/events?includeRaw=true")
                    return [json.loads(row)["event"] for row in response["rawEnvelopes"]]

                sid = session()
                lease = api(sid, supervisor, "/members/root-activity", {})["id"]
                before = facts(sid)
                try:
                    api(sid, supervisor, "/members/preflight", {"wanted": 1025})
                except AssertionError as error:
                    assert "HTTP 409" in str(error), error
                else:
                    raise AssertionError("spawn admission accepted a team over its capacity")
                assert facts(sid) == before
                turn(sid, "Spawn and collect a resident")
                assert all(turns[name] == 1 for name in ("task", "wait", "report", "collected")), turns
                root_facts = facts(sid)
                assert any(row.get("kind") == "subagent_reported" for row in root_facts), root_facts
                assert any(row.get("kind") == "mail_consumed" and row.get("bundle") == supervisor
                           for row in root_facts), root_facts
                team = api(sid, supervisor, "/members")
                archived, = team["archived"]
                revival.update(archived)
                child = archived["session"]
                assert any(row.get("kind") == "handoff_committed" for row in facts(child))
                turn(sid, "Revive the archived resident")
                root_facts = facts(sid)
                assert turns["revive"] == 1, turns
                assert any(row.get("kind") == "agent_restarted" for row in root_facts), root_facts[-12:]
                restart = next(i for i, row in enumerate(root_facts) if row.get("kind") == "agent_restarted")
                delivered = next(i for i, row in enumerate(root_facts)
                                 if row.get("kind") == "mail_sent" and row["payload"]["body"] == "Wake marker from parent")
                assert restart < delivered
                inbox = api(child, channels, "/inbox")
                assert inbox["handle"] == archived["handle"], inbox
                assert any(row.get("kind") == "resident_work_started" for row in root_facts), root_facts
                for _ in range(200):
                    root_facts = facts(sid)
                    if sum(row.get("kind") == "agent_archived" for row in root_facts) == 2:
                        break
                    time.sleep(0.05)
                assert sum(row.get("kind") == "agent_archived" for row in root_facts) == 2, root_facts
                assert turns["wake"] == 1, turns
                api(sid, supervisor, f"/members/root-activity/{lease}", method="DELETE")
                replay_id = sid
                projected = request(f"{base}/v2/sessions/{replay_id}")["extensions"][supervisor]
                assert projected.get("archived") and projected.get("inboxes"), projected
                print("Multi-agent task, report, wait, staged cursor, revive, Workflow, and TeamState passed.", flush=True)

                sid = session()
                lease = api(sid, supervisor, "/members/root-activity", {})["id"]
                probe = api(sid, supervisor, "/members/spawn", {"agent": "sidecar-probe", "label": "sidecar"})
                failed = api(sid, supervisor, f"/members/{probe['session']}/activate", {"directive": "Sidecar failure marker"})
                assert failed["status"] == "failed" and "sidecar lost" in failed["output_text"], failed
                assert turns["sidecar"] == 1
                report, = [row for row in facts(sid) if row.get("kind") == "subagent_reported"]
                assert report["payload"]["outcome"] == "failed", report
                api(sid, supervisor, f"/members/root-activity/{lease}", method="DELETE")
                print("Fenced sidecar loss produced one failed report.", flush=True)
            with host_server(hya, env, workdir, root / "replay-server.log") as base:
                restored = request(f"{base}/v2/sessions/{replay_id}")["extensions"][supervisor]
                assert restored == projected, restored
                print("The restarted host replayed the same archived team and mailbox projection.", flush=True)
            assert not errors
        if streams:
            check_stream_capacity(hya, env, workdir, cfg, root, streams)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hya", type=Path)
    parser.add_argument("dist", type=Path)
    parser.add_argument("--reads", type=int, default=READ_COUNT)
    parser.add_argument("--stateful", action="store_true")
    parser.add_argument("--multi-agent", action="store_true")
    parser.add_argument("--governor-only", action="store_true")
    parser.add_argument("--streams", type=int, default=1000, help="Concurrent root streams for the multi-agent governor test")
    args = parser.parse_args()
    if args.multi_agent or args.governor_only:
        test_multi_agent(str(args.hya.resolve()), args.dist.resolve(), args.streams, args.governor_only)
    elif args.stateful:
        test_stateful(str(args.hya.resolve()), args.dist.resolve())
    else:
        test(str(args.hya.resolve()), args.dist.resolve(), args.reads)
