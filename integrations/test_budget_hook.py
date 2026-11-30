import argparse
import io
import json
import unittest
from unittest.mock import MagicMock, patch

import budget_hook


class BudgetHookTest(unittest.TestCase):
    def setUp(self):
        self.args = argparse.Namespace(
            agent="codex", provider="codex", port=4499, tokens=4000, quota_pct=0.15, usd=None
        )
        self.event = {
            "session_id": "synthetic-session",
            "prompt": "synthetic prompt",
            "cwd": "/synthetic/workspace",
            "transcript_path": "/synthetic/transcript",
        }

    def run_hook(self, decide):
        return budget_hook.run(self.args, io.StringIO(json.dumps(self.event)), decide)

    def test_check_only_sends_budget_metadata_to_loopback(self):
        with patch("budget_hook.http.client.HTTPConnection") as factory:
            response = MagicMock(status=200)
            response.read.return_value = b'{"allowed":false}'
            connection = factory.return_value
            connection.getresponse.return_value.__enter__.return_value = response

            self.assertEqual(budget_hook.check(self.args, self.event), {"allowed": False})
            factory.assert_called_once_with("127.0.0.1", 4499, timeout=1.5)
            method, path, body, _ = connection.request.call_args.args
            self.assertEqual((method, path), ("POST", "/api/v1/budget/can-i-spend"))
            self.assertEqual(json.loads(body), {
                "agent": "codex", "provider": "codex", "session_id": "synthetic-session",
                "estimate": {"tokens": 4000, "quota_pct": 0.15},
            })
            connection.close.assert_called_once()

    def test_denial_stops_and_allowance_passes_the_reservation(self):
        denied = self.run_hook(lambda *_: {"allowed": False, "reason": "quota unavailable"})
        self.assertEqual(denied["decision"], "block")
        self.assertIn("quota unavailable", denied["reason"])
        reservation = "de305d54-75b4-431b-adb2-eb6b9e546014"
        accepted = self.run_hook(lambda *_: {
            "allowed": True, "reservation_id": reservation, "expires_at": "2026-11-30T04:05:00Z",
        })
        self.assertIn(reservation, accepted["hookSpecificOutput"]["additionalContext"])

    def test_transport_and_malformed_responses_fail_open_with_warning(self):
        def offline(*_):
            raise ConnectionRefusedError

        for response in (offline, lambda *_: {}, lambda *_: {"allowed": True}):
            result = self.run_hook(response)
            self.assertNotIn("decision", result)
            self.assertIn("continuing without a reservation", result["systemMessage"])


if __name__ == "__main__":
    unittest.main()
