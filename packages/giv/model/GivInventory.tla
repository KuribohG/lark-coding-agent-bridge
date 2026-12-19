---------------------------- MODULE GivInventory -----------------------------
\* Persistent upper-file inventory recovery, following
\* src/workspace/inventory.rs.
\*
\* The inventory records only names, not file contents. Its recovery contract
\* is asymmetric: a missing tracked file is an error unless an explicit forget
\* authorized it, while either the old or new path is accepted while a durable
\* Moving intent exists. Recovery then checkpoints the identity it observed.
EXTENDS Naturals

CONSTANT Mode
ASSUME Mode \in {
    "Normal",
    "RenameBeforeJournal",
    "UnlinkBeforeForget",
    "IgnoreMovement",
    "AcceptLoss"
}

VARIABLES
    known, moving,
    fileVisible, fileDurable,
    deleteRequested, phase, recoveryResult

vars == <<
    known, moving, fileVisible, fileDurable,
    deleteRequested, phase, recoveryResult
>>

Init ==
    /\ known = "old"
    /\ moving = FALSE
    /\ fileVisible = "old"
    /\ fileDurable = "old"
    /\ deleteRequested = FALSE
    /\ phase = "running"
    /\ recoveryResult = "none"

\* Moving is appended and fsynced before rename_upper_recorded calls rename.
BeginMove ==
    /\ phase = "running"
    /\ known = "old"
    /\ ~moving
    /\ ~deleteRequested
    /\ moving' = TRUE
    /\ UNCHANGED <<
        known, fileVisible, fileDurable,
        deleteRequested, phase, recoveryResult
        >>

\* A normal rename cannot become visible before Moving is durable.
\* RenameBeforeJournal models reverse ordering.
RenameVisible ==
    /\ phase = "running"
    /\ fileVisible = "old"
    /\ known = "old"
    /\ (moving \/ Mode = "RenameBeforeJournal")
    /\ fileVisible' = "new"
    /\ UNCHANGED <<
        known, moving, fileDurable,
        deleteRequested, phase, recoveryResult
        >>

\* Parent fsync makes the destination name durable after the rename.
SyncRename ==
    /\ phase = "running"
    /\ fileVisible = "new"
    /\ fileDurable = "old"
    /\ fileDurable' = "new"
    /\ UNCHANGED <<
        known, moving, fileVisible,
        deleteRequested, phase, recoveryResult
        >>

\* Moved { success: true } applies the mapping only after parent sync.
CompleteMove ==
    /\ phase = "running"
    /\ moving
    /\ fileDurable = "new"
    /\ known' = "new"
    /\ moving' = FALSE
    /\ UNCHANGED <<
        fileVisible, fileDurable,
        deleteRequested, phase, recoveryResult
        >>

\* A user delete request is implemented by forgetting first, then unlinking.
RequestDelete ==
    /\ phase = "running"
    /\ known # "none"
    /\ ~moving
    /\ fileDurable # "absent"
    /\ deleteRequested' = TRUE
    /\ UNCHANGED <<
        known, moving, fileVisible, fileDurable, phase, recoveryResult
        >>

ForgetJournal ==
    /\ phase = "running"
    /\ deleteRequested
    /\ ~moving
    /\ known # "none"
    /\ known' = "none"
    /\ UNCHANGED <<
        moving, fileVisible, fileDurable,
        deleteRequested, phase, recoveryResult
        >>

\* Normal unlink is allowed only after the durable Forget record.
\* UnlinkBeforeForget removes the tracked live file first.
UnlinkVisible ==
    /\ phase = "running"
    /\ deleteRequested
    /\ ~moving
    /\ fileVisible # "absent"
    /\ (known = "none" \/ Mode = "UnlinkBeforeForget")
    /\ fileVisible' = "absent"
    /\ UNCHANGED <<
        known, moving, fileDurable,
        deleteRequested, phase, recoveryResult
        >>

SyncUnlink ==
    /\ phase = "running"
    /\ fileVisible = "absent"
    /\ fileDurable # "absent"
    /\ fileDurable' = "absent"
    /\ UNCHANGED <<
        known, moving, fileVisible,
        deleteRequested, phase, recoveryResult
        >>

\* Storage damage can remove an unrelated durable upper file between the
\* inventory append and the next restart. Recovery must reject this instead of
\* checkpointing the damaged view and silently forgetting the name.
LoseDurableFile ==
    /\ phase = "running"
    /\ ~deleteRequested
    /\ fileDurable # "absent"
    /\ fileVisible' = "absent"
    /\ fileDurable' = "absent"
    /\ UNCHANGED <<
        known, moving, deleteRequested, phase, recoveryResult
        >>

\* A crash keeps durable directory entries and durable journal records.
\* File visibility before the last parent fsync may roll back.
Crash ==
    /\ phase \in {"running", "crashed"}
    /\ fileVisible' = fileDurable
    /\ phase' = "crashed"
    /\ recoveryResult' = "none"
    /\ UNCHANGED <<
        known, moving, fileDurable, deleteRequested
        >>

\* IgnoreMovement models recovery that loses the Moving record and rejects a
\* rename which persisted as the destination.
JournalRecognized(observed) ==
    IF known = "none"
    THEN TRUE
    ELSE IF moving THEN observed \in {"old", "new"}
    ELSE known = observed

RecognizedPrefix(observed) ==
    IF Mode = "IgnoreMovement" THEN
        IF known = "none"
        THEN TRUE
        ELSE known = observed
    ELSE JournalRecognized(observed)

\* Recovery accepts an exact recognized prefix and rejects unrelated loss.
\* AcceptLoss explicitly accepts a missing tracked file during a move.
Recover ==
    /\ phase = "crashed"
    /\ LET recognized == RecognizedPrefix(fileDurable)
       IN IF recognized
          THEN recoveryResult' = "accept"
          ELSE IF Mode = "AcceptLoss" /\ moving /\ known = "old"
          THEN recoveryResult' = "accept"
          ELSE recoveryResult' = "reject"
    /\ phase' = "done"
    /\ UNCHANGED <<
        known, moving, fileVisible, fileDurable, deleteRequested
        >>

Finish ==
    /\ phase = "running"
    /\ LET done_move == ~deleteRequested /\ known = "new" /\ ~moving
           done_delete == deleteRequested /\ known = "none"
                         /\ fileDurable = "absent"
       IN done_move \/ done_delete
    /\ phase' = "done"
    /\ UNCHANGED <<
        known, moving, fileVisible, fileDurable,
        deleteRequested, recoveryResult
        >>

FailLostFile ==
    /\ phase = "running"
    /\ known = "old"
    /\ fileDurable = "absent"
    /\ phase' = "done"
    /\ recoveryResult' = "reject"
    /\ UNCHANGED <<
        known, moving, fileVisible, fileDurable, deleteRequested
        >>

Done ==
    /\ phase = "done"
    /\ UNCHANGED vars

\* Recovery may accept only an old path, a journaled destination, an explicit
\* forget, or a tracking checkpoint with no prior file. It may not silently
\* accept an unrelated missing file.
NoSilentLoss ==
    recoveryResult = "accept" => JournalRecognized(fileDurable)

\* Every journal-recognized old/new/forget prefix must recover without asking
\* for manual repair. Losing a Moving record is therefore a recoverability bug.
NoFalseReject ==
    recoveryResult = "reject" => ~JournalRecognized(fileDurable)

\* A delete that completed after a crash must be recoverable from its durable
\* permission record; unlink-before-Forget leaves a stale tracked name.
AuthorizedDeleteRecoverable ==
    deleteRequested /\ fileDurable = "absent"
        => recoveryResult # "reject"

\* A persisted rename must be covered by Moving until Moved maps the known name.
RenamePrefixJournaled ==
    fileDurable = "new"
        => moving \/ known \in {"new", "none"}

NonCrashNext ==
    \/ BeginMove
    \/ RenameVisible
    \/ SyncRename
    \/ CompleteMove
    \/ RequestDelete
    \/ ForgetJournal
    \/ UnlinkVisible
    \/ SyncUnlink
    \/ LoseDurableFile
    \/ Recover
    \/ Finish
    \/ FailLostFile
    \/ Done

RecoveryProgress ==
    (<>[] [~Crash]_vars /\ WF_vars(NonCrashNext)) => <>(phase = "done")

Next ==
    \/ BeginMove
    \/ RenameVisible
    \/ SyncRename
    \/ CompleteMove
    \/ RequestDelete
    \/ ForgetJournal
    \/ UnlinkVisible
    \/ SyncUnlink
    \/ LoseDurableFile
    \/ Crash
    \/ Recover
    \/ Finish
    \/ FailLostFile
    \/ Done

Spec == Init /\ [][Next]_vars

=============================================================================
