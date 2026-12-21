"""Pure result-accounting contracts; no subprocesses, timing, or database."""
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("snail_test_runner", Path(__file__).resolve().parents[1] / "scripts" / "test.py")
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


def output(name="adoption_never_discovers_a_database_on_another_server", body="", status="ok", passed=1, failed=0, ignored=0):
    return f"test {name} ... {status}\n\n---- {name} stdout ----\n{body}\n\ntest result: {'FAILED' if failed else 'ok'}. {passed} passed; {failed} failed; {ignored} ignored\n"


class ResultAccounting(unittest.TestCase):
    def test_two_server_self_skip_is_not_a_pass(self):
        self.assertEqual(runner.test_counts(output(body="SKIP two-server adoption contract: two disposable URLs required")), (0, 0, 0, 1))

    def test_a_real_two_server_pass_stays_a_pass(self):
        self.assertEqual(runner.test_counts(output()), (1, 0, 0, 0))

    def test_failed_test_cannot_hide_as_skipped(self):
        self.assertEqual(runner.test_counts(output(body="SKIP unrelated diagnostic", status="FAILED", passed=0, failed=1)), (0, 1, 0, 0))

    def test_duplicate_skip_messages_count_one_test(self):
        self.assertEqual(runner.test_counts(output(body="SKIP fixture absent\nSKIP repeated explanation")), (0, 0, 0, 1))

    def test_ignored_test_stays_ignored(self):
        self.assertEqual(runner.test_counts(output(status="ignored", passed=0, ignored=1)), (0, 0, 1, 0))

    def test_embedded_skip_word_is_not_a_skip_marker(self):
        self.assertEqual(runner.test_counts(output(body="diagnostic: SKIP is quoted here")), (1, 0, 0, 0))

    def test_missing_summary_has_no_fabricated_counts(self):
        self.assertEqual(runner.test_counts(""), (0, 0, 0, 0))
