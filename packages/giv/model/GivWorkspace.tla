---------------------------- MODULE GivWorkspace ----------------------------
\* Publication and recovery of a workspace base together with a repository
\* change. The model follows src/setbase.rs and src/transaction.rs:
\*
\*   prepared intent -> MetaStore receipt -> pending intent
\*   -> install upper files -> sync files -> save meta generation
\*   -> remove pending intent -> installed receipt
\*
\* Installation is intentionally idempotent and replayable. Repository
\* publication is not: recovery must never publish the same change twice.
\* The generation stored in meta.json is the cutoff that prevents a crash after
\* head publication from replaying a destructive reset over later edits.
EXTENDS Naturals

CONSTANT Mode
ASSUME Mode \in {
    "Normal",
    "PublishBeforePrepared",
    "HeadBeforeFiles",
    "DropPrepared",
    "ReplayAfterHead",
    "PublishAgain",
    "IgnoreReceipt"
}

VARIABLES
    receipt, publishCount,
    journalVisible, journalDurable,
    filesVisible, filesDurable,
    headVisible, headDurable,
    phase, replayedAfterHead, unconfirmedInstalled

vars == <<
    receipt, publishCount,
    journalVisible, journalDurable,
    filesVisible, filesDurable,
    headVisible, headDurable,
    phase, replayedAfterHead, unconfirmedInstalled
>>

Init ==
    /\ receipt = FALSE
    /\ publishCount = 0
    /\ journalVisible = "none"
    /\ journalDurable = "none"
    /\ filesVisible = FALSE
    /\ filesDurable = FALSE
    /\ headVisible = FALSE
    /\ headDurable = FALSE
    /\ phase = "running"
    /\ replayedAfterHead = FALSE
    /\ unconfirmedInstalled = FALSE

\* transaction::prepare writes complete prepared.json and fsyncs its directory.
Prepare ==
    /\ phase = "running"
    /\ ~receipt
    /\ journalDurable = "none"
    /\ journalVisible' = "prepared"
    /\ journalDurable' = "prepared"
    /\ UNCHANGED <<
        receipt, publishCount, filesVisible, filesDurable,
        headVisible, headDurable, phase,
        replayedAfterHead, unconfirmedInstalled
        >>

\* The repository change and its receipt are one durable MetaStore batch.
\* PublishBeforePrepared removes the separate-journal prerequisite.
Publish ==
    /\ phase = "running"
    /\ ~receipt
    /\ (journalDurable = "prepared" \/
        Mode = "PublishBeforePrepared")
    /\ receipt' = TRUE
    /\ publishCount' = publishCount + 1
    /\ UNCHANGED <<
        journalVisible, journalDurable, filesVisible, filesDurable,
        headVisible, headDurable, phase,
        replayedAfterHead, unconfirmedInstalled
        >>

\* promote() atomically renames prepared.json to pending.json. The rename is
\* visible before its parent-directory fsync; a crash may therefore expose
\* either durable name, both of which identify the same verified plan.
PromoteVisible ==
    /\ phase \in {"running", "crashed"}
    /\ receipt
    /\ journalDurable = "prepared"
    /\ journalVisible = "prepared"
    /\ journalVisible' = "pending"
    /\ UNCHANGED <<
        receipt, publishCount, journalDurable,
        filesVisible, filesDurable, headVisible, headDurable,
        phase, replayedAfterHead, unconfirmedInstalled
        >>

SyncPromotion ==
    /\ phase \in {"running", "crashed"}
    /\ journalDurable = "prepared"
    /\ journalVisible = "pending"
    /\ journalDurable' = "pending"
    /\ UNCHANGED <<
        receipt, publishCount, journalVisible,
        filesVisible, filesDurable, headVisible, headDurable,
        phase, replayedAfterHead, unconfirmedInstalled
        >>

\* An unpublished prepared intent may be discarded after a definite publish
\* failure. IgnoreReceipt instead installs it without repository publication.
DiscardUnpublished ==
    /\ phase \in {"running", "crashed"}
    /\ ~receipt
    /\ journalDurable = "prepared"
    /\ journalVisible \in {"none", "prepared", "pending"}
    /\ journalVisible' = "none"
    /\ journalDurable' = "none"
    /\ phase' = "done"
    /\ UNCHANGED <<
        receipt, publishCount, filesVisible, filesDurable,
        headVisible, headDurable,
        replayedAfterHead, unconfirmedInstalled
        >>

AbortIdle ==
    /\ phase = "crashed"
    /\ ~receipt
    /\ journalDurable = "none"
    /\ ~headDurable
    /\ phase' = "done"
    /\ UNCHANGED <<
        receipt, publishCount, journalVisible, journalDurable,
        filesVisible, filesDurable, headVisible, headDurable,
        replayedAfterHead, unconfirmedInstalled
        >>

\* A workspace installation changes files before publishing the new base in
\* meta.json. Files may replay, but repository publication cannot.
InstallFiles ==
    /\ phase \in {"running", "crashed"}
    /\ journalVisible = "pending"
    /\ journalDurable = "pending"
    /\ ~headDurable
    /\ ~filesVisible
    /\ (receipt \/ Mode = "IgnoreReceipt")
    /\ filesVisible' = TRUE
    /\ unconfirmedInstalled' =
        (unconfirmedInstalled \/ (~receipt /\ Mode = "IgnoreReceipt"))
    /\ UNCHANGED <<
        receipt, publishCount, journalVisible, journalDurable,
        filesDurable, headVisible, headDurable, phase, replayedAfterHead
        >>

\* Directory and file syncs complete before save_head().
SyncFiles ==
    /\ phase \in {"running", "crashed"}
    /\ filesVisible
    /\ ~filesDurable
    /\ filesDurable' = TRUE
    /\ UNCHANGED <<
        receipt, publishCount, journalVisible, journalDurable,
        filesVisible, headVisible, headDurable, phase,
        replayedAfterHead, unconfirmedInstalled
        >>

\* save_head() atomically replaces meta.json. HeadBeforeFiles permits the
\* visible update while the installed files are still volatile.
SaveHeadVisible ==
    /\ phase \in {"running", "crashed"}
    /\ journalDurable = "pending"
    /\ receipt
    /\ filesVisible
    /\ ~headVisible
    /\ (filesDurable \/ Mode = "HeadBeforeFiles")
    /\ headVisible' = TRUE
    /\ UNCHANGED <<
        receipt, publishCount, journalVisible, journalDurable,
        filesVisible, filesDurable, headDurable, phase,
        replayedAfterHead, unconfirmedInstalled
        >>

SyncHead ==
    /\ phase \in {"running", "crashed"}
    /\ headVisible
    /\ ~headDurable
    /\ (filesDurable \/ Mode = "HeadBeforeFiles")
    /\ headDurable' = TRUE
    /\ UNCHANGED <<
        receipt, publishCount, journalVisible, journalDurable,
        filesVisible, filesDurable, headVisible, phase,
        replayedAfterHead, unconfirmedInstalled
        >>

\* Once the new generation is durable, removing pending.json is crash-safe:
\* a crash before directory sync restores pending.json and recovery observes
\* the advanced generation instead of replaying the installation.
RemovePendingVisible ==
    /\ phase \in {"running", "crashed"}
    /\ journalDurable = "pending"
    /\ journalVisible = "pending"
    /\ headDurable
    /\ journalVisible' = "none"
    /\ UNCHANGED <<
        receipt, publishCount, journalDurable,
        filesVisible, filesDurable, headVisible, headDurable,
        phase, replayedAfterHead, unconfirmedInstalled
        >>

SyncRemoval ==
    /\ phase \in {"running", "crashed"}
    /\ journalDurable = "pending"
    /\ journalVisible = "none"
    /\ journalDurable' = "none"
    /\ UNCHANGED <<
        receipt, publishCount, journalVisible,
        filesVisible, filesDurable, headVisible, headDurable,
        phase, replayedAfterHead, unconfirmedInstalled
        >>

Finish ==
    /\ phase \in {"running", "crashed"}
    /\ journalVisible = "none"
    /\ journalDurable = "none"
    /\ headDurable
    /\ phase' = "done"
    /\ UNCHANGED <<
        receipt, publishCount, journalVisible, journalDurable,
        filesVisible, filesDurable,
        headVisible, headDurable,
        replayedAfterHead, unconfirmedInstalled
        >>

\* Recovery may not repeat repository publication.
RecoverPublishAgain ==
    /\ Mode = "PublishAgain"
    /\ phase = "crashed"
    /\ receipt
    /\ publishCount' = publishCount + 1
    /\ UNCHANGED <<
        receipt, journalVisible, journalDurable,
        filesVisible, filesDurable, headVisible, headDurable,
        phase, replayedAfterHead, unconfirmedInstalled
        >>

\* DropPrepared models deleting an intent during recovery without checking the
\* receipt. A published repository change would then lose its installation plan.
DropPublishedPrepared ==
    /\ Mode = "DropPrepared"
    /\ phase = "crashed"
    /\ receipt
    /\ journalDurable = "prepared"
    /\ journalVisible' = "none"
    /\ journalDurable' = "none"
    /\ UNCHANGED <<
        receipt, publishCount, filesVisible, filesDurable,
        headVisible, headDurable, phase,
        replayedAfterHead, unconfirmedInstalled
        >>

\* IgnoreReceipt treats a prepared but unpublished repository plan as a local
\* pending move. InstallFiles then applies it without any publication receipt.
PromoteWithoutReceipt ==
    /\ Mode = "IgnoreReceipt"
    /\ phase = "crashed"
    /\ ~receipt
    /\ journalDurable = "prepared"
    /\ journalVisible' = "pending"
    /\ journalDurable' = "pending"
    /\ UNCHANGED <<
        receipt, publishCount, filesVisible, filesDurable,
        headVisible, headDurable, phase,
        replayedAfterHead, unconfirmedInstalled
        >>

\* Recovery must honor the new generation. ReplayAfterHead models ignoring
\* that cutoff and replaying the destructive plan over newer workspace state.
ReplayAfterHeadAction ==
    /\ Mode = "ReplayAfterHead"
    /\ phase = "crashed"
    /\ headDurable
    /\ journalDurable = "pending"
    /\ replayedAfterHead' = TRUE
    /\ UNCHANGED <<
        receipt, publishCount, journalVisible, journalDurable,
        filesVisible, filesDurable, headVisible, headDurable,
        phase, unconfirmedInstalled
        >>

\* A crash keeps durable metadata and intent names but discards unsynced
\* filesystem visibility. The process remains in recovery until Finish or an
\* explicit unpublished cleanup.
Crash ==
    /\ phase \in {"running", "crashed"}
    /\ journalVisible' = journalDurable
    /\ filesVisible' = filesDurable
    /\ headVisible' = headDurable
    /\ phase' = "crashed"
    /\ UNCHANGED <<
        receipt, publishCount, journalDurable, filesDurable, headDurable,
        replayedAfterHead, unconfirmedInstalled
        >>

Done ==
    /\ phase = "done"
    /\ UNCHANGED vars

\* A durable head can never expose an installation whose files were not also
\* synced. The stronger visible form also covers meta.json before its sync.
HeadImpliesFiles ==
    /\ headVisible => filesVisible
    /\ headDurable => filesDurable

\* From successful repository publication until the generation cutoff is
\* durable, a verified recovery record must remain present.
PublishedHasJournal ==
    receipt /\ ~headDurable => journalDurable # "none"

\* One workspace change has one repository publication across all retries.
PublishAtMostOnce == publishCount <= 1

\* The generation cutoff forbids destructive replay once the new head exists.
NoReplayAfterHead == ~replayedAfterHead

\* Recovery cannot install a plan whose publication receipt is absent.
InstallRequiresReceipt == ~unconfirmedInstalled

NonCrashNext ==
    \/ Prepare
    \/ Publish
    \/ PromoteVisible
    \/ SyncPromotion
    \/ DiscardUnpublished
    \/ AbortIdle
    \/ InstallFiles
    \/ SyncFiles
    \/ SaveHeadVisible
    \/ SyncHead
    \/ RemovePendingVisible
    \/ SyncRemoval
    \/ Finish
    \/ Done

RecoveryProgress ==
    (<>[] [~Crash]_vars /\ WF_vars(NonCrashNext)) => <>(phase = "done")

Next ==
    \/ Prepare
    \/ Publish
    \/ PromoteVisible
    \/ SyncPromotion
    \/ DiscardUnpublished
    \/ AbortIdle
    \/ InstallFiles
    \/ SyncFiles
    \/ SaveHeadVisible
    \/ SyncHead
    \/ RemovePendingVisible
    \/ SyncRemoval
    \/ Finish
    \/ RecoverPublishAgain
    \/ DropPublishedPrepared
    \/ PromoteWithoutReceipt
    \/ ReplayAfterHeadAction
    \/ Crash
    \/ Done

Spec == Init /\ [][Next]_vars

=============================================================================
