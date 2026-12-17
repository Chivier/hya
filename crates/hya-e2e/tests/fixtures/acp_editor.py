"""Drive two real ACP stdio sessions against the Track P backend and FakeLlm."""
import asyncio
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import socketserver
import sys
import tempfile
import threading
import time
import urllib.request
from urllib.request import Request, urlopen


def mcp_result(req, name):
    """The result of one MCP request to a server whose single tool is `name`."""
    method = req["method"]
    if method == "initialize":
        return {"protocolVersion": req["params"]["protocolVersion"],
                "capabilities": {"tools": {}}, "serverInfo": {"name": name, "version": "1"}}
    if method == "tools/list":
        return {"tools": [{"name": name, "description": name,
                           "inputSchema": {"type": "object", "properties": {}}}]}
    if method == "tools/call":
        assert req["params"]["name"] == name
        if name == "stale":
            # Keep this turn live until the editor sees withdrawal and sends its late decision.
            deadline = time.monotonic() + 10
            while not Path("stale.release").exists():
                assert time.monotonic() < deadline, "stale interaction was not withdrawn"
                time.sleep(0.01)
        Path(name + ".called").touch()
        return {"content": [{"type": "text", "text": name}]}
    if method == "resources/list":
        return {"resources": []}
    raise ValueError(method)


def mcp_peer():
    name = os.environ["FIXTURE_TOOL"]
    Path(name + ".pid").write_text(str(os.getpid()))
    for line in sys.stdin:
        req = json.loads(line)
        if "id" in req:
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": mcp_result(req, name)}), flush=True)


class HttpPeer(BaseHTTPRequestHandler):
    """Streamable HTTP MCP server with tool `gamma` that requires a bearer token."""

    def do_POST(self):
        assert self.headers["Authorization"] == "Bearer editor-token", self.headers
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "id" not in req:
            self.send_response(202)
            self.end_headers()
            return
        body = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": mcp_result(req, "gamma")}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


def http_peer():
    """Serve `HttpPeer` on loopback; returns its URL."""
    class Server(ThreadingHTTPServer):
        # Skip `HTTPServer.server_bind`'s reverse DNS lookup.
        def server_bind(self):
            socketserver.TCPServer.server_bind(self)

    server = Server(("127.0.0.1", 0), HttpPeer)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{server.server_address[1]}/mcp"


class Editor:
    def __init__(self, proc):
        self.proc = proc
        self.seq = 0
        self.auth_updates = []
        self.initialize_result = {}
        self.capabilities = {}

    def send(self, **frame):
        self.proc.stdin.write((json.dumps(dict(jsonrpc="2.0", **frame)) + "\n").encode())

    def request(self, method, **params):
        self.seq += 1
        self.send(id=self.seq, method=method, params=params)
        return self.seq

    async def read(self):
        while True:
            line = await asyncio.wait_for(self.proc.stdout.readline(), 8)
            assert line, "unexpected ACP EOF"
            frame = json.loads(line)
            if os.environ.get("HYA_ACP_TEST_TRACE"):
                print("ACP", frame, file=sys.stderr, flush=True)
            if frame.get("method") != "auth/status_update":
                return frame
            self.auth_updates.append(frame["params"])

    async def response(self, ident, updates=None):
        """The response to `ident`, collecting the session updates before it."""
        while True:
            frame = await self.read()
            if frame.get("method") == "session/update":
                if updates is not None:
                    updates.append(frame["params"]["update"])
                continue
            assert frame.get("id") == ident, frame
            return frame

    async def new(self, cwd, peers, **params):
        req = self.request("session/new", cwd=str(cwd), mcpServers=peers, **params)
        frame = await self.response(req)
        if "result" in frame:
            await self.commands(frame["result"]["sessionId"])
        return frame

    async def result(self, method, **params):
        frame = await self.response(self.request(method, **params))
        assert "result" in frame, frame
        return frame["result"]

    async def listed(self, cwd, **params):
        sessions = (await self.result("session/list", cwd=str(cwd), **params))["sessions"]
        return {s["sessionId"]: s for s in sessions}

    async def commands(self, session):
        """The command list a session setup announces after its response."""
        frame = await self.read()
        assert frame["method"] == "session/update" and frame["params"]["sessionId"] == session, frame
        assert frame["params"]["update"]["sessionUpdate"] == "available_commands_update", frame
        return frame["params"]["update"]["availableCommands"]

    def prompt(self, session, text):
        return self.request("session/prompt", sessionId=session,
                            prompt=[{"type": "text", "text": text},
                                    {"type": "resource_link", "name": "fixture", "uri": "file:///fixture"},
                                    {"type": "text", "text": "after-link"}])

    async def turn(self, session, action, expected, other=None):
        req = self.prompt(session, action)
        statuses = {}
        chunks = []
        asked = False
        while True:
            frame = await self.read()
            if frame.get("method") == "session/request_permission":
                assert frame["params"]["sessionId"] == session
                call_id = frame["params"]["toolCall"]["toolCallId"]
                assert call_id in statuses, (frame, statuses)
                asked = True
                if action == "eof":
                    self.proc.stdin.close()
                    return
                if action == "cancel":
                    busy = self.prompt(session, "busy")
                    assert "busy" in (await self.response(busy))["error"]["message"].lower()
                    if other:
                        await other()
                    for _ in range(2):
                        self.send(method="session/cancel", params={"sessionId": session})
                else:
                    # Grouped asks offer scoped ids; answer with the first option of the same kind.
                    kind = "allow_once" if action == "allow" else "reject_once"
                    choice = next(o["optionId"] for o in frame["params"]["options"]
                                  if o["optionId"] == action or o["kind"] == kind)
                    self.send(id=frame["id"], result={"outcome": {"outcome": "selected", "optionId": choice}})
            elif frame.get("method") == "$/cancel_request":
                assert asked and action == "cancel", frame
                self.send(id=frame["params"]["requestId"], result={"outcome": {"outcome": "cancelled"}})
            elif frame.get("method") == "session/update":
                assert frame["params"]["sessionId"] == session
                update = frame["params"]["update"]
                if update["sessionUpdate"] == "agent_message_chunk":
                    chunks.append(update["content"]["text"])
                elif update["sessionUpdate"] in ("tool_call", "tool_call_update"):
                    statuses[update["toolCallId"]] = update.get("status")
            else:
                assert frame.get("id") == req, frame
                reason = {"cancel": "cancelled", "refuse": "refusal"}.get(action, "end_turn")
                assert "error" not in frame and frame.get("result", {}).get("stopReason") == reason, frame
                assert asked == (action in ("allow", "deny", "cancel", "outside roots")), (action, statuses)
                if expected:
                    assert "".join(chunks) == expected, chunks
                if action in ("allow", "deny", "read roots", "outside roots"):
                    status = "completed" if action in ("allow", "read roots") else "failed"
                    assert set(statuses.values()) == {status}, statuses
                if action in ("allow", "resume"):
                    # Each model call records 90 input and 20 output tokens (5 of
                    # them reasoning), plus 8 cache-read and 2 cache-write tokens.
                    # Count the tool continuation, but exclude other turns.
                    calls = 2 if action == "allow" else 1
                    usage = frame["result"]["usage"]
                    assert usage["inputTokens"] == 90 * calls, usage
                    assert usage["outputTokens"] == 20 * calls, usage
                    assert usage["thoughtTokens"] == 5 * calls, usage
                    assert usage["cachedReadTokens"] == 8 * calls, usage
                    assert usage["cachedWriteTokens"] == 2 * calls, usage
                    assert usage["totalTokens"] == 120 * calls, usage
                return


def peer(tool):
    return {"name": "peer", "command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp"],
            "env": [{"name": "FIXTURE_TOOL", "value": tool}]}


async def launch(binary, db, version=1, *flags, env=None, model=None, compaction=False,
                 client_capabilities=None):
    model_flags = ("--model", model) if model else ()
    proc = await asyncio.create_subprocess_exec(binary, "--db", db, *model_flags, "acp", *flags,
                                                stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                                                env=env, limit=1024 * 1024)
    editor = Editor(proc)
    client = dict(client_capabilities or {})
    if compaction:
        client["session"] = {**client.get("session", {}), "compaction": {}}
    req = editor.request("initialize", protocolVersion=version, clientCapabilities=client)
    result = (await editor.response(req))["result"]
    assert result["protocolVersion"] == 1
    editor.initialize_result = result
    capabilities = editor.capabilities = result["agentCapabilities"]
    assert "logout" not in capabilities.get("auth", {}), result
    if not (client_capabilities or {}).get("auth", {}).get("terminal"):
        assert result["authMethods"] == [], result
    assert capabilities["loadSession"] is True, result
    assert capabilities["promptCapabilities"] == {"image": True, "audio": False, "embeddedContext": True}, result
    assert capabilities["mcpCapabilities"] == {"http": True, "sse": True}, result
    for method in ("list", "delete", "resume", "close", "additionalDirectories"):
        assert capabilities["sessionCapabilities"][method] == {}, result
    if "--temp" not in flags:
        for method in ("title", "archive", "status", "options"):
            assert capabilities["sessionCapabilities"][method] == {}, result
        assert capabilities["auth"]["status"] == {}, result
    # A fork is an ordinary session: a temp-chat adapter offers none.
    assert ("fork" in capabilities["sessionCapabilities"]) == ("--temp" not in flags), result
    return editor


async def temp_chat(binary, db):
    """`hya acp --temp`, as an orchestrator's title generation uses it: a
    prompted session in a folder of no Project is neither listed nor kept."""
    d = await launch(binary, db, 1, "--temp")
    try:
        folder = Path(tempfile.mkdtemp(prefix="acp-temp-"))
        chat = (await d.new(folder, []))["result"]["sessionId"]
        updates = []
        done = await d.response(d.request("session/prompt", sessionId=chat,
                                          prompt=[{"type": "text", "text": "title please"}]), updates)
        assert done["result"]["stopReason"] == "end_turn", done
        assert "TITLE" in "".join(u["content"]["text"] for u in updates
                                  if u["sessionUpdate"] == "agent_message_chunk"), updates
        listed = (await d.response(d.request("session/list", cwd=str(folder))))["result"]["sessions"]
        assert listed == [], listed
        d.proc.stdin.close()
        assert await asyncio.wait_for(d.proc.wait(), 6) == 0
    finally:
        if d.proc.returncode is None:
            d.proc.kill()
            await d.proc.wait()


def option(result, ident):
    return next(o for o in result["configOptions"] if o["id"] == ident)


async def saved_session(editor, cwd, session):
    """Read without attaching; archive and restore the same saved history."""
    before = await editor.listed(cwd)
    assert (await editor.result("session/status", sessionId=session))["status"] == "saved"
    missing = await editor.response(editor.request("session/status", sessionId="missing"))
    assert missing["error"]["code"] == -32002, missing
    assert missing["error"]["data"]["sessionId"] == "missing", missing
    assert await editor.listed(cwd) == before
    assert before[session]["archived"] is False, before

    await editor.result("session/archive", sessionId=session)
    assert session not in await editor.listed(cwd)
    both = await editor.listed(cwd, archived="include")
    assert both.keys() == before.keys() and both[session]["archived"] is True, both
    archived = await editor.listed(cwd, archived="only")
    assert archived == {session: both[session]}, archived
    bad = await editor.response(editor.request("session/list", cwd=str(cwd), archived="unrecognized"))
    assert bad["error"]["code"] == -32602, bad

    await editor.result("session/unarchive", sessionId=session)
    assert (await editor.listed(cwd))[session]["archived"] is False
    assert session not in await editor.listed(cwd, archived="only")
    assert (await editor.result("session/status", sessionId=session))["status"] == "saved"


async def rename(editor, cwd, session):
    title = "Renamed by the editor"
    updates = []
    renamed = await editor.response(editor.request("session/set_title", sessionId=session, title=title), updates)
    assert renamed["result"]["title"] == title, renamed

    def matches(update):
        return update["sessionUpdate"] == "session_info_update" and update.get("title") == title

    while not any(map(matches, updates)):
        frame = await editor.read()
        assert frame["method"] == "session/update" and frame["params"]["sessionId"] == session, frame
        updates.append(frame["params"]["update"])
    assert (await editor.listed(cwd))[session]["title"] == title


async def reopen(binary, db, first):
    """List, load, reconfigure, resume, and delete sessions from a fresh editor
    that asks for ACP v2 first, as T3 Code does."""
    c = await launch(binary, db, version=2)
    try:
        cwd = Path.cwd()
        listed = (await c.response(c.request("session/list", cwd=str(cwd))))["result"]["sessions"]
        assert first in [s["sessionId"] for s in listed], listed
        assert all(s["cwd"] == str(cwd) for s in listed), listed
        await saved_session(c, cwd, first)
        saved_options = await c.result("session/options", cwd=str(cwd), sessionId=first)
        assert (await c.result("session/status", sessionId=first))["status"] == "saved"

        roots = [str(cwd.parent / "acp-extra")]
        assert (await c.listed(cwd))[first]["additionalDirectories"] == roots
        for method in ("session/load", "session/resume"):
            for args in ({"cwd": str(cwd / "second")},
                         {"cwd": str(cwd), "additionalDirectories": [str(cwd.parent / "acp-blocked")]},
                         {"cwd": str(cwd), "additionalDirectories": ["relative"]}):
                updates = []
                bad = await c.response(c.request(method, sessionId=first, mcpServers=[], **args), updates)
                assert bad["error"]["code"] == -32602 and not updates, (bad, updates)
                assert (await c.result("session/status", sessionId=first))["status"] == "saved"
                assert (await c.listed(cwd))[first]["additionalDirectories"] == roots

        replay = []
        loaded = await c.response(c.request("session/load", sessionId=first, cwd=str(cwd), mcpServers=[]), replay)
        loaded = loaded["result"]
        await c.commands(first)
        kinds = [u["sessionUpdate"] for u in replay]
        said = lambda kind: "".join(u["content"].get("text", "") for u in replay if u["sessionUpdate"] == kind)
        assert "allow" in said("user_message_chunk") and "RESUMED" in said("agent_message_chunk"), replay
        assert "tool_call" in kinds, kinds
        assert loaded["modes"]["currentModeId"] == "default", loaded
        assert option(loaded, "mode")["currentValue"] == "default", loaded
        assert (await c.result("session/status", sessionId=first))["status"] == "open"
        assert saved_options["configOptions"] == loaded["configOptions"], (saved_options, loaded)
        await rename(c, cwd, first)
        assert (await c.listed(cwd))[first].get("additionalDirectories", []) == []
        await c.turn(first, "outside roots", "OUTSIDE_ROOTS")

        updates = []
        await c.response(c.request("session/set_mode", sessionId=first, modeId="accept_edits"), updates)
        # Loading again attaches the editor's remote MCP server to the session.
        web = {"type": "http", "name": "web", "url": http_peer(),
               "headers": [{"name": "Authorization", "value": "Bearer editor-token"}]}
        await c.response(c.request("session/load", sessionId=first, cwd=str(cwd), mcpServers=[web]))
        await c.commands(first)
        req = c.request("session/prompt", sessionId=first, prompt=[{"type": "text", "text": "loaded"}])
        asked = False
        while True:
            frame = await c.read()
            if frame.get("method") == "session/update":
                updates.append(frame["params"]["update"])
            elif frame.get("method") == "session/request_permission":
                options = [o["optionId"] for o in frame["params"]["options"]]
                assert options == ["allow_step", "allow_turn", "allow_session", "allow_always",
                                   "deny_group"], frame
                asked = True
                c.send(id=frame["id"], result={"outcome": {"outcome": "selected", "optionId": "allow_always"}})
            else:
                assert frame.get("id") == req and frame["result"]["stopReason"] == "end_turn", frame
                break
        assert asked and (cwd / "gamma.called").exists()
        assert any(u["sessionUpdate"] == "config_option_update"
                   and option(u, "mode")["currentValue"] == "accept_edits" for u in updates), updates
        assert "LOADED" in "".join(u["content"]["text"] for u in updates
                                   if u["sessionUpdate"] == "agent_message_chunk"), updates
        model = option(loaded, "model")["currentValue"]
        set_model = await c.response(c.request("session/set_config_option", sessionId=first,
                                               configId="model", value=model))
        assert option(set_model["result"], "mode")["currentValue"] == "accept_edits", set_model
        bad = await c.response(c.request("session/set_config_option", sessionId=first,
                                         configId="mode", value="no-such-mode"))
        assert bad["error"]["code"] == -32602, bad

        resumed = await c.response(c.request("session/resume", sessionId=first, cwd=str(cwd), mcpServers=[],
                                             additionalDirectories=roots))
        assert resumed["result"]["modes"]["currentModeId"] == "accept_edits", resumed
        await c.commands(first)
        assert (await c.listed(cwd))[first]["additionalDirectories"] == roots
        missing = await c.response(c.request("session/load", sessionId="missing", cwd=str(cwd), mcpServers=[]))
        assert missing["error"]["code"] == -32002, missing

        # Fork, resume, and load apply `configOptions` like `session/new`; a request that fails changes nothing.
        plan = {"configId": "mode", "type": "select", "value": "plan"}
        forked = await c.response(c.request("session/fork", sessionId=first, cwd=str(cwd), mcpServers=[],
                                            configOptions=[plan]))
        fork = forked["result"]["sessionId"]
        assert fork != first and option(forked["result"], "mode")["currentValue"] == "plan", forked
        await c.commands(fork)
        await c.result("session/resume", sessionId=first, cwd=str(cwd), mcpServers=[], additionalDirectories=[])
        await c.commands(first)
        listed = await c.listed(cwd)
        assert listed[first].get("additionalDirectories", []) == [], listed
        assert listed[fork]["additionalDirectories"] == roots, listed
        # A fork with a rejected `cwd` creates no session.
        bad = await c.response(c.request("session/fork", sessionId=first, cwd=str(cwd / "missing"), mcpServers=[],
                                         configOptions=[plan]))
        assert bad["error"]["code"] == -32602 and set(await c.listed(cwd)) == set(listed), bad
        setup = dict(sessionId=fork, cwd=str(cwd), mcpServers=[], additionalDirectories=roots)
        broken = dict(peer("broken"), command="/missing/acp-fixture")
        for method, mode in (("session/resume", "accept_edits"), ("session/load", "default")):
            await c.result("session/close", sessionId=fork)
            before = option(await c.result("session/options", cwd=str(cwd), sessionId=fork), "mode")["currentValue"]
            entry = {**plan, "value": mode}
            # A duplicate option, a rejected root, a rejected `cwd`, or an MCP server that cannot start
            # changes neither the mode nor the roots.
            for code, args in ((-32602, {"configOptions": [entry, entry]}),
                               (-32602, {"additionalDirectories": ["relative"]}),
                               (-32602, {"additionalDirectories": [], "cwd": str(cwd / "second")}),
                               (-32012, {"additionalDirectories": [], "mcpServers": [broken]})):
                bad = await c.response(c.request(method, **{"configOptions": [entry], **setup, **args}))
                assert bad["error"]["code"] == code, (method, bad)
                assert (await c.result("session/status", sessionId=fork))["status"] == "saved"
                kept = await c.result("session/options", cwd=str(cwd), sessionId=fork)
                assert before != mode and option(kept, "mode")["currentValue"] == before, (method, code, kept)
                assert (await c.listed(cwd))[fork].get("additionalDirectories") == roots, (method, args)
            opened = await c.response(c.request(method, **setup, configOptions=[entry]))
            assert option(opened["result"], "mode")["currentValue"] == mode, (method, opened)
            await c.commands(fork)
        assert fork in await c.listed(cwd)
        assert "result" in await c.response(c.request("session/delete", sessionId=fork))

        doomed = (await c.new(cwd, []))["result"]["sessionId"]
        assert "result" in await c.response(c.request("session/delete", sessionId=doomed))
        # An orchestrator's probe: a session opened for its models and modes, then closed unused.
        prepared = await c.result("session/options", cwd=str(cwd))
        models = option(prepared, "model")
        model = "fake/alternate"
        assert model != models["currentValue"] and model in [m["value"] for m in models["options"]], models
        configured = (await c.new(cwd, [], configOptions=[
            {"configId": "mode", "type": "select", "value": "accept_edits"},
            {"configId": "model", "type": "select", "value": model},
        ]))["result"]
        probe = configured["sessionId"]
        assert option(configured, "mode")["currentValue"] == "accept_edits", configured
        assert option(configured, "model")["currentValue"] == model, configured
        assert "result" in await c.response(c.request("session/close", sessionId=probe))
        listed = (await c.response(c.request("session/list", cwd=str(cwd))))["result"]["sessions"]
        assert doomed not in [s["sessionId"] for s in listed], listed
        gone = await c.response(c.request("session/load", sessionId=doomed, cwd=str(cwd), mcpServers=[]))
        assert gone["error"]["code"] == -32002, gone
        assert probe not in [s["sessionId"] for s in listed], listed
        c.proc.stdin.close()
        assert await asyncio.wait_for(c.proc.wait(), 6) == 0
    finally:
        if c.proc.returncode is None:
            c.proc.kill()
            await c.proc.wait()


async def exited(pidfile):
    # Peers stop asynchronously after their session's turn settles; nothing
    # signals it, so poll with the same bound as the process waits below.
    pid = int(pidfile.read_text())
    deadline = asyncio.get_running_loop().time() + 6
    while asyncio.get_running_loop().time() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        await asyncio.sleep(0.01)
    raise AssertionError(f"MCP peer {pid} survived its session")


async def plan_updates(binary, db):
    for supported in (True, False):
        editor = await launch(binary, db, client_capabilities={"plan": {}} if supported else {})
        try:
            session = (await editor.new(Path.cwd(), []))["result"]["sessionId"]
            updates = []
            frame = await editor.response(editor.prompt(session, "write, update, and clear todos"), updates)
            assert frame["result"]["stopReason"] == "end_turn", frame
            assert "".join(u["content"]["text"] for u in updates
                           if u["sessionUpdate"] == "agent_message_chunk") == "PLAN_DONE", updates
            plans = [u for u in updates if u["sessionUpdate"].startswith("plan")]
            pending = {"content": "Check plans", "priority": "medium", "status": "pending"}
            completed = dict(pending, status="completed")
            if supported:
                assert [p["sessionUpdate"] for p in plans] == [
                    "plan_update", "plan_update", "plan_removed"], plans
                first, second, removed = plans
                plan_id = first["plan"]["planId"]
                assert plan_id and plan_id == second["plan"]["planId"] == removed["planId"], plans
                assert first["plan"]["type"] == second["plan"]["type"] == "items", plans
                assert [first["plan"]["entries"], second["plan"]["entries"]] == [
                    [pending], [completed]], plans
            else:
                assert plans == [{"sessionUpdate": "plan", "entries": entries}
                                 for entries in ([pending], [completed], [])], plans
            await editor.result("session/delete", sessionId=session)
        finally:
            assert editor.proc.stdin is not None
            editor.proc.stdin.close()
            assert await asyncio.wait_for(editor.proc.wait(), 6) == 0


async def auth_status(binary, base_url):
    """Use fresh XDG roots so no user's credentials can satisfy the probe."""
    cwd = Path.cwd()
    with tempfile.TemporaryDirectory(prefix="acp-auth-") as tmp:
        root = Path(tmp)
        env = dict(os.environ, HOME=str(root / "home"), XDG_CONFIG_HOME=str(root / "config"),
                   XDG_DATA_HOME=str(root / "data"), XDG_STATE_HOME=str(root / "state"),
                   XDG_CACHE_HOME=str(root / "cache"))
        cfg = root / "config" / "hya"
        cfg.mkdir(parents=True)
        (cfg / "config.toml").write_text('schema_version = 3\n')
        (cfg / "permissions.toml").write_text(
            f'schema_version = 1\n[projects.{json.dumps(str(cwd))}]\ntrust = "all"\n')

        async def hya(db, *args, data=None, succeeds=True):
            proc = await asyncio.create_subprocess_exec(
                binary, "--db", db, *args, env=env, stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
            out, err = await asyncio.wait_for(proc.communicate(data), 15)
            assert (proc.returncode == 0) == succeeds, (args, out, err)
            return out, err

        providers = ("acp_fixture", "other_fixture")
        (cfg / "models.toml").write_text('schema_version = 1\n' + ''.join(
            f'[providers.{provider}]\nkind = "openai-compatible"\n'
            f'base_url = {json.dumps(base_url)}\n[[providers.{provider}.models]]\nid = "model"\n'
            for provider in providers))
        db = root / "login.db"
        terminal = {"auth": {"terminal": True}}
        editor = await launch(binary, db, env=env, client_capabilities=terminal)
        try:
            methods = editor.initialize_result["authMethods"]
            assert len(methods) == len(providers), methods
            by_id = {method["id"]: method for method in methods}
            for provider in providers:
                method = by_id[f"login:{provider}"]
                assert method["type"] == "terminal", method
                assert method["name"] == f"Sign in to {provider}", method
                assert method["args"] == ["--login", provider], method
            for method_id in ("login:acp_fixture", "not-advertised"):
                rejected = await editor.response(editor.request("authenticate", methodId=method_id))
                assert rejected["error"]["code"] == -32602, rejected

            status = await editor.result("auth/status")
            assert status["state"] == "unauthenticated" and not status.get("accounts"), status
            args = by_id["login:acp_fixture"]["args"]
            out, err = await hya(db, "acp", *args, data=b"", succeeds=False)
            assert not out and b"no API key on stdin" in err, (out, err)
            # The flag that message names is accepted by `hya acp --login`.
            assert b"`--api-key-stdin`" in err, err
            out, err = await hya(db, "acp", *args, "--api-key-stdin", data=b"", succeeds=False)
            assert not out and b"empty API key on stdin" in err, (out, err)
            key = "acp-fixture-secret"
            out, _ = await hya(db, "--model", "acp_fixture/model", "acp", "--temp", *args,
                               data=(key + "\n").encode())
            assert b"Saved auth token for provider 'acp_fixture'" in out, out
            opened = (await editor.new(cwd, []))["result"]
            changed = await editor.result("auth/status")
            assert changed["state"] == "authenticated", changed
            assert [account["label"] for account in changed["accounts"]] == ["acp_fixture"], changed
            assert key not in json.dumps(changed["accounts"]), changed
            assert editor.auth_updates == [changed], editor.auth_updates
            await editor.result("session/close", sessionId=opened["sessionId"])
            # The running daemon has the new credential: only the other provider is offered.
            second = await launch(binary, db, env=env, client_capabilities=terminal)
            try:
                methods = second.initialize_result["authMethods"]
                assert [method["id"] for method in methods] == ["login:other_fixture"], methods
            finally:
                second.proc.stdin.close()
                assert await asyncio.wait_for(second.proc.wait(), 6) == 0
        finally:
            editor.proc.stdin.close()
            assert await asyncio.wait_for(editor.proc.wait(), 6) == 0
            await hya(db, "server", "stop")

        # Explicit offline selection needs no auth even with a saved account.
        offline_db = root / "offline.db"
        editor = await launch(binary, offline_db, env=env, model="hya/offline",
                              client_capabilities=terminal)
        try:
            methods = editor.initialize_result["authMethods"]
            assert [method["id"] for method in methods] == ["login:other_fixture"], methods
            status = await editor.result("auth/status")
            assert status["state"] == "not_required", status
            assert status["accounts"] == changed["accounts"], status
        finally:
            editor.proc.stdin.close()
            assert await asyncio.wait_for(editor.proc.wait(), 6) == 0
            await hya(offline_db, "server", "stop")


def progress_frames(url, session, ready):
    """The `active` values of one compaction, as a second stream client of `session` sees them."""
    frames = []
    with urllib.request.urlopen(f"{url}/v2/sessions/{session}/events/stream", timeout=8) as stream:
        ready.set()
        for line in stream:
            if line.startswith(b"data: ") and b"compactionProgress" in line:
                frames.append(json.loads(line[6:])["event"]["compactionProgress"].get("active", False))
                if len(frames) == 2:
                    break
    return frames


async def compaction_updates(binary):
    """Observe a real manual and automatic rewrite through ACP stdio."""
    started, release = threading.Event(), threading.Event()
    block = threading.Event()

    class Model(BaseHTTPRequestHandler):
        def do_POST(self):
            req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            summarizing = "Return only the requested handoff" in json.dumps(req["messages"])
            if summarizing and block.is_set():
                started.set()
                assert release.wait(12), "fixture did not unblock the model"
            text = "FIXTURE_HANDOFF" if summarizing else "FIXTURE_REPLY"
            chunk = json.dumps({"choices": [{"delta": {"role": "assistant", "content": text},
                                               "finish_reason": None}]})
            body = (f"data: {chunk}\n\n"
                    'data: {"choices":[{"delta":{},"finish_reason":"stop"}]}\n\n'
                    "data: [DONE]\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
            except BrokenPipeError:
                pass  # The cancelled rewrite closes its provider connection.

        def log_message(self, format, *args):
            pass

    with tempfile.TemporaryDirectory(prefix="acp-compaction-") as tmp, \
         ThreadingHTTPServer(("127.0.0.1", 0), Model) as model:
        threading.Thread(target=model.serve_forever, daemon=True).start()
        root = Path(tmp)
        env = dict(os.environ, HOME=str(root / "home"), XDG_CONFIG_HOME=str(root / "config"),
                   XDG_DATA_HOME=str(root / "data"), XDG_STATE_HOME=str(root / "state"),
                   XDG_CACHE_HOME=str(root / "cache"))
        cfg = root / "config" / "hya"
        cfg.mkdir(parents=True)
        cwd = Path.cwd()
        (cfg / "config.toml").write_text('schema_version = 3\ndefault_model = "fake/model"\n')
        (cfg / "permissions.toml").write_text(
            f'schema_version = 1\n[projects.{json.dumps(str(cwd))}]\ntrust = "all"\n')
        (cfg / "models.toml").write_text(
            'schema_version = 1\n[providers.fake]\nkind = "openai-compatible"\n'
            f'base_url = "http://127.0.0.1:{model.server_address[1]}/v1"\n'
            'api_key = "fixture"\n[[providers.fake.models]]\nid = "model"\n'
            'limit = { context = 32768 }\n')
        db = root / "compaction.db"
        editors = []
        long_prompt = "context pressure: " + "enough distinct words for the context " * 4300

        def updates_only(updates):
            return [u for u in updates if u["sessionUpdate"] == "compaction_update"]

        def prompt(editor, session, text):
            return editor.request("session/prompt", sessionId=session, prompt=[{"type": "text", "text": text}])

        async def turn(editor, session, text):
            updates = []
            result = await editor.response(prompt(editor, session, text), updates)
            assert result.get("result", {}).get("stopReason") == "end_turn", result
            return updates_only(updates)

        def lifecycle(updates, final):
            assert [u["status"] for u in updates] == ["in_progress", final], updates
            assert updates[0]["compactionId"] == updates[1]["compactionId"], updates
            if final == "completed":
                assert "FIXTURE_HANDOFF" in json.dumps(updates[1]["summary"]), updates

        async def seeded(editor):
            session = (await editor.new(cwd, []))["result"]["sessionId"]
            for text in ("first seed", "second seed"):
                assert not await turn(editor, session, text)
            return session

        async def cancel_mid_summarizer(editor, session, text):
            """Cancel `text` while its summarizer call runs; returns its compaction updates."""
            started.clear()
            release.clear()
            block.set()
            req = prompt(editor, session, text)
            updates = []
            while not updates:
                frame = await editor.read()
                assert frame.get("method") == "session/update", frame
                updates = updates_only([frame["params"]["update"]])
            assert updates[0]["status"] == "in_progress", updates
            assert await asyncio.to_thread(started.wait, 6), "summarizer never began"
            editor.send(method="session/cancel", params={"sessionId": session})
            cancelled = await editor.response(req, updates)
            assert cancelled.get("result", {}).get("stopReason") == "cancelled", cancelled
            release.set()
            block.clear()
            return updates_only(updates)

        try:
            a = await launch(binary, db, env=env, compaction=True)
            editors.append(a)
            manual = await seeded(a)
            live_manual = await turn(a, manual, "/compact")
            lifecycle(live_manual, "completed")
            await a.result("session/close", sessionId=manual)
            updates = []
            loaded = await a.response(a.request("session/load", sessionId=manual, cwd=str(cwd), mcpServers=[]), updates)
            assert "result" in loaded, loaded
            await a.commands(manual)
            replay = updates_only(updates)
            assert [u["status"] for u in replay] == ["completed"], replay
            assert replay[0]["compactionId"].startswith("msg_"), replay
            assert replay[0]["summary"] == live_manual[1]["summary"], (replay, live_manual)

            auto = await seeded(a)
            lifecycle(await turn(a, auto, long_prompt), "completed")
            fresh = (await a.new(cwd, []))["result"]["sessionId"]
            lifecycle(await turn(a, fresh, long_prompt), "cancelled")
            await a.result("session/close", sessionId=fresh)
            updates = []
            loaded = await a.response(a.request("session/load", sessionId=fresh, cwd=str(cwd), mcpServers=[]), updates)
            assert "result" in loaded, loaded
            await a.commands(fresh)
            assert not updates_only(updates), updates

            interrupted = await seeded(a)
            lifecycle(await cancel_mid_summarizer(a, interrupted, long_prompt), "cancelled")
            await a.result("session/close", sessionId=interrupted)
            updates = []
            loaded = await a.response(a.request("session/load", sessionId=interrupted, cwd=str(cwd),
                                                mcpServers=[]), updates)
            assert "result" in loaded, loaded
            await a.commands(interrupted)
            assert not updates_only(updates), updates

            # A manual compaction whose caller goes away still ends for other stream clients.
            aborted = await seeded(a)
            status = await asyncio.create_subprocess_exec(binary, "--db", db, "server", "status", env=env,
                                                          stdout=asyncio.subprocess.PIPE)
            url = re.search(r"http://[0-9.:]+", (await status.communicate())[0].decode()).group(0)
            ready = threading.Event()
            watcher = asyncio.create_task(asyncio.to_thread(progress_frames, url, aborted, ready))
            assert await asyncio.to_thread(ready.wait, 6), "second stream client never connected"
            lifecycle(await cancel_mid_summarizer(a, aborted, "/compact"), "cancelled")
            assert await asyncio.wait_for(watcher, 8) == [True, False]
            await a.result("session/close", sessionId=manual)

            b = await launch(binary, db, env=env)
            editors.append(b)
            silent = await seeded(b)
            assert not await turn(b, silent, "/compact")
            silent_auto = await seeded(b)
            assert not await turn(b, silent_auto, long_prompt)
            updates = []
            loaded = await b.response(b.request("session/load", sessionId=manual, cwd=str(cwd),
                                                mcpServers=[]), updates)
            assert "result" in loaded, loaded
            await b.commands(manual)
            assert not updates_only(updates), updates
        finally:
            release.set()
            for editor in editors:
                if editor.proc.returncode is None:
                    editor.proc.stdin.close()
                    assert await asyncio.wait_for(editor.proc.wait(), 6) == 0
            stop = await asyncio.create_subprocess_exec(binary, "--db", db, "server", "stop", env=env)
            await asyncio.wait_for(stop.wait(), 6)
            model.shutdown()




async def stale_decision(binary, db, session):
    """Resolve a live editor request through the TUI's interaction API instead."""
    def tui(path, body=None):
        request = Request(os.environ["HYA_ACP_FIXTURE_BACKEND"] + path,
                          data=json.dumps(body).encode() if body is not None else None,
                          headers={"Content-Type": "application/json"})
        with urlopen(request, timeout=5) as response:
            return json.load(response)

    editor = await launch(binary, db)
    cwd = Path.cwd()
    try:
        await editor.result("session/resume", sessionId=session, cwd=str(cwd), mcpServers=[peer("stale")])
        await editor.commands(session)
        prompt_id = editor.prompt(session, "stale permission")
        asked = None
        reject = None
        withdrawn = False
        statuses = {}
        chunks = []
        while True:
            frame = await editor.read()
            method = frame.get("method")
            if method == "session/request_permission":
                assert asked is None and frame["params"]["sessionId"] == session, frame
                asked = frame["id"]
                calls = await asyncio.to_thread(tui, f"/v2/interactions?session={session}")
                interaction, = calls["interactions"]
                assert interaction["session"] == session, interaction
                if interaction.get("group"):
                    response = {"permissionGroup": {"decision": "PERMISSION_GROUP_DECISION_ALLOW",
                                                    "scope": "APPROVAL_SCOPE_STEP"}}
                else:
                    response = {"permission": {"allowed": True, "persist": False}}
                result = await asyncio.to_thread(tui, f"/v2/interactions/{interaction['id']}/respond", response)
                assert result["applied"] is True, result
                reject = next(o["optionId"] for o in frame["params"]["options"] if o["kind"] == "reject_once")
            elif method == "$/cancel_request":
                assert asked is not None and not withdrawn and frame["params"]["requestId"] == asked, frame
                withdrawn = True
                editor.send(id=asked, result={"outcome": {"outcome": "selected", "optionId": reject}})
                await editor.proc.stdin.drain()
                (cwd / "stale.release").touch()
            elif method == "session/update":
                update = frame["params"]["update"]
                if update["sessionUpdate"] in ("tool_call", "tool_call_update") and "status" in update:
                    statuses[update["toolCallId"]] = update["status"]
                elif update["sessionUpdate"] == "agent_message_chunk":
                    chunks.append(update["content"]["text"])
            else:
                assert frame.get("id") == prompt_id and frame["result"]["stopReason"] == "end_turn", frame
                assert withdrawn and (cwd / "stale.called").exists(), frame
                assert set(statuses.values()) == {"completed"}, statuses
                assert "".join(chunks) == "STALE_DECISION", chunks
                break
    finally:
        if editor.proc.returncode is None:
            editor.proc.stdin.close()
            assert await asyncio.wait_for(editor.proc.wait(), 6) == 0


async def delete_during_approval(editor, cwd):
    session = (await editor.new(cwd, []))["result"]["sessionId"]
    prompt = editor.prompt(session, "delete while waiting for approval")
    pending = set()
    while len(pending) < 2:
        frame = await editor.read()
        if frame.get("method") == "session/update":
            continue
        assert frame.get("method") == "session/request_permission", frame
        assert frame["params"]["sessionId"] == session, frame
        pending.add(frame["id"])

    delete = editor.request("session/delete", sessionId=session)
    replies = {}
    while len(replies) < 2:
        frame = await editor.read()
        if frame.get("method") == "$/cancel_request":
            pending.remove(frame["params"]["requestId"])
        elif frame.get("method") != "session/update":
            assert frame.get("id") in (prompt, delete), frame
            replies[frame["id"]] = frame
    assert replies[delete].get("result") == {}, replies
    assert replies[prompt].get("result", {}).get("stopReason") == "cancelled", replies
    assert not pending, pending
    with urlopen(os.environ["HYA_ACP_FIXTURE_BACKEND"] + "/v2/interactions", timeout=5) as response:
        assert not json.load(response).get("interactions")


async def shared_turn(binary, db):
    """One editor observes from the start, another joins during approval."""
    a, b, c = await asyncio.gather(*(launch(binary, db) for _ in range(3)))
    try:
        session = (await a.new(Path.cwd(), []))["result"]["sessionId"]
        params = dict(sessionId=session, cwd=str(Path.cwd()), mcpServers=[])
        await b.result("session/load", **params)
        await b.commands(session)
        prompt = a.prompt(session, "from A")
        while True:
            frame = await a.read()
            if frame.get("method") != "session/update":
                break
        assert frame["method"] == "session/request_permission", frame
        call = frame["params"]["toolCall"]["toolCallId"]
        replay = []
        loaded = await c.response(c.request("session/load", **params), replay)
        assert "result" in loaded, loaded
        await c.commands(session)
        assert any(u["sessionUpdate"] == "tool_call" and u["toolCallId"] == call
                   and u["status"] == "in_progress" for u in replay), replay
        # A loaded editor must not wait forever or take over A's approval.
        busy = await c.response(c.prompt(session, "competing prompt"), replay)
        assert busy["error"]["code"] == -32010 and "retry" in busy["error"]["message"], busy
        choice = next(o["optionId"] for o in frame["params"]["options"] if o["kind"] == "allow_once")
        a.send(id=frame["id"], result={"outcome": {"outcome": "selected", "optionId": choice}})
        assert (await a.response(prompt))["result"]["stopReason"] == "end_turn"

        # C must see the completion even if it never submits another prompt.
        while True:
            frame = await c.read()
            assert frame.get("method") == "session/update", frame
            update = frame["params"]["update"]
            replay.append(update)
            if update.get("toolCallId") == call and update.get("status") == "completed":
                break

        for editor, updates, expected in ((b, [], "A_TURN1_TEXTB_TEXT"), (c, replay, "A_TURN1_TEXTB_TEXTC_TEXT")):
            result = await editor.response(editor.prompt(session, "continue"), updates)
            assert result["result"]["stopReason"] == "end_turn", result
            tools = [u for u in updates if u.get("toolCallId") == call]
            assert [u["sessionUpdate"] for u in tools].count("tool_call") == 1, tools
            assert tools[-1]["sessionUpdate"] == "tool_call_update" and tools[-1]["status"] == "completed", tools
            replies = "".join(u["content"]["text"] for u in updates if u["sessionUpdate"] == "agent_message_chunk")
            assert replies == expected, replies
            prompts = [u["content"]["text"] for u in updates if u["sessionUpdate"] == "user_message_chunk"]
            assert sum("from A" in text for text in prompts) == 1, prompts
    finally:
        for editor in (a, b, c):
            editor.proc.stdin.close()
            await asyncio.wait_for(editor.proc.wait(), 6)


async def editor_main(binary, db, base_url):
    await auth_status(binary, base_url)
    a = await launch(binary, db)
    b = await launch(binary, db)
    try:
        cwd = Path.cwd()
        other_dir = cwd / "second"
        other_dir.mkdir()
        assert "error" in await a.new(Path("relative"), [])
        assert "error" in await a.new(cwd, [dict(peer("unused"), name="bad__namespace")])
        invalid = dict(peer("invalid"), name="bad", command="/missing/acp-fixture")
        failed = await a.new(cwd, [peer("partial"), invalid])
        assert failed["error"]["code"] == -32012, failed
        assert failed["error"]["message"].startswith("MCP server `bad` failed during "), failed
        before = await a.listed(cwd)
        preview = await a.result("session/options", cwd=str(cwd))
        assert await a.listed(cwd) == before
        extra = cwd.parent / "acp-extra"
        for root in ("relative", str(extra / ".." / extra.name), str(extra / "missing"),
                     str(extra / "root.txt"), str(cwd.parent / "acp-blocked")):
            bad = await a.new(cwd, [], additionalDirectories=[str(extra), root])
            assert bad["error"]["code"] == -32602, bad
        opened = await a.result("session/new", cwd=str(cwd), mcpServers=[peer("alpha")],
                                additionalDirectories=[str(extra)])
        assert preview["configOptions"] == opened["configOptions"], (preview, opened)
        first = opened["sessionId"]
        names = {cmd["name"] for cmd in await a.commands(first)}
        assert "compact" in names and names.isdisjoint({"help", "model", "clear", "sessions"}), names
        for text in ("/help", "/model fake/alternate", "/clear", "/sessions"):
            req = a.request("session/prompt", sessionId=first, prompt=[{"type": "text", "text": text}])
            rejected = await a.response(req)
            assert rejected["error"]["code"] == -32602, rejected
        second = (await a.new(other_dir, [peer("beta")]))["result"]["sessionId"]
        survivor = (await b.new(cwd, []))["result"]["sessionId"]
        assert "error" in await b.response(b.prompt(first, "foreign session"))
        await a.turn(first, "allow", "ALLOWED")
        await a.turn(second, "deny", "DENIED")
        assert (cwd / "alpha.called").exists() and not (other_dir / "beta.called").exists()
        await a.turn(first, "cancel", None, other=lambda: a.turn(second, "parallel", "PARALLEL"))
        assert "result" in await a.response(a.request("session/close", sessionId=second))
        await exited(other_dir / "beta.pid")
        assert "error" in await a.response(a.prompt(second, "closed"))
        await a.turn(first, "resume", "RESUMED")
        await a.turn(first, "read roots", "READ_ROOTS")
        await a.turn(first, "eof", None)
        assert await asyncio.wait_for(a.proc.wait(), 6) == 0
        await b.turn(survivor, "survive", "SURVIVED")
        await b.turn(survivor, "refuse", "I can’t answer that.")
        await delete_during_approval(b, cwd)
        req = b.prompt(survivor, "credential error")
        while True:
            frame = await b.read()
            if frame.get("id") == req:
                assert frame["error"]["code"] == -32000, frame
                assert "hya auth login" in frame["error"]["data"]["hint"]
                break
            assert frame.get("method") == "session/update", frame
        b.proc.stdin.close()
        assert await asyncio.wait_for(b.proc.wait(), 6) == 0
        for pidfile in [cwd / "partial.pid", cwd / "alpha.pid"]:
            await exited(pidfile)
        await reopen(binary, db, first)
        await temp_chat(binary, db)
        await plan_updates(binary, db)
        await stale_decision(binary, db, first)
        await compaction_updates(binary)
    finally:
        for editor in (a, b):
            if editor.proc.returncode is None:
                editor.proc.kill()
                await editor.proc.wait()


async def usage_cost(binary, db, parent):
    """A priced parent reports both calls; an unpriced session omits cost."""
    from math import isclose

    editor = await launch(binary, db)
    try:
        cwd = Path.cwd()
        resumed = await editor.response(editor.request("session/resume", sessionId=parent,
                                                       cwd=str(cwd), mcpServers=[]))
        assert "result" in resumed, resumed
        await editor.commands(parent)
        unknown = (await editor.new(cwd, []))["result"]["sessionId"]
        for session, marker in ((parent, "PRICED"), (unknown, "UNKNOWN")):
            updates = []
            done = await editor.response(editor.prompt(session, marker), updates)
            assert done["result"]["stopReason"] == "end_turn", done
            assert marker == "".join(u["content"]["text"] for u in updates
                                     if u["sessionUpdate"] == "agent_message_chunk"), updates
            usage = [u for u in updates if u["sessionUpdate"] == "usage_update"]
            assert usage and usage[-1]["used"] == 240 and usage[-1]["size"] == 8192, updates
            if session == parent:
                cost = usage[-1]["cost"]
                # 300 input and 60 output tokens including the child, at $2/$5 per million.
                assert cost["currency"] == "USD" and isclose(cost["amount"], 0.0009), cost
            else:
                assert all("cost" not in u for u in usage), usage
        editor.proc.stdin.close()
        assert await asyncio.wait_for(editor.proc.wait(), 6) == 0
    finally:
        if editor.proc.returncode is None:
            editor.proc.kill()
            await editor.proc.wait()


def stored_sessions(daemon):
    """IDs of the daemon's sessions, including the unused ones that `session/list` hides."""
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(f"{daemon}/v2/sessions?page.limit=500&includeArchived=true") as response:
        return {s["id"] for s in json.load(response).get("sessions", [])}


async def system_prompts(binary, db, daemon):
    """Drive the ACP lifecycle; Rust checks what the fake model actually received."""
    cwd = Path.cwd()

    def append(*texts):
        return {"mode": "append", "content": [{"type": "text", "text": text} for text in texts]}

    original = append("ACP fixture first instruction.", "ACP fixture second instruction.")
    replacement = append("ACP fixture replacement instruction.")
    invalid = [dict(original, mode="override"), append(),
               {"mode": "append", "content": [{"type": "image", "mimeType": "image/png", "data": "AA=="}]},
               append("x" * (64 * 1024 + 1))]
    editor = await launch(binary, db)
    try:
        assert editor.capabilities["sessionCapabilities"]["systemPrompt"] == {}
        before = stored_sessions(daemon)
        for prompt in invalid:
            failed = await editor.new(cwd, [], systemPrompt=prompt)
            assert failed["error"]["code"] == -32602, failed
            assert stored_sessions(daemon) == before, failed
        opened = await editor.new(cwd, [], systemPrompt=original)
        session = opened["result"]["sessionId"]
        # The same query sees a session that `session/new` creates.
        assert stored_sessions(daemon) == before | {session}
        await editor.turn(session, "new instructions", "ACP_OK")
        await editor.result("session/close", sessionId=session)

        params = dict(sessionId=session, cwd=str(cwd), mcpServers=[])
        unstartable = dict(params, mcpServers=[dict(peer("unused"), command="/missing/acp-fixture")])
        accept = {"configId": "mode", "type": "select", "value": "accept_edits"}

        async def mode():
            options = await editor.result("session/options", cwd=str(cwd), sessionId=session)
            return option(options, "mode")["currentValue"]

        stored = await mode()
        assert stored != accept["value"]
        for method in ("session/load", "session/resume"):
            # A request with one invalid part applies neither its prompt nor its `configOptions`.
            rejected = [dict(systemPrompt=prompt, configOptions=[accept]) for prompt in invalid]
            rejected.append(dict(systemPrompt=replacement, configOptions=[accept, accept]))
            for parts in rejected:
                failed = await editor.response(editor.request(method, **params, **parts))
                assert failed["error"]["code"] == -32602, failed
                assert (await editor.result("session/status", sessionId=session))["status"] == "saved"
                assert await mode() == stored, failed
            # A setup that fails keeps the stored mode and instructions: the next turn still gets the original.
            parts = dict(systemPrompt=replacement, configOptions=[accept])
            failed = await editor.response(editor.request(method, **unstartable, **parts))
            assert failed["error"]["code"] == -32012, failed
            assert (await editor.result("session/status", sessionId=session))["status"] == "saved"
            assert await mode() == stored, failed
        await editor.result("session/load", **params)
        await editor.commands(session)
        await editor.turn(session, "load retained instructions", "ACP_OK")
        loaded = await editor.result("session/load", **params, systemPrompt=replacement, configOptions=[accept])
        assert option(loaded, "mode")["currentValue"] == accept["value"], loaded
        await editor.commands(session)
        await editor.turn(session, "load replacement instructions", "ACP_OK")
        await editor.result("session/resume", **params, systemPrompt=replacement)
        await editor.commands(session)
        await editor.turn(session, "resume same instructions", "ACP_OK")
        fork = (await editor.result("session/fork", **params))["sessionId"]
        await editor.commands(fork)
        await editor.turn(fork, "fork inherited instructions", "ACP_OK")
        editor.proc.stdin.close()
        assert await asyncio.wait_for(editor.proc.wait(), 6) == 0
    finally:
        if editor.proc.returncode is None:
            editor.proc.kill()
            await editor.proc.wait()


if __name__ == "__main__":
    if sys.argv[1] == "--mcp":
        mcp_peer()
    elif sys.argv[1] == "--shared-turn":
        asyncio.run(shared_turn(*sys.argv[2:]))
    elif sys.argv[1] == "--usage":
        asyncio.run(usage_cost(*sys.argv[2:]))
    elif sys.argv[1] == "--compaction":
        asyncio.run(compaction_updates(sys.argv[2]))
    elif sys.argv[1] == "--system-prompts":
        asyncio.run(system_prompts(*sys.argv[2:]))
    else:
        asyncio.run(editor_main(*sys.argv[1:]))
