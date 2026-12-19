# Sourced by check.sh. Each row is: case, Mode, invariant expected to catch it.
mutants=(
    "normal              Normal          ALL"
    "no-fence            NoFence         RootsReadable"
    "ignore-inflight     IgnoreInflight  CompactionKeepsScanWrites"
    "drop-pin            DropPin         CompactionKeepsScanWrites"
    "manifest-early      ManifestEarly   ManifestDurable"
    "unlink-live         UnlinkLive      ReferencedFilesPresent"
    "drop-copy           DropCopy        RootsReadable"
    "path-reader         PathReader      OpenHandleReadable"
)

mutation_names() {
    local row name
    for row in "${mutants[@]}"; do
        read -r name _ <<< "$row"
        printf '%s\n' "$name"
    done
}
