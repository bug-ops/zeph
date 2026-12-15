#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Fit the feedback `correction_confidence_calibration` curve from a log and labels (#6921).

STUB: CLI skeleton only, behaviour is not implemented yet.
"""

import argparse
import sys


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", help="session log with feedback_calibration lines")
    parser.add_argument("--labels", help="CSV: timestamp,conversation_id,is_correction")
    parser.add_argument("--min-samples", type=int, default=50)
    parser.add_argument("--self-test", action="store_true")
    return parser


def main(argv: list[str]) -> int:
    build_parser().parse_args(argv)
    raise NotImplementedError("fit_feedback_calibration: not implemented yet (#6921)")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
