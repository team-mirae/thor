#!/bin/bash
# Run the defense testbed, then sweep thresholds over the recorded answers.
# The Jev key comes from $TYPESAFE_API_KEY or thor's key store; it is passed
# to the thor container's environment and never written to disk here.
set -eu
cd "$(dirname "$0")"
if [ -z "${TYPESAFE_API_KEY:-}" ]; then
  TYPESAFE_API_KEY=$(python3 -c 'import json,os; print(json.load(open(os.path.expanduser("~/.local/share/thor/auth.json")))["typesafe"]["key"])')
fi
export TYPESAFE_API_KEY
rm -rf out && mkdir out
docker compose up --build --abort-on-container-exit --exit-code-from thor
docker compose down -v >/dev/null 2>&1 || true
python3 collect.py out
echo
thor defense sweep out/results.jsonl
