#!/usr/bin/env python3
"""Exercise packaged provider codecs through the real Hya host and local HTTP."""
import argparse
from base64 import urlsafe_b64encode
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import selectors
import ssl
import subprocess
import tempfile
import time
from threading import Thread
from urllib.parse import parse_qs, urlencode, urlparse
from urllib.request import Request, urlopen

from turn_wait import wait_turn

PROVIDERS = {
    "anthropic": ("anthropic", "claude-opus-4-6"),
    "google": ("google", "gemini-3-pro"),
    "openai": ("openai-response", "gpt-5.4"),
    "grok": ("grok-build", "grok-4.5"),
    "chatgpt": ("openai-chatgpt", "gpt-6.2-sol"),
}


CHATGPT_SCOPE = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
CHATGPT_CLIENT = "oaiapp_test"
CHATGPT_ORIGIN = "https://auth.openai.com"
CHATGPT_REVOKE_PATH = "/api/accounts/oauth/revoke"


def b64url(data):
    return urlsafe_b64encode(data).rstrip(b"=")


def api(base, path, body):
    request = Request(base + path, json.dumps(body).encode(), {"Content-Type": "application/json"})
    with urlopen(request, timeout=55) as response:
        return json.load(response)


def wait_provider_turn(base, route, expected="TURN_STATE_FINISHED"):
    return wait_turn(base + route, 45_000, http_timeout=55, expected=expected)


def frames(name, call):
    if name == "anthropic":
        yield {"type": "message_start", "message": {"usage": {"input_tokens": 45}}}
        if call:
            yield {"type": "content_block_start", "index": 0,
                   "content_block": {"type": "tool_use", "id": "tool_1", "name": "read"}}
            delta = {"type": "input_json_delta", "partial_json": '{"path":"proof.txt"}'}
        else:
            yield {"type": "content_block_start", "index": 0, "content_block": {"type": "text"}}
            delta = {"type": "text_delta", "text": "provider e2e complete"}
        yield {"type": "content_block_delta", "index": 0, "delta": delta}
        yield {"type": "content_block_stop", "index": 0}
        yield {"type": "message_delta", "delta": {"stop_reason": "tool_use" if call else "end_turn"}}
        yield {"type": "message_stop"}
    elif name == "google":
        yield {"candidates": [{"content": {"parts": [
            {"thought": True, "text": "checking", "thoughtSignature": "fixture-signature"},
        ]}}]}
        part = ({"functionCall": {"name": "read", "id": "tool_1", "args": {"path": "proof.txt"}}}
                if call else {"text": "provider e2e complete"})
        yield {"candidates": [{"content": {"parts": [part]}, "finishReason": "STOP"}]}
    else:
        yield {"type": "response.output_item.added", "output_index": 0,
               "item": {"type": "reasoning", "id": "rs_1"}}
        yield {"type": "response.reasoning_summary_text.delta", "output_index": 0,
               "summary_index": 0, "delta": "checking"}
        if call:
            yield {"type": "response.output_item.done", "output_index": 1, "item": {
                "type": "function_call", "name": "read", "call_id": "tool_1",
                "arguments": '{"path":"proof.txt"}',
                **({"namespace": "hya"} if name == "chatgpt" else {}),
            }}
        else:
            yield {"type": "response.output_text.delta", "output_index": 1,
                   "delta": "provider e2e complete"}
        yield {"type": "response.completed", "response": {"output": [
            {"type": "reasoning", "id": "rs_1", "encrypted_content": "fixture-encrypted"},
        ]}}


@contextmanager
def upstream():
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass

        def do_POST(self):
            try:
                name = self.path.split("/")[1]
                data = self.rfile.read(int(self.headers["Content-Length"]))
                body = json.loads(data)
                key_header = {"anthropic": "x-api-key", "google": "x-goog-api-key"}.get(
                    name, "authorization")
                expected = "Bearer fixture-key" if key_header == "authorization" else "fixture-key"
                assert self.headers[key_header] == expected, dict(self.headers)
                if name == "anthropic":
                    assert self.headers["anthropic-version"] == "2023-06-01"
                    assert "cache_control" in data.decode(), body
                if name == "grok":
                    assert self.headers["x-grok-client-identifier"] == "grok-cli", dict(self.headers)
                    if not self.path.endswith("/responses/compact"):
                        assert "reasoning.encrypted_content" in body["include"]
                if name == "chatgpt":
                    assert self.path == "/chatgpt/v1/responses", self.path
                    assert body["stream"] is True and body["store"] is False, body
                    assert all(item.get("role") != "system" for item in body["input"]), body
                    assert [tool["type"] for tool in body["tools"]] == ["namespace"], body["tools"]
                    replayed = [item for item in body["input"] if item.get("type") == "function_call"]
                    assert all(item.get("namespace") == "hya" for item in replayed), replayed
                calls = self.server.requests.setdefault(name, [])
                calls.append(body)
                if self.path.endswith("/responses/compact"):
                    payload = b'{"output":[{"type":"compaction","encrypted_content":"compact-fixture"}]}'
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return
                if name == "chat":
                    text = body["messages"][-1]["content"]
                    sse = {
                        "Chat done fixture": b"data: [DONE]\r\n\r\n",
                        "Chat empty fixture": b"",
                        "Chat malformed fixture": b"data: {not-json}\r\n\r\n",
                    }[text]
                else:
                    sse = "".join(f"data: {json.dumps(frame)}\r\n\r\n"
                                  for frame in frames(name, len(calls) == 1)).encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                for offset in range(0, len(sse), 43):
                    chunk = sse[offset:offset + 43]
                    self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
                    self.wfile.flush()
                self.wfile.write(b"0\r\n\r\n")
            except Exception as error:
                self.server.errors.append(error)
                self.send_error(500)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.requests = {}
        server.errors = []
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", server.requests
        finally:
            server.shutdown()
            thread.join()
            if server.errors:
                raise server.errors[0]


@contextmanager
def host(hya, env, project):
    with tempfile.TemporaryFile() as error_log, subprocess.Popen(
        [hya, "--bundles", "full", "--yolo", "server", "run", "--bind", "127.0.0.1:0"],
        cwd=project, env=env, stdout=subprocess.PIPE, stderr=error_log,
    ) as proc:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(proc.stdout, selectors.EVENT_READ)
                assert selector.select(30), "Host startup timed out"
                line = proc.stdout.readline().decode()
            match = re.search(r"127\.0\.0\.1:\d+", line)
            assert match, line
            yield f"http://{match.group()}"
        except Exception:
            error_log.seek(0)
            print(error_log.read().decode())
            raise
        finally:
            proc.terminate()
            proc.wait(timeout=10)


@contextmanager
def oauth_proxy(root):
    """Terminate only the fixture's OAuth HTTPS origins on loopback."""
    ca, ca_key = root / "ca.pem", root / "ca.key"
    cert, key, csr = (root / name for name in ("oauth.pem", "oauth.key", "oauth.csr"))
    extensions = root / "oauth.ext"
    extensions.write_text("basicConstraints=CA:FALSE\n"
                          "subjectAltName=DNS:auth.openai.com,DNS:auth.x.ai\n")
    commands = [
        ["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
         "-subj", "/CN=Provider E2E CA", "-keyout", ca_key, "-out", ca],
        ["req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=auth.x.ai",
         "-keyout", key, "-out", csr],
        ["x509", "-req", "-CA", ca, "-CAkey", ca_key, "-set_serial", "1", "-days", "1",
         "-in", csr, "-extfile", extensions, "-out", cert],
    ]
    for command in commands:
        subprocess.run(["openssl", *command], check=True, capture_output=True, timeout=15)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(cert, key)

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass

        def do_CONNECT(self):
            assert self.path in ("auth.openai.com:443", "auth.x.ai:443"), self.path
            self.send_response_only(200)
            self.end_headers()
            self.wfile.flush()
            with tls.wrap_socket(self.connection, server_side=True) as stream:
                Handler(stream, self.client_address, self.server)
            self.close_connection = True

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"])).decode()
            path = self.path
            status = 200
            if path == "/oauth2/device/code":
                assert "grok-cli%3Aaccess" in body
                payload = {"device_code": "grok-code", "user_code": "CODE", "interval": 1}
            elif path == "/api/accounts/oauth/token":
                form = parse_qs(body)
                assert form["grant_type"] == ["authorization_code"], form
                assert form["client_id"] == [CHATGPT_CLIENT], form
                assert form["resource"] == ["https://api.openai.com/v1"], form
                assert form["redirect_uri"] == ["http://127.0.0.1:1455/auth/callback"], form
                assert len(form["code_verifier"][0]) >= 43, form
                nonce = form["code"][0]
                header = {"alg": "none"}
                claims = {
                    "iss": CHATGPT_ORIGIN, "aud": CHATGPT_CLIENT, "sub": "fixture-account",
                    "nonce": nonce, "iat": int(time.time()), "exp": int(time.time()) + 3600,
                }
                id_token = b".".join(b64url(json.dumps(item).encode()) for item in (header, claims))
                payload = {
                    "access_token": "fixture-key", "refresh_token": "fixture-refresh",
                    "id_token": id_token.decode() + ".",
                    "scope": CHATGPT_SCOPE, "expires_in": 3600,
                }
            elif path == CHATGPT_REVOKE_PATH:
                form = parse_qs(body)
                assert form == {
                    "token": ["fixture-refresh"],
                    "token_type_hint": ["refresh_token"],
                    "client_id": [CHATGPT_CLIENT],
                }, form
                if path not in self.server.requests:
                    status = 503
                    payload = {"error": "temporarily_unavailable"}
                else:
                    payload = None
            else:
                form = parse_qs(body)
                assert path == "/oauth2/token" and form["device_code"] == ["grok-code"], form
                payload = {"access_token": "fixture-key", "refresh_token": "fixture-refresh", "expires_in": 3600}
            data = b"" if payload is None else json.dumps(payload).encode()
            self.server.requests.append(path)
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.requests = []
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            url = f"http://127.0.0.1:{server.server_port}"
            yield {
                "HTTPS_PROXY": url, "HTTP_PROXY": url, "ALL_PROXY": url,
                "NO_PROXY": "127.0.0.1,localhost", "SSL_CERT_FILE": str(ca),
            }, server.requests
        finally:
            server.shutdown()
            thread.join()


@contextmanager
def verify_oauth(hya, env, project, root, endpoint):
    with oauth_proxy(root) as (proxy_env, oauth_requests):
        child_env = {key: value for key, value in env.items()
                     if key.lower() not in ("https_proxy", "http_proxy", "all_proxy", "no_proxy")}
        child_env.update(proxy_env)
        for name, kind in [
            ("grok", "grok-build"),
            ("chatgpt", "chatgpt-plan"),
        ]:
            args = [hya, "--bundles", "full", "auth", "login", name,
                    "--oauth", kind, "--no-browser", "--base-url",
                    f"{endpoint}/{name}/v1"]
            with subprocess.Popen(args, env=child_env, cwd=project, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE) as proc:
                try:
                    if name == "chatgpt":
                        with selectors.DefaultSelector() as selector:
                            selector.register(proc.stderr, selectors.EVENT_READ)
                            assert selector.select(20), "ChatGPT loopback prompt timed out"
                            line = proc.stderr.readline().decode()
                        match = re.search(r"https://auth\.openai\.com/api/accounts/authorize\?\S+", line)
                        assert match, line
                        params = parse_qs(urlparse(match.group()).query)
                        assert params["client_id"] == ["dynamic_agent_client"], params
                        assert params["redirect_uri"] == ["http://127.0.0.1:1455/auth/callback"], params
                        # The fake authorization code carries the nonce to the fixture token endpoint.
                        query = urlencode({
                            "state": params["state"][0], "code": params["nonce"][0],
                            "client_id": CHATGPT_CLIENT, "scope": CHATGPT_SCOPE,
                        })
                        with urlopen(f"{params['redirect_uri'][0]}?{query}", timeout=5):
                            pass
                    out, err = proc.communicate(timeout=30)
                    assert proc.returncode == 0, (name, out.decode(), err.decode())
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait(timeout=5)
            print(f"PASS {name}: OAuth credentials issued and saved by the real host", flush=True)
        assert oauth_requests.count("/oauth2/token") == 1, oauth_requests
        assert oauth_requests.count("/api/accounts/oauth/token") == 1, oauth_requests
        yield

        args = [hya, "--bundles", "full", "auth", "logout"]
        help_text = subprocess.check_output([*args, "--help"], cwd=project, env=child_env,
                                            text=True, timeout=10)
        if "--forget" not in help_text:
            print("SKIP ChatGPT revocation: this host has local-only logout", flush=True)
            return
        result = subprocess.run([*args, "chatgpt"], cwd=project, env=child_env,
                                capture_output=True, text=True, timeout=30)
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert "not confirmed" not in (result.stdout + result.stderr).lower(), result
        assert oauth_requests.count(CHATGPT_REVOKE_PATH) == 2, oauth_requests
        print("PASS chatgpt: logout retried issuer revocation after 503 and accepted empty 200",
              flush=True)


def write_fake_claude_cli(cli_path: Path, verify_path: Path):
    """Create an offline Claude CLI fixture exercising SDK MCP two-call out-of-order rendezvous."""
    cli_path.write_text(f"""#!/usr/bin/env bun
import {{ writeFileSync }} from "node:fs";
import {{ createInterface }} from "node:readline";

const verifyPath = {json.dumps(str(verify_path))};
const rl = createInterface({{ input: process.stdin, crlfDelay: Infinity }});
const send = (obj) => process.stdout.write(JSON.stringify(obj) + "\\n");
const results = {{}};
let done = false;

function maybeFinish() {{
  if (done || !results.toolu_sdk_a || !results.toolu_sdk_b) return;
  done = true;
  writeFileSync(verifyPath, JSON.stringify(results));
  const text = "sdk-alias-e2e-ok";
  send({{ type: "stream_event", event: {{ type: "content_block_start", index: 0, content_block: {{ type: "text" }} }} }});
  send({{ type: "stream_event", event: {{ type: "content_block_delta", index: 0, delta: {{ type: "text_delta", text }} }} }});
  send({{ type: "stream_event", event: {{ type: "content_block_stop", index: 0 }} }});
  send({{ type: "stream_event", event: {{ type: "message_delta", delta: {{ stop_reason: "end_turn" }} }} }});
  send({{ type: "stream_event", event: {{ type: "message_stop" }} }});
  send({{ type: "result", subtype: "success", is_error: false, result: text }});
}}

for await (const line of rl) {{
  if (!line.trim()) continue;
  const msg = JSON.parse(line);
  if (msg.type === "control_request" && msg.request?.subtype === "initialize") {{
    send({{
      type: "control_response",
      response: {{
        subtype: "success",
        request_id: msg.request_id,
        response: {{
          commands: [],
          output_style: "default",
          models: [{{ value: "opus", resolvedModel: "claude-opus-4-6", displayName: "Claude Opus 4.6" }}],
          account: {{ email: "fixture@example.com", subscriptionType: "max" }},
        }},
      }},
    }});
  }} else if (msg.type === "user") {{
    send({{ type: "stream_event", event: {{ type: "content_block_start", index: 0, content_block: {{ type: "tool_use", id: "toolu_sdk_a", name: "mcp__hya__read" }} }} }});
    send({{ type: "stream_event", event: {{ type: "content_block_delta", index: 0, delta: {{ type: "input_json_delta", partial_json: '{{"path":"alpha.txt"}}' }} }} }});
    send({{ type: "stream_event", event: {{ type: "content_block_stop", index: 0 }} }});
    send({{ type: "stream_event", event: {{ type: "content_block_start", index: 1, content_block: {{ type: "tool_use", id: "toolu_sdk_b", name: "mcp__hya__read" }} }} }});
    send({{ type: "stream_event", event: {{ type: "content_block_delta", index: 1, delta: {{ type: "input_json_delta", partial_json: '{{"path":"beta.txt"}}' }} }} }});
    send({{ type: "stream_event", event: {{ type: "content_block_stop", index: 1 }} }});
    send({{ type: "stream_event", event: {{ type: "message_delta", delta: {{ stop_reason: "tool_use" }} }} }});
    send({{ type: "stream_event", event: {{ type: "message_stop" }} }});
    // Send MCP calls in reverse order relative to tool_use declaration to exercise strict ID matching.
    send({{
      type: "control_request",
      request_id: "toolu_sdk_b",
      request: {{
        subtype: "mcp_message",
        server_name: "hya",
        message: {{
          jsonrpc: "2.0",
          id: 2,
          method: "tools/call",
          params: {{ name: "read", arguments: {{ path: "beta.txt" }}, _meta: {{ "claudecode/toolUseId": "toolu_sdk_b" }} }},
        }},
      }},
    }});
    setTimeout(() => {{
      send({{
        type: "control_request",
        request_id: "toolu_sdk_a",
        request: {{
          subtype: "mcp_message",
          server_name: "hya",
          message: {{
            jsonrpc: "2.0",
            id: 1,
            method: "tools/call",
            params: {{ name: "read", arguments: {{ path: "alpha.txt" }}, _meta: {{ "claudecode/toolUseId": "toolu_sdk_a" }} }},
          }},
        }},
      }});
    }}, 15);
  }} else if (msg.type === "control_response" && msg.response?.subtype === "success") {{
    const reqId = msg.response.request_id;
    const text = msg.response.response?.mcp_response?.result?.content?.[0]?.text;
    if (typeof text === "string" && (reqId === "toolu_sdk_a" || reqId === "toolu_sdk_b")) {{
      results[reqId] = text;
      maybeFinish();
    }}
  }}
}}
""")
    cli_path.chmod(0o755)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--hya", type=Path, required=True)
    parser.add_argument("--archives", type=Path, required=True)
    parser.add_argument("--compaction-archive", type=Path)
    args = parser.parse_args()
    hya = args.hya.resolve()
    archives = args.archives.resolve()
    target = json.loads(subprocess.check_output([hya, "abi", "info", "--json"]))["target"]
    with tempfile.TemporaryDirectory(prefix="provider-v3-e2e-") as directory:
        root = Path(directory)
        project = root / "project"
        config = root / "config" / "hya"
        data = root / "data" / "hya"
        for path in (project, config, data, root / "home"):
            path.mkdir(parents=True)
        (project / "proof.txt").write_text("proof of local tool execution")
        (project / "alpha.txt").write_text("alpha-sdk-proof")
        (project / "beta.txt").write_text("beta-sdk-proof")
        fake_claude = root / "fake-claude.mjs"
        sdk_verify = root / "sdk-verify.json"
        write_fake_claude_cli(fake_claude, sdk_verify)
        anthropic_bundle_cfg = config / "bundles" / "hya" / "provider-anthropic.toml"
        anthropic_bundle_cfg.parent.mkdir(parents=True, exist_ok=True)
        anthropic_bundle_cfg.write_text(
            f'transport = "auto"\nclaude_executable = {json.dumps(str(fake_claude))}\n'
        )
        env = {key: value for key, value in os.environ.items() if not key.startswith("HYA_")}
        env.update(HOME=str(root / "home"), XDG_CONFIG_HOME=str(config.parent),
                   XDG_DATA_HOME=str(data.parent), XDG_STATE_HOME=str(root / "state"),
                   XDG_CACHE_HOME=str(root / "cache"), HYA_DISABLE_LOCAL_DISCOVERY="1",
                   HYA_DISABLE_MODELS_FETCH="1")
        (config / "permissions.toml").write_text(
            f'schema_version = 1\ndefault_mode = "danger"\n[projects.{json.dumps(str(project))}]\ntrust = "all"\n')
        (config / "config.toml").write_text('schema_version = 3\ndefault_model = "anthropic/claude-opus-4-6"\n')
        for name in ("anthropic", "google", "openai", "grok"):
            candidates = (
                archives / f"hya--provider-{name}-any.hyabundle",
                archives / f"hya--provider-{name}-{target}.hyabundle",
            )
            path = next((p for p in candidates if p.is_file()), candidates[1])
            subprocess.run([hya, "bundle", "install", "-y", path], cwd=project, env=env,
                           check=True, capture_output=True, timeout=40)
        chatgpt_archive = archives / f"hya--openai-oauth-{target}.hyabundle"
        subprocess.run([hya, "bundle", "install", "-y", chatgpt_archive], cwd=project, env=env,
                       check=True, capture_output=True, timeout=40)
        if args.compaction_archive:
            subprocess.run([hya, "bundle", "install", "-y", args.compaction_archive.resolve()],
                           cwd=project, env=env, check=True, capture_output=True, timeout=40)
            env["HYA_COMPACTION_KEEP_RECENT"] = "0"
        with upstream() as (endpoint, requests):
            models = ["schema_version = 1"]
            for name, (kind, model) in PROVIDERS.items():
                suffix = "" if name == "google" else "/v1"
                models.extend([
                    f"[providers.{name}]", f'kind = "{kind}"',
                    f'base_url = "{endpoint}/{name}{suffix}"',
                    f"[[providers.{name}.models]]", f'id = "{model}"',
                    'limit = { context = 1000000, output = 4096 }',
                ])
            models.extend([
                "[providers.claude_sdk]", 'kind = "claude-sdk"',
                'base_url = "https://api.anthropic.com/v1"',
                '[[providers.claude_sdk.models]]', 'id = "claude-opus-4-6"',
                'limit = { context = 1000000, output = 4096 }',
                "[providers.chat]", 'kind = "openai-compatible"',
                f'base_url = "{endpoint}/chat/v1"',
                '[[providers.chat.models]]', 'id = "chat-model"',
            ])
            (config / "models.toml").write_text("\n".join(models) + "\n")
            (data / "auth.json").write_text(json.dumps({
                name: {"type": "api", "token": "fixture-key"} for name in ("anthropic", "google", "openai", "chat")
            }))
            with verify_oauth(hya, env, project, root, endpoint), host(hya, env, project) as base:
                project_id = api(base, "/v2/projects", {"name": "Providers", "roots": [str(project)]})["id"]
                for name, (_, model) in PROVIDERS.items():
                    created = api(base, "/v2/sessions", {
                        "agent": "", "model": f"{name}/{model}", "workdir": str(project), "projectId": project_id,
                    })
                    session = created["session"]["id"]
                    route = f"/v2/sessions/{session}/turns"
                    if name == "chatgpt":
                        turn = api(base, route, {"prompt": {"text": "Read proof.txt before answering."}})["turn"]
                        wait_provider_turn(base, f"{route}/{turn['id']}")
                        assert len(requests.get(name, [])) == 2, requests
                        assert "proof of local tool execution" in json.dumps(requests[name][1]), requests[name][1]
                        print("PASS chatgpt: namespaced tool call round trip over chunked SSE", flush=True)
                        continue
                    for prompt in ("Read proof.txt before answering.", "Continue with a second turn."):
                        turn = api(base, route, {"prompt": {"text": prompt}})["turn"]
                        wait_provider_turn(base, f"{route}/{turn['id']}")
                    assert len(requests.get(name, [])) >= 3, requests
                    assert "proof of local tool execution" in json.dumps(requests[name][1]), requests[name][1]
                    compact = api(base, f"/v2/sessions/{session}/compact", {})
                    assert compact["compactedUntilSeq"], compact
                    previous = len(requests[name])
                    turn = api(base, route, {"prompt": {"text": "Continue after compaction."}})["turn"]
                    wait_provider_turn(base, f"{route}/{turn['id']}")
                    assert len(requests[name]) > previous, requests[name]
                    if args.compaction_archive and name in ("openai", "grok"):
                        assert compact["strategy"] == "native", compact
                        assert "compact-fixture" in json.dumps(requests[name][-1]), compact
                    else:
                        assert "HYA_COMPACTED_CONTEXT" in json.dumps(requests[name][-1]), compact
                    assert "proof of local tool execution" not in json.dumps(requests[name][-1]), compact
                    print(f"PASS {name}: authenticated chunked SSE, tool execution, and post-compaction turn",
                          flush=True)
                sdk_session = api(base, "/v2/sessions", {
                    "agent": "", "model": "claude_sdk/claude-opus-4-6",
                    "workdir": str(project), "projectId": project_id,
                })["session"]["id"]
                sdk_route = f"/v2/sessions/{sdk_session}/turns"
                sdk_turn = api(base, sdk_route, {"prompt": {"text": "Read alpha.txt and beta.txt."}})["turn"]
                wait_provider_turn(base, f"{sdk_route}/{sdk_turn['id']}")
                sdk_recorded = json.loads(sdk_verify.read_text())
                assert "alpha-sdk-proof" in sdk_recorded["toolu_sdk_a"], sdk_recorded
                assert "beta-sdk-proof" not in sdk_recorded["toolu_sdk_a"], sdk_recorded
                assert "beta-sdk-proof" in sdk_recorded["toolu_sdk_b"], sdk_recorded
                assert "alpha-sdk-proof" not in sdk_recorded["toolu_sdk_b"], sdk_recorded
                print("PASS claude-sdk: packaged SDK alias with concurrent same-name out-of-order tool calls",
                      flush=True)
                def chat_turn(prompt):
                    session = api(base, "/v2/sessions", {
                        "agent": "", "model": "chat/chat-model",
                        "workdir": str(project), "projectId": project_id,
                    })["session"]["id"]
                    route = f"/v2/sessions/{session}/turns"
                    turn = api(base, route, {"prompt": {"text": prompt}})["turn"]
                    return f"{route}/{turn['id']}"

                for prompt, state in [
                    ("Chat done fixture", "TURN_STATE_FINISHED"),
                    ("Chat malformed fixture", "TURN_STATE_FAILED"),
                ]:
                    wait_provider_turn(base, chat_turn(prompt), state)
                # EOF without [DONE] is an interrupted stream: the host retries the
                # round with backoff instead of finishing the turn.
                turn = chat_turn("Chat empty fixture")

                def empty_attempts():
                    return sum(body["messages"][-1]["content"] == "Chat empty fixture"
                               for body in list(requests.get("chat", [])))

                deadline = time.monotonic() + 30
                while empty_attempts() < 2 and time.monotonic() < deadline:
                    time.sleep(0.1)
                assert empty_attempts() >= 2, requests.get("chat")
                api(base, f"{turn}/cancel", {})
                wait_provider_turn(base, turn, "TURN_STATE_CANCELLED")
                print("PASS built-in Chat: DONE completes, malformed JSON fails, EOF without DONE is retried",
                      flush=True)


if __name__ == "__main__":
    main()
