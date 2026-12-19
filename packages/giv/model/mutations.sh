# Sourced by check.sh. Each row is: case, module, Mode, expected invariant.
mutants=(
    "normal              GivGc       Normal          ALL"
    "no-fence            GivGc       NoFence         RootsReadable"
    "ignore-inflight     GivGc       IgnoreInflight  CompactionKeepsScanWrites"
    "drop-pin            GivGc       DropPin         CompactionKeepsScanWrites"
    "manifest-early      GivGc       ManifestEarly   ManifestDurable"
    "unlink-live         GivGc       UnlinkLive      ReferencedFilesPresent"
    "drop-copy           GivGc       DropCopy        RootsReadable"
    "path-reader         GivGc       PathReader      OpenHandleReadable"
    "meta-normal         GivMetaLog  Normal          ALL"
    "meta-early-ack      GivMetaLog  EarlyAck        AckDurable"
    "meta-partial        GivMetaLog  ApplyPartial    ReaderCoherent"
    "meta-no-reset       GivMetaLog  NoReset         ReaderCoherent"
    "meta-truncate       GivMetaLog  TruncateFirst   CheckpointPreservesState"
    "meta-unready        GivMetaLog  InstallUnready  CheckpointPreservesState"
    "meta-drop           GivMetaLog  CheckpointDrop  AckDurable"
    "exchange-normal     GivExchange Normal          ALL"
    "exchange-journal    GivExchange ForgetJournal   JournalCoversIntermediates"
    "exchange-finish     GivExchange FinishEarly     CompletionDurable"
    "exchange-overwrite  GivExchange Overwrite       ContentsConserved"
    "exchange-done       GivExchange ReuseDone       RecoveryPlanExact"
    "commit-normal       GivCommit   Normal          ALL"
    "commit-meta-first   GivCommit   MetaBeforeSlab  VisibleRootsHaveObjects"
    "commit-ack-early    GivCommit   AckBeforeMeta   AckPublished"
    "commit-partial      GivCommit   PartialSync     MetaBatchAtomic"
)

mutation_names() {
    local row name
    for row in "${mutants[@]}"; do
        read -r name _ <<< "$row"
        printf '%s\n' "$name"
    done
}
