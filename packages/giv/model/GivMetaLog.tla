---------------------------- MODULE GivMetaLog ----------------------------
\* A finite model of the MetaStore append, refresh, checkpoint and recovery
\* protocol in src/meta.rs and src/meta/journal.rs.
\*
\* A logical operation appends a two-line event batch. A read-only peer may see
\* either zero or one of those lines, or both complete lines before the writer's
\* fsync. Only both lines form a legal state transition. The writer acknowledges
\* the operation only after fsync. Checkpoint writes a complete canonical image
\* to a temporary file, syncs it, atomically replaces events.jsonl, and only then
\* makes the replacement crash-durable.
EXTENDS Naturals

CONSTANT Mode
ASSUME Mode \in {
    "Normal",
    "EarlyAck",
    "ApplyPartial",
    "NoReset",
    "TruncateFirst",
    "InstallUnready",
    "CheckpointDrop"
}

MaxState == 2

VARIABLES
    file, durable, acked,
    readerEpoch, readerState, readerFresh,
    checkpointPhase, checkpointState

vars == <<
    file, durable, acked,
    readerEpoch, readerState, readerFresh,
    checkpointPhase, checkpointState
>>

InitialFile == [epoch |-> 0, base |-> 0, complete |-> 0, partial |-> 0]
BlankFile(epoch) == [epoch |-> epoch, base |-> 0, complete |-> 0, partial |-> 0]

\* `base` is the state captured by a checkpoint and `complete` is the number of
\* whole batches appended after it. `partial` is an unfinished two-line batch.
State(f) == f.base + f.complete
VisibleLimit(f) ==
    IF Mode = "ApplyPartial" THEN f.base + f.complete + f.partial
    ELSE f.base + f.complete

Init ==
    /\ file = InitialFile
    /\ durable = InitialFile
    /\ acked = 0
    /\ readerEpoch = 0
    /\ readerState = 0
    /\ readerFresh = FALSE
    /\ checkpointPhase = "idle"
    /\ checkpointState = 0

\* The first line of the next batch is visible to a shared-filesystem reader,
\* but it is not a complete state transition. The writer therefore cannot start
\* another batch until both lines and their acknowledgement have caught up.
WriteFirstLine ==
    /\ checkpointPhase = "idle"
    /\ file.partial = 0
    /\ State(file) < MaxState
    /\ State(file) = State(durable)
    /\ acked = State(durable)
    /\ file' = [file EXCEPT !.partial = 1]
    /\ readerFresh' = FALSE
    /\ UNCHANGED <<durable, acked, readerEpoch, readerState,
                    checkpointPhase, checkpointState>>

\* The second line completes the visible batch. It may be observable before
\* sync_data returns, so durable and acked stay behind.
WriteSecondLine ==
    /\ checkpointPhase = "idle"
    /\ file.partial = 1
    /\ file' = [file EXCEPT !.partial = 0, !.complete = @ + 1]
    /\ readerFresh' = FALSE
    /\ UNCHANGED <<durable, acked, readerEpoch, readerState,
                    checkpointPhase, checkpointState>>

\* append_with_rollback's successful path: the whole batch is synced as one
\* publication prefix before it can be acknowledged.
SyncBatch ==
    /\ file.partial = 0
    /\ State(file) > State(durable)
    /\ durable' = file
    /\ UNCHANGED <<file, acked, readerEpoch, readerState, readerFresh,
                    checkpointPhase, checkpointState>>

\* Normal acknowledgement requires the encoded operation to be durable.
\* EarlyAck removes that ordering requirement.
Acknowledge ==
    /\ file.partial = 0
    /\ acked < IF Mode = "EarlyAck" THEN State(file) ELSE State(durable)
    /\ acked' = acked + 1
    /\ UNCHANGED <<file, durable, readerEpoch, readerState, readerFresh,
                    checkpointPhase, checkpointState>>

\* A crash discards unsynced complete and partial tails. The next writer can
\* safely append again after the last durable batch.
Crash ==
    /\ file' = durable
    /\ readerFresh' = FALSE
    /\ checkpointPhase' = "idle"
    /\ checkpointState' = 0
    /\ UNCHANGED <<durable, acked, readerEpoch, readerState>>

\* compact_meta holds the state write lock and builds a replacement image from
\* the acknowledged state. TruncateFirst models clearing the live log before the
\* temporary image is safe.
BeginCheckpoint ==
    /\ checkpointPhase = "idle"
    /\ file.epoch = 0
    /\ file.partial = 0
    /\ State(file) = State(durable)
    /\ acked = State(durable)
    /\ checkpointPhase' = "prepared"
    /\ checkpointState' = State(file)
    /\ IF Mode = "TruncateFirst"
       THEN file' = BlankFile(file.epoch)
       ELSE file' = file
    /\ readerFresh' = FALSE
    /\ UNCHANGED <<durable, acked, readerEpoch, readerState>>

\* The temporary checkpoint file is written and fsync'd before replacement.
SyncCheckpointTemp ==
    /\ checkpointPhase = "prepared"
    /\ checkpointPhase' = "ready"
    /\ UNCHANGED <<file, durable, acked, readerEpoch, readerState,
                    readerFresh, checkpointState>>

\* Atomic replace exposes the canonical checkpoint. The old durable name remains
\* a valid crash fallback until the directory entry is synced.
InstallCheckpoint ==
    /\ (checkpointPhase = "ready" \/
        (Mode = "InstallUnready" /\ checkpointPhase = "prepared"))
    /\ IF Mode = "InstallUnready"
       THEN file' = BlankFile(file.epoch + 1)
       ELSE file' =
            [epoch |-> file.epoch + 1,
             base |-> checkpointState,
             complete |-> 0,
             partial |-> 0]
    /\ checkpointPhase' = "installed"
    /\ readerFresh' = FALSE
    /\ UNCHANGED <<durable, acked, readerEpoch, readerState, checkpointState>>

\* Directory fsync makes the new name durable. CheckpointDrop models building a
\* replacement that omits the acknowledged state.
SyncCheckpointDir ==
    /\ checkpointPhase = "installed"
    /\ durable' =
        IF Mode = "CheckpointDrop"
        THEN BlankFile(file.epoch)
        ELSE file
    /\ checkpointPhase' = "idle"
    /\ checkpointState' = 0
    /\ UNCHANGED <<file, acked, readerEpoch, readerState, readerFresh>>

\* A read-only peer refreshes from the current file. If an inode was replaced or
\* the file shrank, it reloads from the canonical prefix instead of continuing
\* from its old cursor. NoReset keeps the old logical state across replacement.
\* ApplyPartial treats one line of an incomplete batch as visible.
RefreshReader ==
    /\ readerEpoch' = file.epoch
    /\ readerFresh' = TRUE
    /\ readerState' =
        IF Mode = "NoReset" /\ file.epoch # readerEpoch
        THEN IF readerState + VisibleLimit(file) < MaxState
             THEN readerState + VisibleLimit(file)
             ELSE MaxState
        ELSE VisibleLimit(file)
    /\ UNCHANGED <<file, durable, acked,
                    checkpointPhase, checkpointState>>

\* An acknowledgement can never be lost by a crash.
AckDurable == acked <= State(durable)

\* A fresh reader state is an actual prefix of the visible file. An unfinished
\* two-line batch contributes neither a partial state nor a half-applied event.
ReaderCoherent ==
    readerFresh
        => /\ readerEpoch = file.epoch
           /\ readerState \in file.base .. (file.base + file.complete)

\* While a checkpoint is being prepared or installed, both authoritative names
\* represent the exact state selected under the metadata write lock.
CheckpointPreservesState ==
    checkpointPhase \in {"prepared", "ready", "installed"}
        => /\ State(file) = checkpointState
           /\ State(durable) = checkpointState

WriterNext ==
    \/ WriteFirstLine
    \/ WriteSecondLine
    \/ SyncBatch
    \/ Acknowledge
    \/ BeginCheckpoint
    \/ SyncCheckpointTemp
    \/ InstallCheckpoint
    \/ SyncCheckpointDir

WriterProgress ==
    (<>[] [~Crash]_vars /\ WF_vars(WriterNext)) => <>(acked = MaxState)

Next ==
    \/ WriteFirstLine
    \/ WriteSecondLine
    \/ SyncBatch
    \/ Acknowledge
    \/ Crash
    \/ BeginCheckpoint
    \/ SyncCheckpointTemp
    \/ InstallCheckpoint
    \/ SyncCheckpointDir
    \/ RefreshReader

Spec == Init /\ [][Next]_vars

=============================================================================
