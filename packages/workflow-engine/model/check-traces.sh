#!/usr/bin/env bash
# Replay public queue operations against Swarm, including their hidden host steps.
set -euo pipefail
: "${1:?Usage: check-traces.sh OUTPUT_DIRECTORY [swarm|cross]}"
: "${TLA2TOOLS:?Set TLA2TOOLS to the absolute path of tla2tools.jar}"
[[ "$TLA2TOOLS" = /* && -r "$TLA2TOOLS" ]] || exit 2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"
out=$(mktemp -d "$(cd "$1" && pwd)/swarm-traces-XXXXXX")
echo "Traces and TLC logs in $out"
cd "$here/.."
case "${2:-swarm}" in
  swarm)
    model=SwarmTrace
    test=swarm-trace
    layout=${SWARM_TRACE_LAYOUT:-Split}
    case "$layout" in Split|Both|NoLocks) ;; *) echo "Invalid layout" >&2; exit 2 ;; esac
    sed "s/Uses <- Split/Uses <- $layout/" "$here/$model.cfg" > "$out/$model.cfg"
    field=running ;;
  cross)
    model=CrossTrace
    test=swarm-contention
    cp "$here/$model.cfg" "$out/"
    field=owed ;;
  *) echo "Expected swarm or cross" >&2; exit 2 ;;
esac
SWARM_TRACE_DIR="$out" corepack pnpm exec vitest run "tests/$test.test.ts" --testTimeout=300000
cd "$out"
cp "$here"/*.tla .
check() {
  "${JAVA:-java}" -XX:+UseParallelGC -Xmx4g -cp "$TLA2TOOLS" tlc2.TLC \
    -workers 16 -noGenerateSpecTE "$model" > tlc.log 2>&1
}
if ! check; then
  grep -A3 -m1 'Error:' tlc.log || tail -15 tlc.log
  exit 1
fi

# Require a mismatch on the altered field. An input or JVM error cannot pass.
mkdir control
cp ./*.tla "$model.cfg" control/
node --input-type=module - "$field" <<'JS'
import { readFileSync, writeFileSync } from 'node:fs';
const traces = JSON.parse(readFileSync('traces.json', 'utf8'));
const total = traces.reduce((sum, t) => sum + t.steps.length, 0);
// CrossTrace has exactly one state per input snapshot. This also catches a
// trace dropped by an invalid initial configuration.
if (process.argv[2] === 'owed') {
  const states = readFileSync('tlc.log', 'utf8').match(/(\d+) distinct states found, 0 states left on queue/);
  if (Number(states?.[1]) !== total) throw new Error('Incomplete cross-queue replay');
}
console.log(`Matched ${total} snapshots in ${traces.length} traces`);
const trace = traces[0];
trace.name = 'altered-grant';
if (process.argv[2] === 'owed') {
  const i = trace.steps.findIndex(s => s.op === 'poll' && s.view.held.includes(s.w));
  if (i < 0) throw new Error('Missing grant for the control');
  trace.steps.length = i + 1;
  trace.steps[i].view.owed = !trace.steps[i].view.owed;
} else {
  trace.steps.length = 2;
  trace.steps[1].view.running = [0, 1, 0, 0];
}
writeFileSync('control/traces.json', JSON.stringify([trace]));
JS
cd control
if check || ! grep -q "altered-grant.*$field" tlc.log; then
  echo "The negative control did not detect the change in $field. See $PWD/tlc.log" >&2
  exit 1
fi
echo 'Rejected the altered grant'
