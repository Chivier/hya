#!/usr/bin/env python3
"""Gated Streamable-HTTP MCP server for the native steer ACP tests.

The `gated` tool records that it was dispatched in `<gate-dir>/mcp.starts` and
blocks until `<gate-dir>/mcp.release` exists, then returns a fixed result. No
sleep is used to judge completion; the gate file is the synchronization point.
"""
import argparse
import json
import os
import socketserver
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PROTOCOL_VERSION = "2025-06-18"
TOOLS = [
    {
        "name": "gated",
        "description": "Record dispatch, wait for the release gate, return a result",
        "inputSchema": {"type": "object", "properties": {}},
    }
]


class LoopbackServer(ThreadingHTTPServer):
    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


def tool_result(text):
    return {"content": [{"type": "text", "text": text}], "isError": False}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True
    sessions = set()
    lock = threading.Lock()
    gate_dir = None

    def log_message(self, fmt, *args):
        pass

    def _session_ok(self):
        sid = self.headers.get("Mcp-Session-Id")
        if sid is None:
            return False
        with self.lock:
            return sid in self.sessions

    def _send_json(self, code, payload, session=None):
        body = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        if session:
            self.send_header("Mcp-Session-Id", session)
        self.end_headers()
        self.wfile.write(body)

    def _respond(self, req_id, result):
        return {"jsonrpc": "2.0", "id": req_id, "result": result}

    def do_DELETE(self):
        sid = self.headers.get("Mcp-Session-Id")
        with self.lock:
            self.sessions.discard(sid)
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_GET(self):
        self._send_json(
            405, {"jsonrpc": "2.0", "error": {"code": -32000, "message": "GET not supported"}}
        )

    def do_POST(self):
        if self.path.split("?")[0] != "/mcp":
            self._send_json(404, {"error": "not found"})
            return
        length = int(self.headers.get("Content-Length", "0"))
        try:
            req = json.loads(self.rfile.read(length).decode() or "{}")
        except (ValueError, UnicodeDecodeError):
            self._send_json(
                400,
                {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "parse error"}},
            )
            return

        method = req.get("method")
        req_id = req.get("id")
        if req_id is None:
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        if method == "initialize":
            sid = uuid.uuid4().hex
            with self.lock:
                self.sessions.add(sid)
            self._send_json(
                200,
                self._respond(
                    req_id,
                    {
                        "protocolVersion": PROTOCOL_VERSION,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "steer-gate", "version": "0.1.0"},
                    },
                ),
                session=sid,
            )
            return

        if not self._session_ok():
            self._send_json(404, {"error": "session not found"})
            return

        if method == "tools/list":
            self._send_json(200, self._respond(req_id, {"tools": TOOLS}))
            return

        if method == "tools/call":
            params = req.get("params") or {}
            if params.get("name") != "gated":
                self._send_json(
                    200,
                    self._respond(req_id, tool_result("unknown tool: {}".format(params.get("name")))),
                )
                return
            gate = self.gate_dir
            with open(os.path.join(gate, "mcp.starts"), "a") as f:
                f.write("started\n")
                f.flush()
            gate_file = os.path.join(gate, "mcp.release")
            while not os.path.exists(gate_file):
                time.sleep(0.02)
            self._send_json(200, self._respond(req_id, tool_result("MCP-GATED-RESULT-9b2c")))
            return

        self._send_json(200, self._respond(req_id, {}))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("port", type=int)
    parser.add_argument("gate_dir")
    args = parser.parse_args()
    Handler.gate_dir = args.gate_dir
    server = LoopbackServer(("127.0.0.1", args.port), Handler)
    server.daemon_threads = True
    print(server.server_address[1], flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
