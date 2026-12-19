#!/usr/bin/env bash
# Check the default suite or named cases. Every execution uses a fresh output
# directory so TLC state files cannot leak between cases.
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
out=$(mktemp -d "$(cd "$1" && pwd)/giv-model-tlc-XXXXXX")
shift
echo "Model checker logs and counterexamples in $out"
source "$here/mutations.sh"

if [[ $# == 0 ]]; then
    mapfile -t cases < <(mutation_names)
else
    cases=("$@")
fi

for name in "${cases[@]}"; do
    module=
    mode=
    target=
    for row in "${mutants[@]}"; do
        read -r row_name row_module row_mode row_target <<< "$row"
        if [[ $row_name == "$name" ]]; then
            module=$row_module
            mode=$row_mode
            target=$row_target
            break
        fi
    done
    if [[ -z $mode ]]; then
        echo "Unknown case: $name" >&2
        exit 2
    fi

    mkdir "$out/$name"
    cat > "$out/$name/case.cfg" <<CFG
SPECIFICATION Spec
CONSTANT Mode = "$mode"
CFG
    if [[ $target == ALL ]]; then
        case "$module" in
            GivGc)
                cat >> "$out/$name/case.cfg" <<'CFG'
INVARIANTS RootsReadable DurableRootsReadable ManifestDurable ReferencedFilesPresent
           CompactionKeepsScanWrites OpenHandleReadable
CFG
                ;;
            GivMetaLog)
                cat >> "$out/$name/case.cfg" <<'CFG'
INVARIANTS AckDurable ReaderCoherent CheckpointPreservesState
CFG
                ;;
            GivExchange)
                cat >> "$out/$name/case.cfg" <<'CFG'
INVARIANTS ContentsConserved NamespaceAllowed JournalCoversIntermediates
           CompletionDurable RecoveryPlanExact
CFG
                ;;
            GivCommit)
                cat >> "$out/$name/case.cfg" <<'CFG'
INVARIANTS VisibleRootsHaveObjects DurableMetaHasObjects
           MetaBatchAtomic AckPublished
CFG
                ;;
        esac
    else
        echo "INVARIANT $target" >> "$out/$name/case.cfg"
    fi

    (
        cd "$out/$name"
        cp "$here/$module.tla" .
        checker=()
        if [[ -n ${TLAV:-} ]]; then
            checker=("$TLAV")
        else
            checker=("$java" -Djava.io.tmpdir="$PWD" -Xmx2g \
                -cp "$TLA2TOOLS" tlc2.TLC)
        fi
        rc=0
        "${checker[@]}" -workers 16 -lncheck final -noGenerateSpecTE \
            -config case.cfg "$module" > tlc.log 2>&1 || rc=$?
        echo "$rc" > exit-code

        if [[ $target == ALL ]]; then
            if [[ $rc == 0 ]] &&
               grep -qF 'Model checking completed. No error has been found.' tlc.log &&
               grep -Eq '^[0-9]+ states generated, [0-9]+ distinct states found, 0 states left on queue\.' tlc.log; then
                printf '%-20s PASS  ' "$name"
                grep -E '^[0-9]+ states generated,' tlc.log
                exit 0
            fi
        elif [[ $rc == 12 ]] &&
             grep -qF "Error: Invariant $target is violated." tlc.log &&
             grep -q '^State 1: ' tlc.log; then
            printf '%-20s CAUGHT %s\n' "$name" "$target"
            exit 0
        fi

        echo "$name unexpected checker result (exit $rc). See $PWD/tlc.log" >&2
        tail -20 tlc.log >&2
        exit 1
    )
done
