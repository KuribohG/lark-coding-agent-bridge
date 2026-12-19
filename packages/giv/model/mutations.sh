# Sourced by check.sh. Each row is: case, module, Mode, expected invariant.
mutants=(
    "normal              GivGc       Normal          ALL"
    "no-fence            GivGc       NoFence         RootsReadable"
    "durable-root        GivGc       NoFence         DurableRootsReadable"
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
    "exchange-namespace  GivExchange ReuseDone       NamespaceAllowed"
    "exchange-journal    GivExchange ForgetJournal   JournalCoversIntermediates"
    "exchange-finish     GivExchange FinishEarly     CompletionDurable"
    "exchange-overwrite  GivExchange Overwrite       ContentsConserved"
    "exchange-done       GivExchange ReuseDone       RecoveryPlanExact"
    "commit-normal       GivCommit   Normal          ALL"
    "commit-meta-first   GivCommit   MetaBeforeSlab  VisibleRootsHaveObjects"
    "commit-durable      GivCommit   MetaBeforeSlab  DurableMetaHasObjects"
    "commit-ack-early    GivCommit   AckBeforeMeta   AckPublished"
    "commit-partial      GivCommit   PartialSync     MetaBatchAtomic"
    "workspace-normal    GivWorkspace Normal        ALL"
    "workspace-early     GivWorkspace PublishBeforePrepared PublishedHasJournal"
    "workspace-head      GivWorkspace HeadBeforeFiles HeadImpliesFiles"
    "workspace-drop      GivWorkspace DropPrepared  PublishedHasJournal"
    "workspace-replay    GivWorkspace ReplayAfterHead NoReplayAfterHead"
    "workspace-publish   GivWorkspace PublishAgain  PublishAtMostOnce"
    "workspace-receipt   GivWorkspace IgnoreReceipt InstallRequiresReceipt"
    "rename-normal       GivRefRename Normal          ALL"
    "rename-journal      GivRefRename PublishBeforeJournal PublishedIntentRetained"
    "rename-remove       GivRefRename RemoveEarly     PublishedIntentRetained"
    "rename-early        GivRefRename AttachEarly     AttachAfterPublish"
    "rename-publish      GivRefRename Republish       PublishAtMostOnce"
    "rename-skip         GivRefRename SkipWorkspace   RecoveryComplete"
    "inventory-normal    GivInventory Normal          ALL"
    "inventory-rename    GivInventory RenameBeforeJournal RenamePrefixJournaled"
    "inventory-unlink    GivInventory UnlinkBeforeForget AuthorizedDeleteRecoverable"
    "inventory-move      GivInventory IgnoreMovement  NoFalseReject"
    "inventory-loss      GivInventory AcceptLoss      NoSilentLoss"
    "root-normal         GivRootPin Normal          ALL"
    "root-fence          GivRootPin NoPublisherFence RootsReadable"
    "root-transaction    GivRootPin NoPublisherFence NoTransactionAcrossFreeze"
    "root-drop           GivRootPin DropCapturedRoots CapturedRootsRetained"
    "rotate-normal       GivRotate  Normal          ALL"
    "rotate-early        GivRotate  PublishEarly    ManifestNamesDurable"
    "rotate-ignore       GivRotate  IgnoreExtra     DurableFilesVisible"
    "rotate-drop-old     GivRotate  DropOld         OldSegmentRetained"
)

mutation_names() {
    local row name
    for row in "${mutants[@]}"; do
        read -r name _ <<< "$row"
        printf '%s\n' "$name"
    done
}

invariants_for() {
    case "$1" in
        GivGc)
            echo "RootsReadable DurableRootsReadable ManifestDurable ReferencedFilesPresent CompactionKeepsScanWrites OpenHandleReadable"
            ;;
        GivMetaLog)
            echo "AckDurable ReaderCoherent CheckpointPreservesState"
            ;;
        GivExchange)
            echo "ContentsConserved NamespaceAllowed JournalCoversIntermediates CompletionDurable RecoveryPlanExact"
            ;;
        GivCommit)
            echo "VisibleRootsHaveObjects DurableMetaHasObjects MetaBatchAtomic AckPublished"
            ;;
        GivWorkspace)
            echo "HeadImpliesFiles PublishedHasJournal PublishAtMostOnce NoReplayAfterHead InstallRequiresReceipt"
            ;;
        GivRefRename)
            echo "AttachAfterPublish PublishedIntentRetained PublishAtMostOnce RecoveryComplete"
            ;;
        GivInventory)
            echo "NoSilentLoss NoFalseReject AuthorizedDeleteRecoverable RenamePrefixJournaled"
            ;;
        GivRootPin)
            echo "RootsReadable CapturedRootsRetained NoTransactionAcrossFreeze"
            ;;
        GivRotate)
            echo "ManifestNamesDurable DurableFilesVisible OldSegmentRetained"
            ;;
        *)
            echo "Unknown model module: $1" >&2
            return 2
            ;;
    esac
}

properties_for() {
    case "$1" in
        GivExchange)
            echo "RecoveryProgress"
            ;;
        GivWorkspace|GivRefRename|GivInventory)
            echo "RecoveryProgress"
            ;;
        GivCommit)
            echo "CommitProgress"
            ;;
        GivMetaLog)
            echo "WriterProgress"
            ;;
        GivRootPin)
            echo "Progress"
            ;;
        *)
            ;;
    esac
}

mutation_plan() {
    local row name module mode target invariant covered seen=" " modules=" "
    for row in "${mutants[@]}"; do
        read -r name module mode target <<< "$row"
        if [[ -z $name || -z $module || -z $mode || -z $target ]]; then
            echo "Invalid mutation row: $row" >&2
            return 2
        fi
        if [[ $seen == *" $name "* ]]; then
            echo "Duplicate mutation case: $name" >&2
            return 2
        fi
        seen+="$name "
        if [[ "$target" != ALL ]] &&
           [[ " $(invariants_for "$module") " != *" $target "* ]]; then
            echo "Mutation $name targets $module/$target, which is not configured" >&2
            return 2
        fi
        if [[ $modules != *" $module "* ]]; then
            modules+="$module "
        fi
    done
    for module in $modules; do
        covered=" "
        for row in "${mutants[@]}"; do
            read -r name row_module mode target <<< "$row"
            if [[ $row_module == "$module" && $target != ALL ]]; then
                covered+="$target "
            fi
        done
        for invariant in $(invariants_for "$module"); do
            if [[ $covered != *" $invariant "* ]]; then
                echo "No negative control exercises $module/$invariant" >&2
                return 2
            fi
        done
    done
}
