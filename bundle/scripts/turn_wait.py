"""One v2 wait for an existing turn, using the same query as the Hya SDK."""
import json
from urllib.parse import urlencode
from urllib.request import Request, urlopen


def wait_turn(turn_url, timeout_ms, *, expected="TURN_STATE_FINISHED", http_timeout=330):
    query = urlencode({"timeoutMs": timeout_ms})
    request = Request(f"{turn_url}/wait?{query}", method="POST")
    with urlopen(request, timeout=http_timeout) as response:
        result = json.load(response)
    if result["state"] == "TURN_STATE_RUNNING":
        raise AssertionError(f"{turn_url} still running after {timeout_ms}ms")
    if result["state"] != expected:
        raise AssertionError(f"expected {expected}, got {result}")
    return result
