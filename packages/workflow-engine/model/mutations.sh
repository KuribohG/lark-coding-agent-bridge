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
pull_properties="$concurrent_properties Answered Replenished Returned Specialist ClaimOnly Quiet Renotify Rotation"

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
           pull pull-race pull-shared pull-one pull-trio pull-journey)
    for row in "${mutants[@]}"; do
        read -r name fault target <<< "$row"
        family=${name%%-*}
        mutation_profile "$family"
        if [[ " ${suite[*]} " == *" $name "* || "$name" == graph-wide ||
              "$name" == pull-stream || "$name" == pull-repair ||
              "$name" == pull-four || "$name" == pull-trio-shared ||
              "$seen" == *" $family/$fault "* || "$fault" == Normal ||
              " $invariants $properties " != *" $target "* ]]; then
            echo "Invalid mutation: $row" >&2
            exit 2
        fi
        suite+=("$name")
        seen+="$family/$fault "
        covered+="$family/$target "
    done
    for family in graph journal concurrent pull; do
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
    local programs=Solo refill=FALSE workers=2
    mutation_profile "${name%%-*}"
    case "$name" in
        graph|journal|concurrent|pull) ;;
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
                concurrent-old-key) commands=OldRequests ;;
                pull-cross-reply|pull-bias) programs=Pair ;;
                pull-any-peer) workers=3; programs=NoChanges ;;
                pull-skip-retry) programs=NoChanges ;;
                pull-prepend|pull-stop-refill) size=4; refill=TRUE ;;
            esac
            if [[ $key != "$name" ]]; then echo "Unknown case: $name" >&2; exit 2; fi
            ;;
    esac
    mkdir "$out/$name"
    {
        echo "SPECIFICATION $spec"
        echo "CONSTANTS Size = $size Fault = \"$fault\""
        if [[ $name == concurrent* || $name == pull* ]]; then echo "          WorkerCount = $workers"; fi
        if [[ $name == concurrent* ]]; then echo "          Commands <- $commands"; fi
        if [[ $name == pull* ]]; then
            echo "          Programs <- $programs Refill = $refill"
            if [[ $name == pull-shared || $name == pull-trio-shared ]]; then echo "          Resource <- SharedResource"; fi
        fi
        if [[ -z $target ]]; then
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
