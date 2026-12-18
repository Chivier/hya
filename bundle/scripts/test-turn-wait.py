"""Check v2 wait query encoding, strict deadlines, and expected terminal states."""
from io import BytesIO
import json
import unittest
from unittest.mock import patch

from turn_wait import wait_turn


TURN = "http://localhost/v2/sessions/s/turns/t"


class WaitTurnTests(unittest.TestCase):
    def response(self, state):
        return BytesIO(json.dumps({"state": state}).encode())

    def test_single_post_with_query_and_no_body(self):
        for ms, http_timeout in [(300_000, 330), (30_000, 330), (45_000, 55)]:
            with self.subTest(ms=ms), patch("turn_wait.urlopen") as send:
                send.return_value = self.response("TURN_STATE_FINISHED")
                wait_turn(TURN, ms, http_timeout=http_timeout)
                send.assert_called_once()
                request, = send.call_args.args
                self.assertEqual(request.full_url, f"{TURN}/wait?timeoutMs={ms}")
                self.assertEqual(request.get_method(), "POST")
                self.assertIsNone(request.data)
                self.assertEqual(send.call_args.kwargs, {"timeout": http_timeout})

    def test_running_is_a_timeout_without_retry_or_resubmission(self):
        with patch("turn_wait.urlopen") as send:
            send.return_value = self.response("TURN_STATE_RUNNING")
            with self.assertRaisesRegex(AssertionError, "still running after 300000ms"):
                wait_turn(TURN, 300_000)
            send.assert_called_once()

    def test_transport_timeout_is_not_retried(self):
        with patch("turn_wait.urlopen", side_effect=TimeoutError) as send:
            with self.assertRaises(TimeoutError):
                wait_turn(TURN, 300_000)
            send.assert_called_once()

    def test_failure_and_cancellation_require_explicit_expectations(self):
        for state in ("TURN_STATE_FAILED", "TURN_STATE_CANCELLED"):
            with self.subTest(state=state), patch("turn_wait.urlopen") as send:
                send.return_value = self.response(state)
                with self.assertRaisesRegex(AssertionError, "expected TURN_STATE_FINISHED"):
                    wait_turn(TURN, 45_000)
                send.return_value = self.response(state)
                self.assertEqual(wait_turn(TURN, 45_000, expected=state)["state"], state)


if __name__ == "__main__":
    unittest.main()
