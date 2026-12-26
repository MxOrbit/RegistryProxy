#!/usr/bin/env bash
set -euo pipefail

export HA_BINARY="${CARGO_TARGET_DIR:-target}/debug/examples/ha-runner"
export PYTHONDONTWRITEBYTECODE=1
python3 -c 'if not __debug__: raise RuntimeError("Enable Python assertions")'
cargo build --locked --example ha-runner --features ha-integration
for suite in registry network database migration upload cluster http_matrix outages hot gc reconcile drain pull; do
    echo "Running $suite"
    python3 -u "tests/ha/$suite.py"
done
