# Sourced by check.sh. Declare the contracts separately from their faults.
# A baseline checks the entire contract. Each mutant must falsify its own
# target in isolation, so an unrelated failure cannot hide a missing check.
graph_invariants="Accounted Acyclic InOrder"
graph_properties="Identity SlotHeld Frozen Replacement ExplicitCancel NoLateResult Drain Pickup Progress"
journal_invariants="WholeImage Receipted NoEarlyAck OriginalReply"
journal_properties="Durable ReadOnlyRetry Acknowledged"
concurrent_invariants="Unique Exclusion Coherent"
concurrent_properties="Retained Rewired EditIsolation Durable ReceiptStable SlotSafety GrantOrder Authorized Edited Drained Picked Finished"

writer_invariants=$concurrent_invariants
writer_properties="$concurrent_properties Answered Replenished Returned Specialist"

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
    "writer-double        Double        Unique"
    "writer-overlap       Overlap       Exclusion"
    "writer-torn          Torn          Coherent"
    "writer-discard       Discard       Retained"
    "writer-edge          DropEdge      Rewired"
    "writer-cross-reply   CrossReply    EditIsolation"
    "writer-forget        Forget        Durable"
    "writer-bad-ack       BadAck        ReceiptStable"
    "writer-amnesia       Amnesia       SlotSafety"
    "writer-cut           Cut           GrantOrder"
    "writer-unfence       Unfence       Authorized"
    "writer-bias          Bias          Answered"
    "writer-no-ack        NoAck         Edited"
    "writer-strand        Strand        Drained"
    "writer-bypass        Bypass        Picked"
    "writer-stop-refill   StopRefill    Replenished"
    "writer-front         Front         Returned"
    "writer-greedy        Greedy        Specialist"
    "writer-lose-success  LoseSuccess   Finished"
)

mutation_profile() {
    case "$1" in
        graph)      module=DynamicQueue; invariants=$graph_invariants; properties=$graph_properties ;;
        journal)    module=GraphJournal; invariants=$journal_invariants; properties=$journal_properties ;;
        concurrent) module=ConcurrentQueue; invariants=$concurrent_invariants; properties=$concurrent_properties ;;
        writer)     module=WriterQueue; invariants=$writer_invariants; properties=$writer_properties ;;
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
           writer writer-race writer-shared writer-journey)
    for row in "${mutants[@]}"; do
        read -r name fault target <<< "$row"
        family=${name%%-*}
        mutation_profile "$family"
        if [[ " ${suite[*]} " == *" $name "* || "$name" == graph-wide ||
              "$name" == writer-stream || "$name" == writer-repair ||
              "$seen" == *" $family/$fault "* || "$fault" == Normal ||
              " $invariants $properties " != *" $target "* ]]; then
            echo "Invalid mutation: $row" >&2
            exit 2
        fi
        suite+=("$name")
        seen+="$family/$fault "
        covered+="$family/$target "
    done
    for family in graph journal concurrent writer; do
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
    local programs=Solo refill=FALSE
    mutation_profile "${name%%-*}"
    case "$name" in
        graph|journal|concurrent|writer) ;;
        writer-race) programs=Race ;;
        writer-shared|writer-stream) programs=Pair; size=4; refill=TRUE ;;
        writer-repair) programs=RepairPair; size=4; refill=TRUE ;;
        writer-journey) programs=Race; module=WriterJourney; spec=Journey; target=Unreached; invariants=Unreached ;;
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
                writer-cross-reply|writer-bias) programs=Pair ;;
                writer-stop-refill) size=4; refill=TRUE ;;
            esac
            if [[ $key != "$name" ]]; then echo "Unknown case: $name" >&2; exit 2; fi
            ;;
    esac
    mkdir "$out/$name"
    {
        echo "SPECIFICATION $spec"
        echo "CONSTANTS Size = $size Fault = \"$fault\""
        if [[ $name == concurrent* ]]; then echo "          Commands <- $commands"; fi
        if [[ $name == writer* ]]; then
            echo "          Programs <- $programs Refill = $refill"
            if [[ $name == writer-shared ]]; then echo "          Resource <- SharedResource"; fi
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
