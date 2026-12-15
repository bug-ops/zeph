# SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Acceptance tests for scripts/fit_feedback_calibration.py (#6921).

Black-box: each test writes a log and a labels CSV, runs the script with `python3 -I`, and checks
the printed `correction_confidence_calibration` curve against the rules of
`crates/zeph-config/src/calibration.rs` (anchors at raw 0.0 and 1.0, raw strictly increasing,
calibrated non-decreasing, every coordinate in [0, 1]).

Assumed interface: `--log FILE`, `--labels CSV` (header `verdict_id,is_correction` or the legacy
`timestamp,conversation_id,is_correction`, values 1/0), `--min-samples N`, `--self-test`; exit 2 = too few joined samples, 1 = usage error;
stdout holds `correction_confidence_calibration = [[raw, calibrated], ...]`.

Run: python3 -I -m unittest discover -s scripts/tests
"""

import ast
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "fit_feedback_calibration.py"


def log_line(ts: str, conv: "int | None", raw: float, vid: "str | None" = None) -> str:
    cid = "None" if conv is None else f"Some({conv})"
    verdict = "" if vid is None else f" verdict_id={vid}"
    return (
        f"{ts}  INFO core.feedback.classify{{source=\"llm_classifier\" conversation_id={cid}"
        f"{verdict}}}: "
        f"feedback_calibration: feedback verdict gate source=\"llm_classifier\" "
        f"kind=\"explicit_rejection\" raw_confidence={raw} calibrated_confidence={raw} "
        f"confidence={raw} threshold=0.6 decision=\"passed\""
    )


class Dataset:
    """A log plus matching labels; every row gets a unique timestamp."""

    def __init__(self) -> None:
        self.log: list[str] = []
        self.labels: list[str] = ["timestamp,conversation_id,is_correction"]
        self.n = 0

    def _ts(self) -> str:
        self.n += 1
        return f"2026-12-15T10:{self.n // 60:02d}:{self.n % 60:02d}.000000Z"

    def add(self, raw: float, label: int, conv: "int | None" = 1, labelled: bool = True) -> None:
        ts = self._ts()
        self.log.append(log_line(ts, conv, raw))
        if labelled and conv is not None:
            self.labels.append(f"{ts},{conv},{label}")

    def add_many(self, raw: float, ones: int, zeros: int) -> None:
        for _ in range(ones):
            self.add(raw, 1)
        for _ in range(zeros):
            self.add(raw, 0)


def run_raw(log_lines: list[str], labels_csv: str, *extra: str) -> subprocess.CompletedProcess:
    with tempfile.TemporaryDirectory() as d:
        log = Path(d) / "session.log"
        labels = Path(d) / "labels.csv"
        log.write_text("\n".join(log_lines) + "\n")
        labels.write_text(labels_csv)
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--log", str(log), "--labels", str(labels), *extra],
            capture_output=True,
            text=True,
            check=False,
        )


def run(ds: Dataset, *extra: str) -> subprocess.CompletedProcess:
    with tempfile.TemporaryDirectory() as d:
        log = Path(d) / "session.log"
        labels = Path(d) / "labels.csv"
        log.write_text("\n".join(ds.log) + "\n")
        labels.write_text("\n".join(ds.labels) + "\n")
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--log", str(log), "--labels", str(labels), *extra],
            capture_output=True,
            text=True,
            check=False,
        )


def parse_curve(stdout: str) -> list[list[float]]:
    m = re.search(r"correction_confidence_calibration\s*=\s*(\[.*\])", stdout, re.S)
    assert m, f"no curve in output:\n{stdout}"
    return ast.literal_eval(m.group(1))


def assert_valid_curve(tc: unittest.TestCase, knots: list[list[float]]) -> None:
    tc.assertGreaterEqual(len(knots), 2)
    tc.assertEqual(knots[0][0], 0.0)
    tc.assertEqual(knots[-1][0], 1.0)
    for raw, cal in knots:
        tc.assertTrue(0.0 <= raw <= 1.0 and 0.0 <= cal <= 1.0, knots)
        for v in (raw, cal):
            tc.assertEqual(round(v, 4), v, f"more than 4 decimals: {knots}")
    for (r0, c0), (r1, c1) in zip(knots, knots[1:]):
        tc.assertLess(r0, r1, f"raw not strictly increasing: {knots}")
        tc.assertLessEqual(c0, c1, f"calibrated decreasing: {knots}")


def interp(knots: list[list[float]], x: float) -> float:
    for (r0, c0), (r1, c1) in zip(knots, knots[1:]):
        if r0 <= x <= r1:
            return c0 + (c1 - c0) * (x - r0) / (r1 - r0)
    raise AssertionError(x)


class FitFeedbackCalibration(unittest.TestCase):
    def setUp(self) -> None:
        self.assertTrue(SCRIPT.is_file(), f"{SCRIPT} does not exist")

    def test_fit_emits_valid_monotone_curve_for_noisy_labels(self) -> None:
        ds = Dataset()
        ds.add_many(0.1, 0, 10)
        ds.add_many(0.3, 10, 0)  # inversion: lower raw, higher correction rate than 0.5
        ds.add_many(0.5, 5, 5)
        ds.add_many(0.9, 10, 0)
        proc = run(ds, "--min-samples", "10")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        assert_valid_curve(self, parse_curve(proc.stdout))

    def test_fit_curve_rises_with_correction_rate(self) -> None:
        ds = Dataset()
        ds.add_many(0.2, 0, 10)
        ds.add_many(0.8, 10, 0)
        proc = run(ds, "--min-samples", "10")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        knots = parse_curve(proc.stdout)
        assert_valid_curve(self, knots)
        self.assertGreater(interp(knots, 0.9), interp(knots, 0.1))

    def test_fit_collapses_raw_values_equal_after_four_decimal_rounding(self) -> None:
        ds = Dataset()
        ds.add_many(0.1, 0, 5)
        ds.add_many(0.50001, 1, 4)
        ds.add_many(0.50004, 3, 2)
        ds.add_many(0.9, 5, 0)
        proc = run(ds, "--min-samples", "10")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        knots = parse_curve(proc.stdout)
        assert_valid_curve(self, knots)
        self.assertEqual(len([r for r, _ in knots if r == 0.5]), 1, knots)

    def test_fit_adds_anchors_when_no_sample_sits_at_zero_or_one(self) -> None:
        ds = Dataset()
        ds.add_many(0.4, 2, 3)
        ds.add_many(0.6, 4, 1)
        proc = run(ds, "--min-samples", "10")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        knots = parse_curve(proc.stdout)
        assert_valid_curve(self, knots)

    def test_fit_with_too_few_joined_samples_exits_2(self) -> None:
        ds = Dataset()
        ds.add_many(0.5, 2, 2)
        self.assertEqual(run(ds, "--min-samples", "50").returncode, 2)

    def test_fit_ignores_events_without_a_label(self) -> None:
        ds = Dataset()
        ds.add_many(0.5, 2, 2)
        for _ in range(100):
            ds.add(0.7, 1, labelled=False)
        self.assertEqual(run(ds, "--min-samples", "10").returncode, 2)

    def test_fit_skips_events_without_conversation_id(self) -> None:
        ds = Dataset()
        for _ in range(100):
            ds.add(0.7, 1, conv=None)
        self.assertEqual(run(ds, "--min-samples", "10").returncode, 2)

    def _id_dataset(self, conv: "int | None") -> tuple[list[str], str]:
        log, rows = [], ["verdict_id,is_correction"]
        for i in range(20):
            vid = f"00000000-0000-4000-8000-{i:012d}"
            raw, label = (0.2, 0) if i < 10 else (0.8, 1)
            log.append(log_line(f"2026-12-15T10:00:{i:02d}.000000Z", conv, raw, vid))
            rows.append(f"{vid},{label}")
        return log, "\n".join(rows) + "\n"

    def test_verdict_id_join_fits_curve(self) -> None:
        log, labels = self._id_dataset(conv=1)
        proc = run_raw(log, labels, "--min-samples", "10")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        knots = parse_curve(proc.stdout)
        assert_valid_curve(self, knots)
        self.assertGreater(interp(knots, 0.9), interp(knots, 0.1))

    def test_verdict_id_join_keeps_events_without_conversation_id(self) -> None:
        log, labels = self._id_dataset(conv=None)
        proc = run_raw(log, labels, "--min-samples", "10")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        assert_valid_curve(self, parse_curve(proc.stdout))

    def test_verdict_id_labels_ignore_unmatched_ids(self) -> None:
        log, labels = self._id_dataset(conv=1)
        labels = labels.replace("00000000-0000-4000-8000-", "ffffffff-0000-4000-8000-")
        self.assertEqual(run_raw(log, labels, "--min-samples", "10").returncode, 2)

    def test_legacy_labels_join_logs_that_carry_verdict_id(self) -> None:
        ds = Dataset()
        ds.add_many(0.2, 0, 10)
        ds.add_many(0.8, 10, 0)
        ds.log = [
            line.replace("conversation_id=Some(1)", "conversation_id=Some(1) verdict_id="
                         "00000000-0000-4000-8000-000000000001")
            for line in ds.log
        ]
        proc = run(ds, "--min-samples", "10")
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_unknown_labels_header_is_a_usage_error(self) -> None:
        log, _ = self._id_dataset(conv=1)
        proc = run_raw(log, "id,is_correction\nx,1\n")
        self.assertEqual(proc.returncode, 1)
        self.assertNotIn("Traceback", proc.stderr)

    def test_missing_arguments_is_a_usage_error(self) -> None:
        proc = subprocess.run(
            [sys.executable, "-I", str(SCRIPT)], capture_output=True, text=True, check=False
        )
        self.assertEqual(proc.returncode, 1)
        self.assertNotIn("Traceback", proc.stderr)
        self.assertIn("usage", proc.stderr.lower())

    def test_self_test_flag_passes(self) -> None:
        proc = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--self-test"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)


if __name__ == "__main__":
    unittest.main()
