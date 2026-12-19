#!/usr/bin/env bash
# Generate runtime traces from the real Giv daemon and replay them in TLA.
set -euo pipefail
: "${1:?Usage: check-traces.sh OUTPUT_DIRECTORY [exchange]}"
: "${GIV:?Set GIV to an absolute path to the built giv binary}"
: "${TLA2TOOLS:?Set TLA2TOOLS to an absolute path to tla2tools.jar}"
[[ "$GIV" = /* && -x "$GIV" ]] || {
    echo "GIV must point to an executable by absolute path" >&2
    exit 2
}
[[ "$TLA2TOOLS" = /* && -r "$TLA2TOOLS" ]] || {
    echo "TLA2TOOLS must point to a readable jar by absolute path" >&2
    exit 2
}

case="${2:-exchange}"
if [[ $case != exchange ]]; then
    echo "Expected exchange" >&2
    exit 2
fi

java=${JAVA:-java}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"
out=$(mktemp -d "$(cd "$1" && pwd)/exchange-traces-XXXXXX")
echo "Runtime traces and TLC logs in $out"

(
    cd "$here/.."
    PYTHONDONTWRITEBYTECODE=1 python3 tests/exchange_trace.py --trace-dir "$out"
)

cd "$out"
cp "$here/GivExchange.tla" "$here/GivExchangeTrace.tla" "$here/GivExchangeTrace.cfg" .
checker=("$java" -Djava.io.tmpdir="$PWD" -Xmx4g -cp "$TLA2TOOLS" tlc2.TLC)

rc=0
"${checker[@]}" -workers 16 -noGenerateSpecTE GivExchangeTrace > tlc.log 2>&1 || rc=$?
if [[ $rc != 0 ]] ||
   ! grep -qF 'Model checking completed. No error has been found.' tlc.log ||
   ! grep -Eq '^[0-9]+ states generated, [0-9]+ distinct states found, 0 states left on queue\.' tlc.log; then
    echo "Trace replay failed (exit $rc). See $PWD/tlc.log" >&2
    tail -20 tlc.log >&2
    exit 1
fi

python3 - "$out/traces.json" <<'PY'
import json
import sys

traces = json.load(open(sys.argv[1]))
steps = sum(len(trace["steps"]) for trace in traces)
assert len(traces) == 30, len(traces)
assert steps == 222, steps
assert all(trace["steps"][-1]["op"] == "finish" for trace in traces)
print(f"Matched {steps} runtime snapshots across {len(traces)} exchange traces")
PY

# Flip one model-selected plan. TLC must report the original trace name and
# the disagreement between the model-derived state and the runtime snapshot.
mkdir control
cp ./*.tla GivExchangeTrace.cfg control/
python3 - "$out/traces.json" "$out/control/traces.json" <<'PY'
import json
import sys

traces = json.load(open(sys.argv[1]))
traces[0]["name"] = "altered-exchange-plan"
traces[0]["steps"][0]["view"]["plan"] = "to"
with open(sys.argv[2], "w") as file:
    json.dump(traces, file)
PY

cd control
rc=0
"${checker[@]}" -workers 16 -noGenerateSpecTE GivExchangeTrace > tlc.log 2>&1 || rc=$?
if [[ $rc == 0 ]] ||
   ! grep -qF 'altered-exchange-plan' tlc.log ||
   ! grep -qF 'The first argument of Assert evaluated to FALSE' tlc.log; then
    echo "The negative control did not detect the changed exchange plan. See $PWD/tlc.log" >&2
    tail -20 tlc.log >&2
    exit 1
fi
echo "Rejected the altered exchange plan"
