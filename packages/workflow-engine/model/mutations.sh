# Sourced by check.sh. Declare the contracts separately from their faults.
# A baseline checks the entire contract. Each mutant must falsify its own
# target in isolation, so an unrelated failure cannot hide a missing check.
graph_invariants="Accounted Acyclic InOrder"
graph_properties="Identity SlotHeld Frozen Replacement ExplicitCancel NoLateResult Drain Pickup Progress"
journal_invariants="WholeImage Receipted NoEarlyAck OriginalReply"
journal_properties="Durable ReadOnlyRetry Acknowledged"
concurrent_invariants="Unique Exclusion Coherent"
concurrent_properties="Retained Rewired EditIsolation Durable ReceiptStable SlotSafety GrantOrder Authorized Edited Drained Picked Finished"

pull_invariants=$concurrent_invariants
pull_properties="$concurrent_properties Answered Replenished Returned Specialist ClaimOnly Quiet Renotify Rotation Reentry RetryOrder RetryState"

# The focused models also run their parents' safety checks. Only new
# obligations need their own negative control in the matrix below.
roster_invariants="MembershipOK"
roster_properties="Authority Served Rotates Completes Contacted"
lineage_invariants="Exact"
lineage_properties="Finishable"
priority_properties="Preferred Debt Picked Finished"
combined_invariants="Linked Exclusive"
stalled_properties="IndependentPickup JustifiedEmpty"
cross_invariants="Exclusive"
cross_properties="Protected Fence Finish Refill"
failure_invariants="Isolated LossReady ConfirmationReady HostReady PollReady SettlementReady"
agent_invariants="$failure_invariants ReplayReady"
agent_properties="Journal AtomicExit NoDeadCredit Reported Reclaimed Handoff Recovered AllDown"
staff_invariants="PositionsOK DemandOK ReplayReady AdmissionReady AlertReady"
staff_properties="StaffHistory NoAlias QualifiedResult AlertHistory Escalated Restaffed Exhausted Resumed"
combined_properties="HistoryOK RankEdit Protected Priority QuietPool Pickup Turns Finish Chain Progress RetryState WakeCoverage WakeResolved JustifiedEmpty WorkerEvidence"

# Case, model fault, expected target.
mutants=(
    "graph-drop          Drop          Accounted"
    "graph-cycle         Cycle         Acyclic"
    "graph-not-ready     IgnoreNeeds   InOrder"
    "graph-live-edit     EditActive    Frozen"
    "graph-reuse         ReuseSlot     SlotHeld"
    "graph-forget        Forget        Identity"
    "graph-missing-edge  MissingEdge   Replacement"
    "graph-cascade       Cascade       ExplicitCancel"
    "graph-late          Late          NoLateResult"
    "graph-no-drain      NoDrain       Drain"
    "graph-bypass        Bypass        Pickup"
    "graph-forever       Forever       Progress"
    "journal-marker      EarlyMarker   WholeImage"
    "journal-ticket      NoReceipt     Receipted"
    "journal-promote     Promote       Durable"
    "journal-rollback    Rollback      Durable"
    "journal-reapply     ReplayWrite   ReadOnlyRetry"
    "journal-early       EarlyReply    NoEarlyAck"
    "journal-latest      Latest        OriginalReply"
    "journal-wait        WaitForAck    Acknowledged"
    "concurrent-duplicate StaleOffer    Unique"
    "concurrent-overlap   Overlap       Exclusion"
    "concurrent-stale     StaleNeeds    Coherent"
    "concurrent-torn      Torn          Coherent"
    "concurrent-discard   Discard       Retained"
    "concurrent-edge      DropEdge      Rewired"
    "concurrent-overwrite Overwrite     EditIsolation"
    "concurrent-refuse    Refuse        EditIsolation"
    "concurrent-old-key   OldKey        EditIsolation"
    "concurrent-amnesia   Amnesia       SlotSafety"
    "concurrent-early     EarlyFree     SlotSafety"
    "concurrent-cut       Cut           GrantOrder"
    "concurrent-promote   Promote       Durable"
    "concurrent-forget    Forget        Durable"
    "concurrent-clobber   Clobber       ReceiptStable"
    "concurrent-late      Late          Authorized"
    "concurrent-unfence   Unfence       Authorized"
    "concurrent-spin      Spin          Edited"
    "concurrent-strand    Strand        Drained"
    "concurrent-bypass    Bypass        Picked"
    "concurrent-fail      Fail          Finished"
    "pull-any-peer        AnyPeer       Rotation"
    "pull-skip-retry      SkipRetry     Renotify"
    "pull-partial         Partial       Renotify"
    "pull-prepend         Prepend       EditIsolation"
    "pull-instant         Instant       SlotSafety"
    "roster-eager         Eager         Served"
    "roster-ghost         Ghost         MembershipOK"
    "roster-rejoin        Rejoin        Authority"
    "roster-no-scan       NoScan        Contacted"
    "roster-greedy        Greedy        Rotates"
    "roster-lose-success  LoseSuccess   Completes"
    "lineage-forget       ForgetNeeds   Exact"
    "lineage-stale        OldCancel     Finishable"
    "cross-early          EarlyStop     Exclusive"
    "cross-priority       IgnoreDebt    Protected"
    "cross-late           AcceptLate    Fence"
    "cross-hidden         HideBusy      Finish"
    "cross-hog            KeepSlot      Refill"
    "stalled-any           AnySpare      IndependentPickup"
    "stalled-local         LocalSpare    IndependentPickup"
    "stalled-serial        SerialSpare   JustifiedEmpty"
    "agent-transient       Transient     Journal"
    "agent-duplicate       Duplicate     Journal"
    "agent-forget          Forget        Journal"
    "agent-job             WrongJob      Journal"
    "agent-no-signal       NoSignal      Journal"
    "agent-offline-loss    OnlineOnly    LossReady"
    "agent-no-peer         RequirePeer   ConfirmationReady"
    "agent-wait-loss       WaitLoss      HostReady"
    "agent-no-wake         NoWake        HostReady"
    "agent-no-poll         NoPoll        PollReady"
    "agent-no-timeout      NoTimeout     PollReady"
    "agent-no-stop         NoStop        SettlementReady"
    "agent-no-success      NoSuccess     SettlementReady"
    "agent-no-collection   NoCollection  SettlementReady"
    "agent-no-replay       ReserveOnly   ReplayReady"
    "agent-split           SplitExit     AtomicExit"
    "agent-revive          Revive        Isolated"
    "agent-absent          Absent        Reported"
    "agent-wait            WaitAgent     Reclaimed"
    "agent-credit          Unfence       NoDeadCredit"
    "agent-skip            WaitPeer      Handoff"
    "agent-requeue         LoseSuccess   Recovered"
    "agent-strand          Strand        AllDown"
    "staff-stale           StaleSignal   DemandOK"
    "staff-away            Away          DemandOK"
    "staff-partial         AnyVacancy    DemandOK"
    "staff-drop            Drop          PositionsOK"
    "staff-amnesia         Amnesia       StaffHistory"
    "staff-bypass          Bypass        PositionsOK"
    "staff-duplicate       Reuse         StaffHistory"
    "staff-busy            WaitIdle      AdmissionReady"
    "staff-away-alert      MuteAway      AlertReady"
    "staff-after-report    InFlightOnly  ReplayReady"
    "staff-overwrite       Overwrite     NoAlias"
    "staff-alias           Alias         NoAlias"
    "staff-pretend         Pretend       QualifiedResult"
    "staff-speculate       Speculate     AlertHistory"
    "staff-version         LossClock     AlertHistory"
    "staff-old-warning     AnyWarning    Escalated"
    "staff-absent          WaitPresent   Escalated"
    "staff-repeat          Repeat        AlertHistory"
    "staff-forget          ForgetAlert   AlertHistory"
    "staff-mute            Mute          Escalated"
    "staff-wait            WaitDrain     Restaffed"
    "staff-once            FirstOnly     Restaffed"
    "staff-strand          Strand        Exhausted"
    "staff-requeue         LoseSuccess   Resumed"
    "combined-miss-peers   MissPeers     WorkerEvidence"
    "combined-revoke-peers RevokePeers   WorkerEvidence"
    "combined-omit         Omit          WakeCoverage"
    "combined-defer        Defer         WakeResolved"
    "combined-reserve      ReservePeer   JustifiedEmpty"
    "combined-forget-turn  ForgetTurn    RetryState"
    "combined-inherit      Inherit       RetryState"
    "combined-switch       Switch        Pickup"
    "combined-passive      Passive       Pickup"
    "combined-edit-spin    EditSpin      QuietPool"
    "combined-reset        Reset         RankEdit"
    "combined-short        Short         Linked"
    "combined-cascade      Cascade       HistoryOK"
    "combined-leak         Leak          Protected"
    "combined-local        Local         Priority"
    "combined-skip         SkipHead      Protected"
    "combined-first-free   FirstFree     Pickup"
    "combined-skip-busy    SkipBusy      Turns"
    "combined-early        Early         Exclusive"
    "combined-stale        Stale         Linked"
    "combined-spin         Spin          QuietPool"
    "combined-churn        Churn         Pickup"
    "combined-greedy       Greedy        Turns"
    "combined-lost         LoseSuccess   Finish"
    "combined-blocked      Blocked       Chain"
    "combined-refill       StopRefill    Progress"
    "priority-sticky      Sticky        Debt"
    "priority-strict      Strict        Picked"
    "priority-forget      Forget        Picked"
    "priority-no-drain    NoDrain       Picked"
    "priority-ignore      NoPriority    Preferred"
    "priority-first       FirstOnly     Preferred"
    "priority-greedy      Greedy        Finished"
    "pull-forget-turn     ForgetTurn    RetryState"
    "pull-reverse         Reverse       RetryOrder"
    "pull-warm            Warm          Reentry"
    "pull-auto            Auto          ClaimOnly"
    "pull-wait-peer       WaitPeer      Picked"
    "pull-lost-wake       NoRetry       Renotify"
    "pull-spin            Spin          Quiet"
    "pull-double          Double        Unique"
    "pull-overlap         Overlap       Exclusion"
    "pull-torn            Torn          Coherent"
    "pull-discard         Discard       Retained"
    "pull-edge            DropEdge      Rewired"
    "pull-cross-reply     CrossReply    EditIsolation"
    "pull-forget          Forget        Durable"
    "pull-bad-ack         BadAck        ReceiptStable"
    "pull-amnesia         Amnesia       SlotSafety"
    "pull-cut             Cut           GrantOrder"
    "pull-unfence         Unfence       Authorized"
    "pull-bias            Bias          Answered"
    "pull-no-ack          NoAck         Edited"
    "pull-strand          Strand        Drained"
    "pull-bypass          Bypass        Picked"
    "pull-stop-refill     StopRefill    Replenished"
    "pull-front           Front         Returned"
    "pull-greedy          Greedy        Specialist"
    "pull-lose-success    LoseSuccess   Finished"
)

mutation_profile() {
    case "$1" in
        graph)      module=DynamicQueue; invariants=$graph_invariants; properties=$graph_properties ;;
        journal)    module=GraphJournal; invariants=$journal_invariants; properties=$journal_properties ;;
        concurrent) module=ConcurrentQueue; invariants=$concurrent_invariants; properties=$concurrent_properties ;;
        pull)     module=PullQueue; invariants=$pull_invariants; properties=$pull_properties ;;
        roster)   module=RosterPull; invariants=$roster_invariants; properties=$roster_properties ;;
        lineage)  module=LineageQueue; invariants=$lineage_invariants; properties=$lineage_properties ;;
        combined) module=CombinedQueue; invariants=$combined_invariants; properties=$combined_properties ;;
        cross) module=CrossQueue; invariants=$cross_invariants; properties=$cross_properties ;;
        stalled) module=StalledQueue; invariants=""; properties=$stalled_properties ;;
        staff) module=AgentStaffing; invariants=$staff_invariants; properties=$staff_properties ;;
        agent) module=AgentFailure; invariants=$agent_invariants; properties=$agent_properties ;;
        priority) module=PriorityQueue; invariants=""; properties=$priority_properties ;;
        *) echo "Unknown model family: $1" >&2; exit 2 ;;
    esac
}

mutation_plan() {
    local row name family fault target module invariants properties
    local covered=" " seen=" "
    suite=(graph journal journal-journey concurrent concurrent-repair
           concurrent-wide concurrent-repair-wide concurrent-journey
           concurrent-cancel concurrent-obsolete concurrent-arrivals
           concurrent-cancel-first concurrent-empty
           pull pull-race pull-shared pull-one pull-trio pull-journey
           roster roster-trio lineage lineage-diamond lineage-journey
           priority priority-background priority-retry priority-chain
           combined combined-split combined-fifo combined-child combined-live combined-journey
           cross stalled stalled-pair stalled-apart agent agent-solo agent-journey staff staff-pair staff-gap staff-journey)
    for row in "${mutants[@]}"; do
        read -r name fault target <<< "$row"
        family=${name%%-*}
        mutation_profile "$family"
        if [[ " ${suite[*]} " == *" $name "* || "$name" == graph-wide ||
              "$name" == pull-stream || "$name" == pull-repair ||
              "$name" == pull-four || "$name" == pull-trio-shared ||
              "$name" == staff-chain || "$name" == staff-pool ||
              "$name" == agent-live || "$name" == agent-trio ||
              "$name" == combined-fifo-wide || "$name" == combined-mixed ||
              "$name" == combined-evolve || "$name" == combined-evolve-all || "$name" == combined-recovery ||
              "$name" == combined-unlocked || "$name" == combined-contended || "$name" == combined-four ||
              "$name" == combined-wide || "$name" == combined-trio || "$name" == combined-stress ||
              "$seen" == *" $family/$fault "* || "$fault" == Normal ||
              " $invariants $properties " != *" $target "* ]]; then
            echo "Invalid mutation: $row" >&2
            exit 2
        fi
        suite+=("$name")
        seen+="$family/$fault "
        covered+="$family/$target "
    done
    for family in graph journal concurrent pull roster lineage priority combined cross stalled agent staff; do
        mutation_profile "$family"
        for target in $invariants $properties; do
            if [[ $covered != *" $family/$target "* ]]; then
                echo "No mutation exercises $family/$target" >&2
                exit 2
            fi
        done
    done
}

evolution_case() {
    local name=$1 size=3 commands=Forward fault=Normal spec=Spec target= row key module invariants properties
    local programs=Solo refill=FALSE workers=2 family=${1%%-*}
    local membership=Fair mode=Normal policy=Fair preference=Fair
    local seats=1 qualified="{2}"
    local urgent="Urgent <- Streams" override=
    local uses=BothSides requires=Empty pool=1,2,3 jobs=1,2,3 streams=2,3
    mutation_profile "$family"
    case "$name" in
        graph|journal|concurrent|pull|roster|lineage|priority|priority-background|priority-retry|priority-chain) ;;
        combined|combined-split|cross|stalled|stalled-pair|stalled-apart) ;;
        staff|agent) ;;
        staff-pair) seats=2 ;;
        staff-gap) qualified="{}" ;;
        staff-chain) workers=3; qualified="{3}" ;;
        staff-pool) workers=3; seats=2; qualified="{1,3}" ;;
        staff-journey)
            workers=3; qualified="{1,3}"; module=StaffingJourney
            spec=Journey; target=NoJourney; invariants=NoJourney ;;
        agent-solo) workers=1 ;;
        agent-journey) target=Unreached; invariants=Unreached ;;
        agent-live) urgent="Urgent = {} Editable <- OneStream" ;;
        agent-trio) workers=3 ;;
        combined-fifo) urgent="Urgent = {}" ;;
        combined-child) urgent="Urgent = {2}" ;;
        combined-fifo-wide) size=5; urgent="Urgent = {}" ;;
        combined-mixed) size=5; urgent="Urgent = {3}" ;;
        combined-live|combined-four|combined-unlocked)
            urgent="Urgent = {} Editable <- OneStream"
            case "$name" in
                combined-four) workers=4 ;;
                combined-unlocked) workers=3 ;;
            esac ;;
        combined-contended) size=5; urgent="Urgent = {} Editable <- Streams" ;;
        combined-evolve|combined-recovery)
            size=5; urgent="Urgent = {} Editable <- OneStream Streams <- OneStream"
            if [[ $name == combined-recovery ]]; then
                module=CombinedJourney; spec=Recovery; target=Unreached; invariants=Unreached
            fi ;;
        combined-evolve-all) size=5; urgent="Urgent = {} Editable <- Keys Streams <- OneStream" ;;
        combined-trio) workers=3 ;;
        combined-wide) size=5 ;;
        combined-stress) workers=3; size=5 ;;
        combined-journey) module=CombinedJourney; spec=Journey; target=Unreached; invariants=Unreached ;;
        roster-trio) workers=3 ;;
        lineage-diamond) size=6 ;;
        lineage-journey) module=LineageJourney; spec=Journey; target=Unreached; invariants=Unreached ;;
        pull-race) programs=Race ;;
        pull-one) workers=1 ;;
        pull-trio) workers=3 ;;
        pull-four) workers=4; programs=NoChanges ;;
        pull-trio-shared) workers=3; programs=Pair; size=4; refill=TRUE ;;
        pull-shared|pull-stream) programs=Pair; size=4; refill=TRUE ;;
        pull-repair) programs=RepairPair; size=4; refill=TRUE ;;
        pull-journey) programs=Race; module=PullJourney; spec=Journey; target=Unreached; invariants=Unreached ;;
        graph-wide|concurrent-wide) size=4 ;;
        concurrent-repair) commands=Repair ;;
        concurrent-repair-wide) size=4; commands=Repair ;;
        concurrent-cancel) commands=CancelOnly ;;
        concurrent-obsolete) commands=OldRequests ;;
        concurrent-arrivals) size=4; commands=LateAdd ;;
        concurrent-cancel-first) commands=CancelFirst ;;
        concurrent-empty) commands=NoEdits ;;
        concurrent-journey) size=4; module=ConcurrentJourney; spec=Journey; target=Unreached; invariants=Unreached ;;
        journal-journey) module=JournalJourney; spec=Journey; target=Unreached; invariants=Unreached ;;
        *)
            for row in "${mutants[@]}"; do
                read -r key fault target <<< "$row"
                if [[ $key == "$name" ]]; then break; fi
            done
            case "$name" in
                staff-duplicate|staff-once) workers=3; qualified="{3}" ;;
                staff-partial) seats=2 ;;
                staff-version|staff-old-warning|staff-away-alert) qualified="{}" ;;
                staff-speculate) qualified="{1,2}" ;;
                agent-transient|agent-forget|agent-job|agent-no-signal|agent-revive|agent-absent|agent-wait|agent-credit|agent-strand)
                    workers=1 ;;
                concurrent-old-key) commands=OldRequests ;;
                pull-cross-reply|pull-bias) programs=Pair ;;
                combined-switch|combined-passive|combined-edit-spin|combined-reset)
                    urgent="Urgent = {} Editable <- OneStream" ;;
                combined-short) size=5; urgent="Urgent = {} Editable <- OneStream Streams <- OneStream" ;;
                combined-first-free) size=5; urgent="Urgent = {}" ;;
                combined-leak|combined-skip-busy) urgent="Urgent = {}" ;;
                pull-any-peer|pull-reverse) workers=3; programs=NoChanges ;;
                pull-skip-retry) programs=NoChanges ;;
                pull-prepend|pull-stop-refill) size=4; refill=TRUE ;;
            esac
            if [[ $key != "$name" ]]; then echo "Unknown case: $name" >&2; exit 2; fi
            ;;
    esac
    case "$family" in
        staff|agent)
            size=4; uses=Both
            if [[ $module != StaffingJourney ]]; then spec=SwarmSpec; fi
            if [[ $family == staff ]]; then
                invariants="$invariants $failure_invariants"
                properties="$properties AtomicExit NoDeadCredit Reclaimed Pickup Progress"
            else
                seats=$workers
                properties="$properties NoAlias"
            fi
            case "$fault" in
                Normal|Unfence|WaitPeer|LoseSuccess|Strand) mode=$fault ;;
                OnlineOnly|RequirePeer|WaitIdle|MuteAway|WaitLoss|NoWake|NoPoll|NoTimeout|NoStop|NoSuccess|NoCollection)
                    override=SwarmStep ;;
                Transient) override=Evidence ;;
                Duplicate|Absent) override=CanRetire ;;
                WrongJob|NoSignal) override=FailureEvent ;;
                SplitExit) override=Detach ;;
                Revive|Bypass) override=AllowedBack ;;
                WaitAgent) override=Stop ;;
                Forget|Amnesia|ForgetAlert) override=KeepHistory ;;
                StaleSignal|Away|AnyVacancy) override=NeedsStaff ;;
                Drop) override=Tickets ;;
                Reuse|WaitDrain|FirstOnly) override=CanAdmit ;;
                Alias|ReserveOnly|InFlightOnly|Overwrite) override=LateReport ;;
                Pretend) override=SkillRespected ;;
                Speculate|WaitPresent) override=NoExpert ;;
                AnyWarning) override=Warned ;;
                LossClock) override=Revision ;;
                Repeat|Mute) override=WarningDue ;;
                *) echo "Unknown swarm fault: $fault" >&2; exit 2 ;;
            esac
            if [[ -n $override ]]; then module=SwarmFaults; fi
            invariants="$invariants $combined_invariants MembershipOK Unique Coherent"
            properties="$properties HistoryOK Authority WorkerEvidence Durable Reentry ClaimOnly RetryOrder RetryState"
            properties="$properties Authorized Returned SlotSafety Rewired Protected Priority JustifiedEmpty RankEdit"
            ;;
        stalled)
            spec=Steady; size=5; workers=3; uses=Split; urgent="Urgent = {}"
            case "$name" in
                stalled-pair|stalled-any) workers=2 ;;
                stalled-apart|stalled-serial) uses=Apart ;;
            esac
            [[ $fault == Normal ]] || policy=$fault
            invariants="$combined_invariants MembershipOK Unique Coherent"
            properties="$properties Protected Authority SlotSafety WorkerEvidence RetryOrder Returned"
            ;;
        combined)
            [[ $size == 5 ]] || size=4
            case "$name" in
                combined-split|combined-skip|combined-revoke-peers) uses=Split ;;
                combined-unlocked) uses=NoLocks ;;
                combined-contended) uses=Contended ;;
                *) uses=Both ;;
            esac
            case "$fault" in
                Greedy|LoseSuccess|StopRefill|Spin|SkipBusy) mode=$fault ;;
                Normal) ;;
                *) policy=$fault ;;
            esac
            if [[ $module != CombinedJourney ]]; then
                spec=Run
                invariants="$invariants MembershipOK Unique Coherent"
                properties="$properties StartsClear Authority Durable Reentry RetryOrder ClaimOnly Authorized Returned SlotSafety Drained Rewired"
            fi
            ;;
        roster)
            spec=Live
            case "$fault" in
                Greedy|LoseSuccess) mode=$fault ;;
                Normal) ;;
                *) membership=$fault ;;
            esac
            invariants="$invariants $concurrent_invariants"
            properties="$properties Durable Reentry RetryOrder RetryState ClaimOnly Authorized Returned SlotSafety Drained WorkerEvidence"
            ;;
        lineage)
            [[ $size == 6 ]] || size=5
            if [[ $spec != Journey ]]; then
                spec=Run
                invariants="$invariants $graph_invariants"
                properties="$properties $graph_properties"
            fi
            ;;
        priority)
            spec=Run
            case "$fault" in
                Greedy|NoDrain) policy=$fault ;;
                Normal) ;;
                *) preference=$fault ;;
            esac
            case "$name" in
                priority-background|priority-forget) uses=Background ;;
                priority-chain|priority-retry|priority-first)
                    pool=1,2; jobs=1,2,3,4; streams=3,4; uses=Empty
                    if [[ $name == priority-chain ]]; then uses=Shared; requires=Chain; fi ;;
            esac
            invariants="Representation Conservation Exclusion"
            properties="$properties StartsClear LegalHistory Drain"
            ;;
    esac
    mkdir "$out/$name"
    {
        echo "SPECIFICATION $spec"
        case "$family" in
            cross) echo "CONSTANT Fault = \"$fault\"" ;;
            combined|stalled|agent|staff)
                echo "CONSTANTS Size = $size WorkerCount = $workers Programs <- NoChanges Refill = TRUE"
                echo "          Membership = \"Fair\" Fault = \"$mode\" Uses <- $uses Policy = \"$policy\" $urgent"
                if [[ $family == agent || $family == staff ]]; then echo "          Silent = {1}"; fi
                case "$family" in
                    agent) echo "          Seats = $seats Qualified <- Workers" ;;
                    staff) echo "          Seats = $seats Qualified = $qualified" ;;
                esac
                if [[ -n $override ]]; then echo "          $override <- $fault"; fi ;;
            roster)
                echo "CONSTANTS Size = 3 WorkerCount = $workers Programs <- NoChanges Refill = FALSE"
                echo "          Fault = \"$mode\" Membership = \"$membership\"" ;;
            lineage)
                echo "CONSTANTS Size = $size Fault = \"Normal\" Damage = \"$fault\"" ;;
            priority)
                echo "CONSTANTS Jobs = {$jobs} Streams = {$streams} Workers = {$pool}"
                echo "          Uses <- $uses Requires <- $requires Eligible <- All CanFinish <- Specialists"
                echo "          Policy = \"$policy\" Preference = \"$preference\"" ;;
            *)
                echo "CONSTANTS Size = $size Fault = \"$fault\""
                if [[ $family == concurrent || $family == pull ]]; then echo "          WorkerCount = $workers"; fi
                if [[ $family == concurrent ]]; then echo "          Commands <- $commands"; fi
                if [[ $family == pull ]]; then
                    echo "          Programs <- $programs Refill = $refill"
                    if [[ $name == pull-shared || $name == pull-trio-shared ]]; then echo "          Resource <- SharedResource"; fi
                fi ;;
        esac
        if [[ -z $target ]]; then
            case "$family" in
                pull|roster|combined|agent|staff) properties="$properties RetryStartsClear" ;;
            esac
            echo "INVARIANTS $invariants"
            echo "PROPERTIES $properties"
        elif [[ " $invariants " == *" $target "* ]]; then
            echo "INVARIANT $target"
        else
            echo "PROPERTY $target"
        fi
    } > "$out/$name/case.cfg"
    check "$name" "$module" "$target"
    if [[ $fault != Normal ]]; then
        printf '%s\t%s\t%s\t%s\n' "$name" "$module" "$fault" "$target" >> "$out/detected.tsv"
    fi
}
