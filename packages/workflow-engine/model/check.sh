#!/usr/bin/env bash
# Run the default suite or the named cases. Every execution uses a fresh output directory.
set -euo pipefail
: "${1:?Usage: check.sh OUTPUT_DIRECTORY [CASE ...]}"
if [[ -n ${TLAV:-} ]]; then
    if [[ "$TLAV" != /* || ! -f "$TLAV" || ! -x "$TLAV" ]]; then
        echo "TLAV must point to an executable by absolute path" >&2
        exit 2
    fi
elif [[ ${TLA2TOOLS:-} != /* || ! -r "$TLA2TOOLS" ]]; then
    echo "TLA2TOOLS must point to a readable jar by absolute path" >&2
    exit 2
fi
java=${JAVA:-java}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"
out=$(mktemp -d "$(cd "$1" && pwd)/queue-tlc-XXXXXX")
shift
echo "Model checker logs and counterexamples in $out"
source "$here/mutations.sh"
mutation_plan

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

# All jobs have permission to use every worker. Routing and the live
# roster further restrict who can receive a particular grant.
service() {
    local name=$1 workers=$2 jobs=$3 streams=$4 uses=$5 deps=$6 capable=$7 route=$8 limit=$9
    local module=ServiceQueue spec=Run
    local mode=${10:-Normal} expected=${11:-} extra=
    case "$name" in flapping|keep-rank) module=FlappingQueue; spec=Flapping ;; esac
    if [[ $expected == CoverageAlone ]]; then extra=CoverageAlone; fi
    mkdir "$out/$name"
    cat > "$out/$name/case.cfg" <<CFG
SPECIFICATION $spec
CONSTANTS
    Workers = {$workers}
    Jobs = {$jobs}
    Streams = {$streams}
    Uses <- $uses
    Requires <- $deps
    Eligible <- All
    CanFinish <- $capable
    Policy = "Fair"
    Route <- $route
    Limit = $limit
    Mode = "$mode"
INVARIANTS Representation Conservation Exclusion Accounting
PROPERTIES LegalHistory CrashSafe Fence Admission ServicePickup ServiceDrain ServiceCompletion ServiceAllDone $extra
CFG
    check "$name" "$module" "$expected"
}

release_case() {
    local name=$1 refill=$2 policy=$3 capable=$4 property=$5 expected=${6:-}
    mkdir "$out/$name"
    cat > "$out/$name/case.cfg" <<CFG
SPECIFICATION ReleaseRun
CONSTANTS
    Workers = {1,2}
    Jobs = {1,2}
    Streams = {}
    Uses <- Empty
    Requires <- Empty
    Eligible <- All
    CanFinish <- $capable
    Policy = "Fair"
    Route <- TwoQueues
    Limit = 2
    Mode = "Normal"
    AllowRefill = $refill
    ReleasePolicy = "$policy"
INVARIANTS Representation Conservation Exclusion Accounting
PROPERTIES LegalHistory CrashSafe Fence Admission $property
CFG
    check "$name" ClaimRelease "$expected"
}

# All lease models share the queue, journal and host safety checks. The
# optional monitor selects the separate progress assumptions for silent agents.
lease_case() {
    local name=$1 scenario=$2 fault=${3:-Normal} expected=${4:-}
    local module=LeaseProtocol spec=Protocol workers=1 jobs=1 streams= batch=Batch
    local monitor=${5:-} policy=Fair progress
    local uses=Empty deps=Empty capable=All route=OneQueue limit=1
    case "$scenario" in
        single)   ;;
        stream)   jobs=1,2; streams=2; uses=Mutex ;;
        survivor|failover) workers=1,2; capable=Specialists ;;
        greedy)   workers=1,2; capable=Specialists; policy=Greedy ;;
        island)   jobs=1,2,3; deps=Chain; capable=Partial ;;
        failure)  capable=Empty ;;
        handoff)  workers=1,2; capable=Specialists; limit=2 ;;
        chain)    jobs=1,2; deps=Chain ;;
        blocked)  jobs=1,2; deps=Chain; batch=NoBlockedChildren ;;
        shared)   workers=1,2; jobs=1,2; streams=2; uses=Mutex; route=TwoQueues; capable=Specialists ;;
        parallel) workers=1,2; jobs=1,2 ;;
        pipeline) workers=1,2; jobs=1,2,3; streams=3; uses=Mutex; deps=Chain; route=TwoQueues; capable=Specialists ;;
        trio)     workers=1,2,3; jobs=1,2,3; streams=3; uses=Mutex; deps=Chain; capable=Specialists ;;
        turnover) workers=1,2; jobs=1,2; capable=Empty; module=LeaseCases; spec=Turnover ;;
        journey)  workers=1,2; module=LeaseCases; spec=Journey; expected=Unreached ;;
        *) echo "Unknown lease scenario: $scenario" >&2; exit 2 ;;
    esac
    progress="Released Picked Started Completed $batch"
    if [[ -n $monitor ]]; then
        module=LeaseSupervision
        spec=Supervised
        progress="Reclaimed Reoffered Launched Finished Independent"
        if [[ $scenario == failover || $scenario == greedy ]]; then
            spec=Failover
            progress=FailoverDone
        fi
        # Check each deliberately broken policy against its target alone.
        if [[ -n $expected ]]; then progress=$expected; fi
    fi
    mkdir "$out/$name"
    cat > "$out/$name/case.cfg" <<CFG
SPECIFICATION $spec
CONSTANTS
    Workers = {$workers}
    Jobs = {$jobs}
    Streams = {$streams}
    Uses <- $uses
    Requires <- $deps
    Eligible <- All
    CanFinish <- $capable
    Policy = "$policy"
    Route <- $route
    Limit = $limit
    Mode = "Normal"
    Fault = "$fault"
CFG
    if [[ -n $monitor ]]; then echo "    Monitor = \"$monitor\"" >> "$out/$name/case.cfg"; fi
    if [[ $spec == Journey ]]; then
        echo 'INVARIANT Unreached' >> "$out/$name/case.cfg"
    else
        cat >> "$out/$name/case.cfg" <<CFG
INVARIANTS BoundWriters SoundStop JournalOK Conservation Exclusion Representation Accounting
PROPERTIES LegalHistory Admission CrashDurable CrashSafe Fence DebitOnce FencedRelease
           ExpiredFence ResultHistory JournalStep Handoff AuthorizedStart OriginalReply ReplaySafe
           RetryHistory $progress
CFG
    fi
    check "$name" "$module" "$expected"
}

commit_case() {
    mkdir "$out/$1"
    cat > "$out/$1/case.cfg" <<CFG
SPECIFICATION Spec
CONSTANT Mode = "$2"
INVARIANTS Consistent OriginalReply
PROPERTIES LegalHistory Durable Recovered
CFG
    check "$1" CommitRecovery "${3:-}"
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
    local name=$1 module=$2 expected=$3 rc=0 heap=2g
    case "$name" in
        agent-live|staff-chain|staff-journey|staff-once) heap=8g ;;
        agent-trio|staff-pool) heap=32g ;;
        wide) heap=12g ;;
        lease-shared|monitor-shared) heap=8g ;;
        lease-parallel|monitor-parallel) heap=16g ;;
        lease-pipeline|monitor-pipeline) heap=24g ;;
        lease-trio) heap=48g ;;
        pull-shared|combined-wide|combined-trio|combined-fifo-wide|combined-mixed|combined-evolve|combined-recovery) heap=6g ;;
        combined-stress|combined-evolve-all|combined-unlocked|combined-contended|combined-four) heap=24g ;;
        graph-wide|pull-stream|pull-repair) heap=8g ;;
        pull-trio-shared) heap=24g ;;
    esac
    cd "$out/$name"
    cp "$here"/*.tla .
    local -a checker
    if [[ -n ${TLAV:-} ]]; then
        checker=("$TLAV")
    else
        checker=("$java" -Djava.io.tmpdir="$PWD" "-Xmx$heap" -cp "$TLA2TOOLS" tlc2.TLC)
    fi
    "${checker[@]}" -workers 16 -lncheck final -noGenerateSpecTE \
        -config case.cfg "$module" > tlc.log 2>&1 || rc=$?
    echo "$rc" > exit-code
    if [[ -z "$expected" ]]; then
        if [[ $rc == 0 ]] && grep -qF 'Model checking completed. No error has been found.' tlc.log \
            && grep -Eq '^[0-9]+ states generated, [0-9]+ distinct states found, 0 states left on queue\.' tlc.log; then
            printf '%-18s PASS  ' "$name"
            grep -E '^[0-9]+ states generated,' tlc.log
            exit 0
        fi
    elif ! grep -q '^State 1: ' tlc.log; then
        echo "$name missing counterexample. See $PWD/tlc.log" >&2
        exit 1
    elif [[ $rc == 12 ]] && grep -qF "Error: Invariant $expected is violated." tlc.log; then
        if [[ $expected == Unreached || $expected == NoJourney ]]; then
            case "$name" in
                staff-journey) echo "$name reached the staffing witness" ;;
                agent-journey) echo "$name reached the failure witness" ;;
                combined-journey|combined-recovery) echo "$name reached the combined witness" ;;
                lineage-journey)    echo "$name reached the replacement witness" ;;
                pull-journey)       echo "$name reached the wake and claim witness" ;;
                concurrent-journey) echo "$name reached the concurrency witness" ;;
                journal-journey)    echo "$name reached the recovery witness" ;;
                lease-journey)      echo "$name reached the handoff witness" ;;
                *) echo "Unknown witness: $name" >&2; exit 1 ;;
            esac
        else
            echo "$name reproduced $expected"
        fi
        exit 0
    elif [[ $rc == 13 ]] && grep -qF "Error: Action property $expected is violated." tlc.log; then
        echo "$name reproduced $expected"
        exit 0
    elif [[ $rc == 13 ]] && grep -Eq "^Error: Temporal propert(y|ies) (.* )?$expected(,| ).*violated\\." tlc.log \
        && grep -Eq 'Back to state|Stuttering' tlc.log; then
        echo "$name reproduced $expected"
        exit 0
    fi
    echo "$name unexpected checker result (exit $rc). See $PWD/tlc.log" >&2
    tail -15 tlc.log >&2
    exit 1
)

if [[ $# == 1 && $1 == mutations ]]; then
    set -- "${suite[@]}"
elif [[ $# == 0 ]]; then
    set -- solo specialists contention dependency mixed failures unstaffed fence \
        rotation pressure transfers flapping replenish unavailable release exhausted commit \
        drop greedy bypass recycle early queue-bias premature keep-rank rejoin mint coverage \
        orphan stuck-claim lost-record double-save zero-retry stale-reply \
        lease-failure lease-handoff lease-chain lease-turnover lease-journey \
        expire-offer skip-busy charge-retry debit-again release-early skip-fence \
        old-stop trust-receipt forget-save rewind forget-receipt reply-latest accept-expired rejudge cancelled-parent \
        monitor-silent monitor-survivor monitor-chain monitor-island monitor-failover \
        no-start-timer no-run-timer no-stop roster-only silent-retry expired-stream "${suite[@]}"
fi
for name in "$@"; do
    case "$name" in
        roster-only)      lease_case "$name" failure Normal RosterAlone Normal ;;
        staff|staff-*|agent|agent-*|graph|graph-*|journal|journal-*|concurrent|concurrent-*|pull|pull-*|roster|roster-*|\
        lineage|lineage-*|priority|priority-*|combined|combined-*|cross|cross-*|stalled|stalled-*) evolution_case "$name" ;;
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
        rotation)    service "$name" 1,2,3 1,2   2   Empty     Empty Specialists OneQueue  1 ;;
        pressure)    service "$name" 1,2   1,2,3 2,3 BothSides Empty Specialists TwoQueues 1 ;;
        transfers)   service "$name" 1,2   1,2,3 2,3 Empty     Empty Specialists TwoQueues 1 ;;
        flapping)    service "$name" 1,2,3 1,2,3,4 3,4 Pairs     Empty All         TwoQueues 1 ;;
        replenish)   service "$name" 1,2   1,2   ''  Empty     Chain All         TwoQueues 2 ;;
        unavailable) service "$name" 1,2   1,2   1   Empty     Empty Empty       TwoQueues 1 ;;
        wide)        service "$name" 1,2,3 1,2,3 2,3 Empty     Empty Specialists TwoQueues 1 ;;
        queue-bias)  service "$name" 1,2   1,2   1   Mutex     Empty All         TwoQueues 1 QueueBias ServicePickup ;;
        premature)   service "$name" 1,2   1,2,3 2,3 Empty     Empty Specialists TwoQueues 1 Premature ServicePickup ;;
        keep-rank)   service "$name" 1,2,3 1,2,3,4 3,4 Pairs     Empty All         TwoQueues 1 KeepRank ServicePickup ;;
        rejoin)      service "$name" 1,2   1     ''  Empty     Empty All         OneQueue  1 Reanimate Fence ;;
        mint)        service "$name" 1,2   1     ''  Empty     Empty All         OneQueue  1 RestartCredit CrashSafe ;;
        coverage)    service "$name" 1,2   1     ''  Empty     Empty All         OneQueue  1 Normal CoverageAlone ;;
        release)     release_case "$name" TRUE  Normal        Empty       Released ;;
        orphan)      release_case "$name" TRUE  RequireMember Empty       Released Released ;;
        exhausted)   release_case "$name" FALSE Normal        Specialists NoStranded ;;
        stuck-claim) release_case "$name" FALSE WaitForCredit Specialists NoStranded NoStranded ;;
        commit)      commit_case "$name" Atomic ;;
        lost-record) commit_case "$name" ForgetReceipt Consistent ;;
        double-save) commit_case "$name" ApplyTwice Consistent ;;
        stale-reply) commit_case "$name" Latest OriginalReply ;;
        zero-retry)  commit_case "$name" BudgetFirst Recovered ;;
        monitor-silent)   lease_case "$name" failure  Normal "" Normal ;;
        monitor-survivor) lease_case "$name" survivor Normal "" Normal ;;
        monitor-chain)    lease_case "$name" chain    Normal "" Normal ;;
        monitor-island)   lease_case "$name" island   Normal "" Normal ;;
        monitor-failover) lease_case "$name" failover Normal "" Normal ;;
        monitor-shared)   lease_case "$name" shared   Normal "" Normal ;;
        monitor-parallel) lease_case "$name" parallel Normal "" Normal ;;
        monitor-pipeline) lease_case "$name" pipeline Normal "" Normal ;;
        no-start-timer)   lease_case "$name" failure Normal Reclaimed NoStartTimer ;;
        no-run-timer)     lease_case "$name" failure Normal Reclaimed NoRunTimer ;;
        no-stop)          lease_case "$name" failure Normal Reclaimed NoStop ;;
        silent-retry)     lease_case "$name" greedy  Normal FailoverDone Normal ;;
        expired-stream)   lease_case "$name" stream  AcceptStream RetryHistory ;;
        lease-failure)    lease_case "$name" failure ;;
        lease-handoff)    lease_case "$name" handoff ;;
        lease-chain)      lease_case "$name" chain ;;
        lease-turnover)   lease_case "$name" turnover ;;
        lease-journey)    lease_case "$name" journey ;;
        lease-pipeline)   lease_case "$name" pipeline ;;
        lease-trio)       lease_case "$name" trio ;;
        lease-parallel)   lease_case "$name" parallel ;;
        lease-shared)     lease_case "$name" shared ;;
        expire-offer)     lease_case "$name" failure  ExpireOffer   Started ;;
        skip-busy)        lease_case "$name" turnover SkipBusy      Started ;;
        charge-retry)     lease_case "$name" single   ChargeRetry   Released ;;
        debit-again)      lease_case "$name" single   DebitAgain    DebitOnce ;;
        release-early)    lease_case "$name" single   ReleaseEarly  BoundWriters ;;
        skip-fence)       lease_case "$name" single   SkipFence     FencedRelease ;;
        old-stop)         lease_case "$name" single   OldStop       SoundStop ;;
        trust-receipt)    lease_case "$name" single   TrustReceipt  ReplaySafe ;;
        forget-save)      lease_case "$name" single   ForgetSave    CrashDurable ;;
        rewind)           lease_case "$name" single   Rewind        Handoff ;;
        forget-receipt)   lease_case "$name" single   ForgetReceipt CrashDurable ;;
        reply-latest)     lease_case "$name" single   ReplyLatest   OriginalReply ;;
        cancelled-parent) lease_case "$name" blocked  Normal        NoBlockedChildren ;;
        rejudge)          lease_case "$name" single   Rejudge       ResultHistory ;;
        accept-expired)   lease_case "$name" single   AcceptExpired ExpiredFence ;;
        *) echo "Unknown case: $name" >&2; exit 2 ;;
    esac
done
