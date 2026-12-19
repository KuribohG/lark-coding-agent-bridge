#!/usr/bin/env bash
# Replay public queue operations against Swarm, including their hidden host steps.
set -euo pipefail
: "${1:?Usage: check-traces.sh OUTPUT_DIRECTORY}"
: "${TLA2TOOLS:?Set TLA2TOOLS to the absolute path of tla2tools.jar}"
[[ "$TLA2TOOLS" = /* && -r "$TLA2TOOLS" ]] || exit 2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"
out=$(mktemp -d "$(cd "$1" && pwd)/swarm-traces-XXXXXX")
echo "Traces and TLC logs in $out"
cd "$here/.."
SWARM_TRACE_DIR="$out" corepack pnpm exec vitest run tests/swarm-trace.test.ts --testTimeout=300000
cd "$out"
cp "$here"/*.tla .
layout=${SWARM_TRACE_LAYOUT:-Split}
case "$layout" in Split|Both|NoLocks) ;; *) echo "Invalid layout" >&2; exit 2 ;; esac
sed "s/Uses <- Split/Uses <- $layout/" "$here/SwarmTrace.cfg" > SwarmTrace.cfg
check() {
  "${JAVA:-java}" -XX:+UseParallelGC -Xmx4g -cp "$TLA2TOOLS" tlc2.TLC \
    -workers 16 -noGenerateSpecTE SwarmTrace > tlc.log 2>&1
}
if ! check; then
  grep -A3 -m1 'Error:' tlc.log || tail -15 tlc.log
  exit 1
fi

# The control must fail on the changed owner, not on a bad input or JVM error.
mkdir control
cp ./*.tla SwarmTrace.cfg control/
node --input-type=module <<'JS'
import { readFileSync, writeFileSync } from 'node:fs';
const traces = JSON.parse(readFileSync('traces.json', 'utf8'));
const total = traces.reduce((sum, t) => sum + t.steps.length, 0);
console.log(`Matched ${total} snapshots in ${traces.length} traces`);
const steps = traces[0].steps.slice(0, 2);
steps[1].view.running = [0, 1, 0, 0];
writeFileSync('control/traces.json', JSON.stringify([{ name: 'wrong-owner', steps }]));
JS
cd control
if check || ! grep -q 'wrong-owner.*running' tlc.log; then
  echo "The negative control did not detect the wrong owner. See $PWD/tlc.log" >&2
  exit 1
fi
echo 'Rejected the altered grant'
