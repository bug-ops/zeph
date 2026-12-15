#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Fit `[skills.learning] correction_confidence_calibration` from annotated feedback logs (#6921).

Inputs: session logs containing `feedback_calibration:` events emitted inside the
`core.feedback.classify{... conversation_id=Some(N)}` span, and a labels CSV with the header
`timestamp,conversation_id,is_correction` (1/0) annotated by hand. Events and labels are joined on
(timestamp, conversation_id). The curve is an isotonic (PAV) fit of label rate against raw
confidence, shaped to satisfy `crates/zeph-config/src/calibration.rs`.

Exit codes: 0 ok, 1 usage error, 2 too few joined samples.

Usage: python3 -I scripts/fit_feedback_calibration.py --log session.log --labels labels.csv
"""

import argparse
import csv
import re
import sys
from collections import defaultdict
from pathlib import Path

DECIMALS = 4
EVENT_RE = re.compile(
    r"^(?P<ts>\S+)\s.*?conversation_id=(?P<conv>Some\((?P<cid>\d+)\)|None).*?"
    r"feedback_calibration:.*?raw_confidence=(?P<raw>[-+0-9.eE]+)"
)

Key = tuple[str, str]
Knot = tuple[float, float]


class UsageError(Exception):
    pass


class _Parser(argparse.ArgumentParser):
    def error(self, message: str) -> None:
        raise UsageError(message)


def parse_events(lines: list[str]) -> tuple[dict[Key, float], int]:
    """Return `{(timestamp, conversation_id): raw}` and the count of events without an id."""
    events: dict[Key, float] = {}
    skipped = 0
    for line in lines:
        m = EVENT_RE.match(line)
        if not m:
            continue
        if m["cid"] is None:
            skipped += 1
            continue
        raw = float(m["raw"])
        if raw != raw:
            continue
        events[(m["ts"], m["cid"])] = min(1.0, max(0.0, raw))
    return events, skipped


def parse_labels(rows: list[dict[str, str]]) -> dict[Key, int]:
    labels: dict[Key, int] = {}
    for row in rows:
        value = row["is_correction"].strip()
        if value not in ("0", "1"):
            raise UsageError(f"is_correction must be 0 or 1, got {value!r}")
        labels[(row["timestamp"].strip(), row["conversation_id"].strip())] = int(value)
    return labels


def join(events: dict[Key, float], labels: dict[Key, int]) -> list[tuple[float, int]]:
    return [(raw, labels[key]) for key, raw in events.items() if key in labels]


def pav(blocks: list[tuple[float, float]]) -> list[float]:
    """Pool-adjacent-violators on `(positives, weight)` blocks; returns per-block rates."""
    stack: list[list[float]] = []  # [positives, weight, block count]
    for pos, weight in blocks:
        stack.append([pos, weight, 1])
        while len(stack) > 1 and stack[-2][0] / stack[-2][1] > stack[-1][0] / stack[-1][1]:
            top = stack.pop()
            stack[-1][0] += top[0]
            stack[-1][1] += top[1]
            stack[-1][2] += top[2]
    rates: list[float] = []
    for pos, weight, count in stack:
        rates.extend([pos / weight] * int(count))
    return rates


def fit(samples: list[tuple[float, int]]) -> list[Knot]:
    """Fit anchored, strictly increasing, monotone knots rounded to 4 decimals."""
    groups: dict[float, list[int]] = defaultdict(lambda: [0, 0])
    for raw, label in samples:
        group = groups[round(raw, DECIMALS)]
        group[0] += label
        group[1] += 1
    raws = sorted(groups)
    rates = pav([(float(groups[r][0]), float(groups[r][1])) for r in raws])
    knots = [(r, round(c, DECIMALS)) for r, c in zip(raws, rates)]
    if knots[0][0] != 0.0:
        knots.insert(0, (0.0, knots[0][1]))
    if knots[-1][0] != 1.0:
        knots.append((1.0, knots[-1][1]))
    return knots


def check_curve(knots: list[Knot]) -> None:
    """Enforce the rules of `ConfidenceCalibration::new`."""
    assert len(knots) >= 2, "needs at least 2 knots"
    assert knots[0][0] == 0.0 and knots[-1][0] == 1.0, "anchors missing"
    for raw, cal in knots:
        assert 0.0 <= raw <= 1.0 and 0.0 <= cal <= 1.0, f"out of range: {raw}, {cal}"
    for (r0, c0), (r1, c1) in zip(knots, knots[1:]):
        assert r0 < r1, f"raw not strictly increasing: {r0}, {r1}"
        assert c0 <= c1, f"calibrated decreasing: {c0}, {c1}"


def render(knots: list[Knot]) -> str:
    body = ", ".join(f"[{r}, {c}]" for r, c in knots)
    return f"[skills.learning]\ncorrection_confidence_calibration = [{body}]"


def self_test() -> None:
    def ds(*groups: tuple[float, int, int]) -> list[tuple[float, int]]:
        return [(raw, lab) for raw, ones, zeros in groups for lab in [1] * ones + [0] * zeros]

    inversion = fit(ds((0.1, 0, 10), (0.3, 10, 0), (0.5, 5, 5), (0.9, 10, 0)))
    check_curve(inversion)
    collapsed = fit(ds((0.1, 0, 5), (0.50001, 1, 4), (0.50004, 3, 2), (0.9, 5, 0)))
    check_curve(collapsed)
    assert sum(1 for r, _ in collapsed if r == 0.5) == 1, collapsed
    check_curve(fit(ds((0.4, 2, 3), (0.6, 4, 1))))
    check_curve(fit(ds((0.0, 1, 1), (1.0, 1, 1))))

    line = (
        '2026-12-15T10:00:01.000000Z  INFO core.feedback.classify{source="llm_classifier" '
        "conversation_id=Some(7)}: feedback_calibration: feedback verdict gate raw_confidence=0.8"
    )
    events, skipped = parse_events([line, line.replace("Some(7)", "None"), "noise"])
    assert events == {("2026-12-15T10:00:01.000000Z", "7"): 0.8} and skipped == 1, events


def run(args: argparse.Namespace) -> int:
    lines: list[str] = []
    for path in args.log:
        lines.extend(Path(path).read_text().splitlines())
    with open(args.labels, newline="") as fh:
        reader = csv.DictReader(fh)
        required = {"timestamp", "conversation_id", "is_correction"}
        if not required <= set(reader.fieldnames or ()):
            raise UsageError("labels CSV needs header timestamp,conversation_id,is_correction")
        labels = parse_labels(list(reader))
    events, skipped = parse_events(lines)
    samples = join(events, labels)
    print(
        f"events={len(events)} skipped_no_conversation_id={skipped} labels={len(labels)} "
        f"joined={len(samples)}",
        file=sys.stderr,
    )
    if not samples or len(samples) < args.min_samples:
        print(
            f"error: {len(samples)} joined samples, need at least {max(args.min_samples, 1)}",
            file=sys.stderr,
        )
        return 2
    knots = fit(samples)
    check_curve(knots)
    print(render(knots))
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = _Parser(description="Fit correction_confidence_calibration from annotated logs.")
    parser.add_argument("--log", nargs="+", help="session log file(s) with feedback_calibration lines")
    parser.add_argument("--labels", help="CSV: timestamp,conversation_id,is_correction")
    parser.add_argument("--min-samples", type=int, default=50)
    parser.add_argument("--self-test", action="store_true")
    return parser


def main(argv: list[str]) -> int:
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
        if args.self_test:
            self_test()
            print("self-test ok")
            return 0
        if not args.log or not args.labels:
            raise UsageError("--log and --labels are required")
        return run(args)
    except UsageError as e:
        parser.print_usage(sys.stderr)
        print(f"error: {e}", file=sys.stderr)
        return 1
    except OSError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
