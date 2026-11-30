import unittest
from unittest.mock import patch

from export_activity import epoch_ms, export_continuation


class ContinuationExportTest(unittest.TestCase):
    def test_finished_open_and_out_of_range_turns(self):
        start = "2026-11-01T12:00:00Z"
        end = "2026-11-01T12:15:00Z"
        cutoff = "2026-11-01T12:30:00Z"
        later = "2026-11-01T12:45:00Z"
        turns = [
            ("codex", start, None, "running", None),
            ("claude", start, end, "completed", None),
            ("claude", end, later, "completed", None),
            ("codex", later, None, "running", None),
        ]
        with patch("export_activity.turn_rows", return_value=turns):
            result = export_continuation(None, epoch_ms(cutoff))
        a, b, c = map(epoch_ms, (start, end, cutoff))
        self.assertEqual(result, {
            "version": 1,
            "through": c,
            "turns": {"codex": [[a, a]], "claude": [[a, b], [b, c]]},
        })

    def test_snapshot_coverage_ends_at_last_observed_turn_timestamp(self):
        start = "2026-11-01T12:00:00Z"
        end = "2026-11-01T12:15:00Z"
        cutoff = "2026-11-01T12:30:00Z"
        with patch("export_activity.turn_rows", return_value=[("codex", start, end, "completed", None)]):
            result = export_continuation(None, epoch_ms(cutoff))
        self.assertEqual(result["through"], epoch_ms(end))
