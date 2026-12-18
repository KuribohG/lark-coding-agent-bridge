# Sourced by check.sh. Declare the contracts separately from their faults.
# A baseline checks the entire contract. Each mutant must falsify its own
# target in isolation, so an unrelated failure cannot hide a missing check.
graph_invariants="Accounted Acyclic InOrder"
graph_properties="Identity SlotHeld Frozen Replacement ExplicitCancel NoLateResult Drain Pickup Progress"
journal_invariants="WholeImage Receipted NoEarlyAck OriginalReply"
journal_properties="Durable ReadOnlyRetry Acknowledged"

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
)

mutation_profile() {
    case "$1" in
        graph)   module=DynamicQueue; invariants=$graph_invariants; properties=$graph_properties ;;
        journal) module=GraphJournal; invariants=$journal_invariants; properties=$journal_properties ;;
        *) echo "Unknown model family: $1" >&2; exit 2 ;;
    esac
}

mutation_plan() {
    local row name family fault target module invariants properties
    local covered=" " seen=" "
    suite=(graph journal journal-journey)
    for row in "${mutants[@]}"; do
        read -r name fault target <<< "$row"
        family=${name%%-*}
        mutation_profile "$family"
        if [[ " ${suite[*]} " == *" $name "* || "$name" == graph-wide ||
              "$seen" == *" $family/$fault "* || "$fault" == Normal ||
              " $invariants $properties " != *" $target "* ]]; then
            echo "Invalid mutation: $row" >&2
            exit 2
        fi
        suite+=("$name")
        seen+="$family/$fault "
        covered+="$family/$target "
    done
    for family in graph journal; do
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
    local name=$1 size=3 fault=Normal spec=Spec target= row key module invariants properties
    mutation_profile "${name%%-*}"
    case "$name" in
        graph|journal) ;;
        graph-wide) size=4 ;;
        journal-journey) module=JournalJourney; spec=Journey; target=Unreached; invariants=Unreached ;;
        *)
            for row in "${mutants[@]}"; do
                read -r key fault target <<< "$row"
                if [[ $key == "$name" ]]; then break; fi
            done
            if [[ $key != "$name" ]]; then echo "Unknown case: $name" >&2; exit 2; fi
            ;;
    esac
    mkdir "$out/$name"
    {
        echo "SPECIFICATION $spec"
        echo "CONSTANTS Size = $size Fault = \"$fault\""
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
