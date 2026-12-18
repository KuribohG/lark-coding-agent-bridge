#!/usr/bin/env bash
# Run all cases or the named cases. Every execution uses a fresh output directory.
set -euo pipefail
: "${TLA2TOOLS:?Set TLA2TOOLS to an absolute path to tla2tools.jar}"
: "${1:?Usage: check.sh OUTPUT_DIRECTORY [CASE ...]}"
if [[ "$TLA2TOOLS" != /* || ! -r "$TLA2TOOLS" ]]; then
    echo "TLA2TOOLS must point to a readable jar by absolute path" >&2
    exit 2
fi
java=${JAVA:-java}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"
out=$(mktemp -d "$(cd "$1" && pwd)/queue-tlc-XXXXXX")
shift
echo "TLC logs and counterexamples in $out"

# Fields are worker IDs, job IDs, streams, resources, dependencies,
# eligibility, capability, policy and the expected property violation (if any).
queue() {
    local name=$1 workers=$2 jobs=$3 streams=$4 uses=$5 deps=$6 eligible=$7 capable=$8 policy=$9
    local expected=${10:-}
    mkdir "$out/$name"
    cat > "$out/$name/case.cfg" <<CFG
SPECIFICATION Spec
CONSTANTS
    Workers = {$workers}
    Jobs = {$jobs}
    Streams = {$streams}
    Uses <- $uses
    Requires <- $deps
    Eligible <- $eligible
    CanFinish <- $capable
    Policy = "$policy"
INVARIANTS Representation Conservation Exclusion
PROPERTIES LegalHistory Pickup Drain AfterRecovery AllDone
CFG
    check "$name" QueueCases "$expected"
}

fence() {
    mkdir "$out/$1"
    cat > "$out/$1/case.cfg" <<CFG
SPECIFICATION Spec
CONSTANT Policy = "$2"
INVARIANTS NoOverlap NoStaleCommit
CFG
    check "$1" ClaimFence "${3:-}"
}

check() (
    local name=$1 module=$2 expected=$3 rc=0
    cd "$out/$name"
    cp "$here"/*.tla .
    "$java" -Djava.io.tmpdir="$PWD" -Xmx2g -cp "$TLA2TOOLS" tlc2.TLC \
        -workers 16 -noGenerateSpecTE -config case.cfg "$module" > tlc.log 2>&1 || rc=$?
    echo "$rc" > exit-code
    if [[ -z "$expected" ]]; then
        if [[ $rc == 0 ]] && grep -qF 'Model checking completed. No error has been found.' tlc.log; then
            printf '%-18s PASS  ' "$name"
            grep -E '^[0-9]+ states generated,' tlc.log
            exit 0
        fi
    elif [[ $rc == 12 ]] && grep -qF "Error: Invariant $expected is violated." tlc.log; then
        echo "$name reproduced $expected"
        exit 0
    elif [[ $rc == 13 ]] && grep -Eq "^Error: Temporal propert(y|ies) .*$expected.* violated\\." tlc.log \
        && grep -Eq 'Back to state|Stuttering' tlc.log; then
        echo "$name reproduced $expected"
        exit 0
    fi
    echo "$name unexpected TLC result (exit $rc). See $PWD/tlc.log" >&2
    tail -15 tlc.log >&2
    exit 1
)

if [[ $# == 0 ]]; then
    set -- solo specialists contention dependency mixed failures unstaffed fence drop greedy bypass recycle early
fi
for name in "$@"; do
    case "$name" in
        solo)        queue "$name" 1     1,2   2   Empty     Empty All        All         Fair ;;
        specialists) queue "$name" 1,2,3 1,2,3 ''  Empty     Empty All        Specialists Fair ;;
        contention)  queue "$name" 1,2,3 1,2,3 2,3 BothSides Empty All        Specialists Fair ;;
        dependency)  queue "$name" 1,2   1,2,3 3   Empty     Chain Restricted Specialists Fair ;;
        mixed)       queue "$name" 1,2,3 1,2,3,4 3,4 Shared   Chain Pool       Specialists Fair ;;
        failures)    queue "$name" 1,2   1,2,3 2,3 BothSides Empty All        Empty       Fair ;;
        unstaffed)   queue "$name" 1,2   1,2,3 3   BothSides Empty Unstaffed  Unstaffed   Fair ;;
        fence)       fence "$name" Fresh ;;
        drop)        queue "$name" 1     1     ''  Empty     Empty All        Empty       Drop Conservation ;;
        greedy)      queue "$name" 1,2   1     ''  Empty     Empty All        Specialists Greedy AfterRecovery ;;
        bypass)      queue "$name" 1,2,3 1,2,3 2,3 BothSides Empty All        Specialists NoDrain Pickup ;;
        recycle)     fence "$name" RecycleKey NoStaleCommit ;;
        early)       fence "$name" EarlyReuse NoOverlap ;;
        *) echo "Unknown case: $name" >&2; exit 2 ;;
    esac
done
