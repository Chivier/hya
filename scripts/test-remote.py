#!/usr/bin/env python3
"""Black-box paired access tests. Credentials never enter argv or test output."""
import argparse
import base64
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import urllib.parse


def address():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return "127.0.0.1:%d" % sock.getsockname()[1]


class Api:
    def __init__(self, url, token=None):
        self.url = url
        self.headers = {"content-type": "application/json"}
        if token:
            self.headers["x-hya-bridge-token"] = token
        self.client = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def request(self, path, data=None, *, method=None, status=200, headers=None, stream=False):
        req = urllib.request.Request(
            self.url + "/v2/" + path,
            headers={**self.headers, **(headers or {})},
            data=None if data is None else json.dumps(data).encode(),
            method=method,
        )
        try:
            resp = self.client.open(req, timeout=20)
        except urllib.error.HTTPError as err:
            resp = err
        if resp.code != status:
            raise AssertionError((method, path, resp.code, status, resp.read(300)))
        if stream:
            return resp
        with resp:
            return json.loads(resp.read() or b"{}")


class Suite:
    def __init__(self, args, tmp):
        self.args = args
        self.home = Path(tmp)
        self.work = self.home / "work"
        self.work.mkdir()
        self.procs = []
        self.bind = address()
        self.local = Api("http://" + self.bind)

    def start(self, who, *cmd):
        root = self.home / who
        root.mkdir(exist_ok=True)
        env = {"HOME": str(root), "PATH": "/usr/bin:/bin"}
        for folder in ("state", "config", "cache", "data"):
            env["XDG_%s_HOME" % folder.upper()] = str(root / folder)
        proc = subprocess.Popen(
            [self.args.binary, *cmd], cwd=root, env=env, text=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        self.procs.append(proc)
        return proc

    def cli(self, who, *cmd, secret=None, fail=False):
        proc = self.start(who, "remote", "--json", *cmd)
        out, err = proc.communicate(secret, timeout=45)
        if fail:
            assert proc.returncode != 0, cmd
            return None
        if proc.returncode:
            raise AssertionError((cmd, proc.returncode, err[-500:]))
        return json.loads(out or "{}")

    def host(self, *cmd, **kwargs):
        return self.cli("host", *cmd, **kwargs)

    @staticmethod
    def stop(proc):
        if proc.poll() is None:
            proc.terminate()
        try:
            proc.wait(6)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

    def daemon(self):
        self.server = self.start("host", "server", "run", "--bind", self.bind, "--bare")
        for _ in range(180):
            if self.server.poll() is not None:
                raise AssertionError(self.server.stderr.read()[-500:])
            try:
                if self.local.request("health"):
                    return
            except OSError:
                pass
            time.sleep(0.1)
        raise AssertionError("server startup timed out")

    def bridge(self, who):
        proc = self.start(who, "remote", "bridge", "workstation", "--json", "--exit-with-stdin")
        assert select.select([proc.stdout], [], [], 40)[0], "bridge startup timeout"
        line = proc.stdout.readline()
        if not line:
            raise AssertionError(proc.stderr.read()[-500:])
        meta = json.loads(line)
        return Api(meta["url"], meta["token"])

    def pty_check(self, guest, id):
        meta = guest.request(f"pty/{id}/connect-token", {})
        parts = urllib.parse.urlparse(guest.url)
        key = base64.b64encode(os.urandom(16)).decode()
        token = guest.headers["x-hya-bridge-token"]
        headers = [
            f"GET {meta['url']} HTTP/1.1", f"Host: {parts.netloc}",
            "Upgrade: websocket", "Connection: Upgrade", "Sec-WebSocket-Version: 13",
            f"Sec-WebSocket-Key: {key}", f"x-hya-bridge-token: {token}", "", "",
        ]
        with socket.create_connection((parts.hostname, parts.port), timeout=18) as sock:
            sock.sendall("\r\n".join(headers).encode())
            with sock.makefile("rb") as fp:
                line = fp.readline()
                assert b" 101 " in line, line
                while True:
                    line = fp.readline()
                    assert line
                    if line == b"\r\n":
                        break
                mask = os.urandom(4)
                # Split the marker so echoed input cannot satisfy the output check.
                data = b"printf 'PTY-%s\\n' OK\n"
                sock.sendall(bytes([130, 128 + len(data)]) + mask +
                             bytes(c ^ mask[i % 4] for i, c in enumerate(data)))
                result = b""
                for _ in range(10):
                    kind, length = fp.read(2)
                    assert kind & 15 == 1
                    if length in (126, 127):
                        length = int.from_bytes(fp.read(2 if length == 126 else 8), "big")
                    assert length < 1 << 20
                    result += base64.b64decode(json.loads(fp.read(length)).get("output", ""))
                    if b"PTY-OK" in result:
                        break
                assert b"PTY-OK" in result
        guest.request(f"pty/{id}/connect", status=403)

    def capability_matrix(self, sid):
        local = self.local
        (self.work / "shared.txt").write_text("VISIBLE-WORKSPACE\n")
        outside = self.home / "private"
        outside.write_text("PRIVATE-HOST")
        (self.work / "link").symlink_to(outside)
        local_pty = local.request("pty", {"cwd": str(self.work)})["id"]
        for shell in [False, True]:
            for bash in [False, True]:
                label = f"matrix-{int(shell)}-{int(bash)}"
                flags = (["--allow-shell"] if shell else []) + (["--allow-bash"] if bash else [])
                inv = self.host("share", "--session", sid, *flags)
                result = self.cli(label, "join", secret=inv["offer"])
                guest = self.bridge(label)
                pty = guest.request("pty", {"session": sid}, status=200 if shell else 403)
                if shell:
                    guest.request(f"pty/{local_pty}", status=404)
                    guest.request("pty", {"session": sid, "cwd": str(self.home)}, status=403)
                    self.pty_check(guest, pty["id"])
                command = f"cat shared.txt; if cat link '{outside}' 2>/dev/null; then echo WRONG; else echo SANDBOXED; fi"
                turn = guest.request(f"sessions/{sid}/turns", {"shell": {"command": command}}, status=200 if bash else 403)
                if bash:
                    assert turn["turn"]["state"] == "TURN_STATE_FINISHED", turn
                    messages = json.dumps(local.request(f"sessions/{sid}/messages?tail=2"))
                    assert "VISIBLE-WORKSPACE" in messages and "SANDBOXED" in messages and "PRIVATE-HOST" not in messages, messages[-650:]
                self.host("revoke-grant", result["grantId"])
                guest.request("health", status=503)
                if shell:
                    for _ in range(60):
                        try:
                            local.request(f"pty/{pty['id']}/connect-token", {}, status=404)
                            break
                        except AssertionError:
                            time.sleep(0.05)
                    else:
                        raise AssertionError("revoked terminal still running")
                print("verified", label, flush=True)
        local.request(f"pty/{local_pty}", method="DELETE")


    def visitor(self):
        local = self.local
        project = local.request("projects", {"name": "Shared", "roots": [str(self.work)]})
        create = lambda title: local.request("sessions", {"projectId": project["id"], "title": title})["session"]["id"]
        sid = create("Shared discussion")
        hidden = create("PRIVATE-SIBLING")
        other = self.home / "other-project"
        other.mkdir()
        outside = local.request("sessions", {"workdir": str(other), "title": "PRIVATE-OUTSIDE"})["session"]["id"]
        grant = self.host("share", "--session", sid)
        self.cli("guest", "join", secret=grant["offer"])
        guest = self.bridge("guest")
        assert guest.request("remote/me")["scope"]["sessionId"] == sid
        for path in ["remote/devices", "remote/status", "config", "settings", "providers", "relay/link"]:
            guest.request(path, status=403)
        guest.request("sessions/" + hidden, status=404)
        guest.request("sessions/" + outside + "/messages", status=404)
        path = "sessions/" + sid
        guest.request(path + "/events?includeRaw=true", status=403)
        guest.request(path + "/events/stream?includeDescendants=true", status=403)
        guest.request(path, {"permissionMode": "bypass"}, method="PATCH", status=403)
        guest.request(path + "/turns", {"shell": {"command": "echo denied"}}, status=403)
        guest.request("pty", {}, status=403)
        assert not guest.request("interactions?session=" + sid).get("interactions")
        guest.request("interactions?session=" + hidden, status=404)
        guest.request("interactions/missing/respond", {"permission": {"allowed": True}}, status=403)
        guest.request("interactions/missing/respond", {"question": {"answer": "yes"}}, status=404)
        guest.request("sessions", {"projectId": project["id"]}, status=403)
        assert [s["id"] for s in guest.request("sessions?page.limit=1")["sessions"]] == [sid]
        hydrate = guest.request("tui-hydrate", {"remote": True})
        assert hydrate["remoteVisitor"] and hydrate["initialSession"]["id"] == sid
        assert "PRIVATE-" not in json.dumps(hydrate) and "config" not in hydrate["bootstrap"]
        with guest.request("events/stream", stream=True) as stream:
            local.request("sessions/" + hidden, {"title": "PRIVATE-UPDATE"}, method="PATCH")
            guest.request(path, {"title": "Visible update"}, method="PATCH")
            for _ in range(20):
                line = stream.readline()
                assert line and b"PRIVATE-" not in line
                if b"Visible update" in line:
                    break
            else:
                raise AssertionError("missing scoped event")
        admitted = guest.request(path + "/turns", {"prompt": {"text": "Continue the shared discussion"}})["turn"]
        done = guest.request(f"{path}/turns/{admitted['id']}/wait", {"timeoutMs": "10000"})
        assert done["state"] == "TURN_STATE_FINISHED", done
        history = guest.request(path + "/messages")["messages"]
        assert len(history) >= 2 and "Continue the shared discussion" in json.dumps(history)
        fork = guest.request(path + "/fork", {})["session"]["id"]
        local.request(path + "/fork", {})
        assert {r["id"] for r in guest.request("sessions")["sessions"]} == {sid, fork}
        guest.request("sessions/" + fork + "/messages")
        principal = guest.request("remote/me")
        change = ("update", principal["id"], "--revision", principal["revision"])
        revised = self.host(*change, "--allow-bash", "true", "--expires", "5m")
        assert revised["revision"] == "2" and revised["allowBash"] and revised["expiresAt"]
        self.host(*change, "--allow-shell", "true", fail=True)
        for _ in range(100):
            if int(self.host("status").get("connectedRooms", 0)) >= 1:
                break
            time.sleep(0.1)
        new = self.bridge("guest")
        assert new.request("remote/me")["revision"] == "2"
        new.request("sessions/" + fork)
        new.request("remote/grants/" + principal["id"], method="DELETE")
        self.cli("guest", "--on", "workstation", "me", fail=True)
        print("session scope, scoped SSE, private fork, grant revision and self-revocation verified", flush=True)
        team = self.host("share", "--project", project["id"])
        self.cli("team", "join", secret=team["offer"])
        guest = self.bridge("team")
        new = guest.request("sessions", {"title":"Project discussion"})["session"]
        assert new["projectId"] == project["id"]
        future = create("New project session")
        guest.request("sessions/" + future)
        guest.request("sessions/" + outside, status=404)
        assert "PRIVATE-OUTSIDE" not in json.dumps(guest.request("sessions"))
        guest.request("sessions", {"additionalRoots": [str(other)]}, status=403)
        guest.request("projects/" + project["id"], {"name": "denied"}, method="PATCH", status=403)
        print("project scope, future sessions and root/config restrictions verified", flush=True)
        if self.args.sandbox:
            self.capability_matrix(sid)
        self.host("revoke-all", "--confirm")

    def grant_lifecycle(self, endpoint):
        # Exercise independent concurrent client profiles, not multiple
        # requests from the same device. Exactly one can finish enrollment.
        invite = self.host("pair")
        clients = [self.start(f"race{i}", "remote", "--json", "join", "-") for i in range(3)]
        for proc in clients:
            proc.stdin.write(invite["offer"] + "\n")
            proc.stdin.flush()
        for proc in clients:
            proc.communicate(timeout=45)
        assert sum(proc.returncode == 0 for proc in clients) == 1
        grants = self.host("devices")["grants"]
        assert len(grants) == 1 and self.host("status")["devices"] == 1
        self.host("revoke", grants[0]["deviceId"])

        # Use a second local endpoint to exercise the provider change guard.
        sid = self.local.request("sessions", {"title": "Expiry", "workdir": str(self.work)})["session"]["id"]
        offer = self.host("share", "--session", sid)
        self.cli("temporary", "join", secret=offer["offer"])
        grant = self.cli("temporary", "--on", "workstation", "me")
        other = address()
        self.start("alternate", "relay", "proxy", "--bind", other)
        change = ("enable", "--url", "http://" + other)
        self.host(*change, fail=True)
        updated = self.host("update", grant["id"], "--revision", grant["revision"], "--expires", "3")
        deadline = int(updated["expiresAt"]) + 5
        state = self.host("status")
        while (state.get("connectedRooms") or state.get("devices")) and time.time() < deadline:
            time.sleep(0.1)
            state = self.host("status")
        assert not self.host("devices").get("grants")
        assert not state.get("devices") and not state.get("connectedRooms")
        self.cli("temporary", "--on", "workstation", "me", fail=True)
        assert self.host(*change)["endpoint"] == "http://" + other
        assert self.enable(endpoint)["enabled"]
        print("one concurrent claim, active provider guard, expiry cleanup and provider change verified", flush=True)

    def enable(self, endpoint):
        if self.args.worker:
            return self.host("enable", "--provider", "cloudflare", "--url", endpoint,
                             "--key-stdin", secret=self.args.key_file.read_text())
        return self.host("enable", "--url", endpoint)

    def run(self):
        if self.args.worker:
            endpoint = self.args.worker
        else:
            bind = address()
            self.start("proxy", "relay", "proxy", "--bind", bind)
            endpoint = "http://" + bind
        self.daemon()
        enabled = self.enable(endpoint)
        assert enabled["enabled"]
        print("enabled", enabled["relayProvider"], enabled["securityProfile"], flush=True)
        assert self.host("diagnose")["enabled"]
        assert not self.host("devices").get("grants")
        invite = self.host("pair", "--require-confirmation")

        def await_state(state):
            for _ in range(200):
                current = self.host("pairing", invite["id"])
                if current["state"] == state:
                    return current
                time.sleep(0.1)
            raise AssertionError((current["state"], state))

        def request_approval(*args):
            join = self.start("owner", "remote", "--json", "join", "-", *args)
            join.stdin.write(invite["offer"] + "\n")
            join.stdin.flush()
            pending = await_state("pending")
            assert "offer" not in pending and pending["confirmationCode"]
            return join, pending

        cancelled, old = request_approval("--bridge")
        cancelled.stdin.close()
        assert cancelled.wait(timeout=8) != 0
        reset = await_state("issued")
        assert not any(reset.get(k) for k in ("requestId", "confirmationCode", "deviceLabel"))
        assert reset["expiresAt"] == invite["expiresAt"] and not self.host("devices").get("grants")
        join, pending = request_approval()
        assert pending["requestId"] != old["requestId"]
        self.host("approve", invite["id"], old["requestId"], fail=True)
        print("pending disconnect cleared and stale approval refused", flush=True)
        self.host("approve", invite["id"], "wrong", fail=True)
        self.host("approve", invite["id"], pending["requestId"])
        out, err = join.communicate(timeout=35)
        assert join.returncode == 0 and pending["confirmationCode"] in err
        joined = json.loads(out)
        self.cli("other", "join", "-", secret=invite["offer"], fail=True)
        owner = self.bridge("owner")
        Api(owner.url).request("health", status=401)
        me = owner.request("remote/me")
        assert me["role"] == "REMOTE_ROLE_OWNER" and me["id"] == joined["grantId"]
        assert self.host("devices")["grants"][0]["id"] == me["id"]
        owner.request("remote/pairings", {"role": "REMOTE_ROLE_OWNER"}, status=403)
        challenge = owner.request("remote/unlock/challenge", {})
        unlocked = owner.request("remote/unlock", challenge)
        headers = {"x-hya-remote-unlock": unlocked["token"]}
        other_session = self.bridge("owner")
        other_session.request("remote/pairings", {"role":"REMOTE_ROLE_OWNER"}, headers=headers, status=403)
        owner.request("remote/lock", {})
        owner.request("remote/pairings", {"role":"REMOTE_ROLE_OWNER"}, headers=headers, status=403)
        proof = self.cli("owner", "--on", "workstation", "--unlock", "pair")
        self.host("cancel", proof["id"])
        print("owner paired, replay rejected, unlock verified", flush=True)
        self.stop(self.server)
        self.daemon()
        for _ in range(200):
            if self.host("status").get("connectedRooms") == 1:
                break
            time.sleep(0.1)
        assert self.bridge("owner").request("remote/me")["id"] == me["id"]
        print("durable grant reconnected after restart", flush=True)
        self.host("revoke", me["deviceId"])
        self.cli("owner", "--on", "workstation", "me", fail=True)
        assert not self.host("devices").get("grants")
        self.visitor()
        self.grant_lifecycle(endpoint)
        ticket = self.host("pair")
        self.cli("last", "join", secret=ticket["offer"])
        result = self.cli("last", "--on", "workstation", "--unlock", "disable")
        assert not result.get("enabled") and not self.host("status").get("enabled")
        self.host("revoke-all", "--confirm")
        print("revoked and remotely disabled", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--sandbox", action="store_true")
    parser.add_argument("--worker")
    parser.add_argument("--key-file", type=Path)
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    if bool(args.worker) != bool(args.key_file):
        parser.error("--worker and --key-file are required together")
    with tempfile.TemporaryDirectory(prefix="hya-remote-") as tmp:
        suite = Suite(args, tmp)
        try:
            suite.run()
        finally:
            for proc in reversed(suite.procs):
                suite.stop(proc)


if __name__ == "__main__":
    main()
