#!/usr/bin/env bash
# print the graded summary
set -euo pipefail
cd "$(dirname "$0")/.."
python scripts/grade.py --arm "${1:-reference}" --out evidence/grade.json
