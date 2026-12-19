----------------------------- MODULE GivCommit -----------------------------
\* The commit publication boundary between ObjectStore and MetaStore.
\*
\* op_ws_commit writes blobs, trees and the commit to slab, calls sync_slab(),
\* and only then appends the snapshot/change/ref batch to events.jsonl. A
\* read-only peer may see both JSON lines before the writer syncs the journal,
\* but it must never see a complete root while its slab objects are volatile.
EXTENDS Naturals

CONSTANT Mode
ASSUME Mode \in {
    "Normal",
    "MetaBeforeSlab",
    "AckBeforeMeta",
    "PartialSync"
}

VARIABLES slabWritten, slabDurable, metaLines, metaDurable, acked
vars == <<slabWritten, slabDurable, metaLines, metaDurable, acked>>

Init ==
    /\ slabWritten = FALSE
    /\ slabDurable = FALSE
    /\ metaLines = 0
    /\ metaDurable = FALSE
    /\ acked = FALSE

\* Blobs, trees and the commit record enter the active slab.
WriteObjects ==
    /\ ~slabWritten
    /\ slabWritten' = TRUE
    /\ UNCHANGED <<slabDurable, metaLines, metaDurable, acked>>

\* sync_slab() fsyncs the active segment before metadata publication.
SyncObjects ==
    /\ slabWritten
    /\ ~slabDurable
    /\ slabDurable' = TRUE
    /\ UNCHANGED <<slabWritten, metaLines, metaDurable, acked>>

\* The first line of the metadata batch names the snapshot/tree. Normal code
\* reaches it only after SyncObjects. MetaBeforeSlab removes that dependency.
WriteMetaFirst ==
    /\ metaLines = 0
    /\ (Mode = "MetaBeforeSlab" \/ slabDurable)
    /\ metaLines' = 1
    /\ UNCHANGED <<slabWritten, slabDurable, metaDurable, acked>>

\* The second line completes the snapshot/change/ref batch.
WriteMetaSecond ==
    /\ metaLines = 1
    /\ metaLines' = 2
    /\ UNCHANGED <<slabWritten, slabDurable, metaDurable, acked>>

\* sync_data() makes both metadata lines durable. PartialSync models exposing
\* durable state after only the first line of a multi-line batch.
SyncMeta ==
    /\ ~metaDurable
    /\ (metaLines = 2 \/
        (Mode = "PartialSync" /\ metaLines = 1))
    /\ metaDurable' = TRUE
    /\ UNCHANGED <<slabWritten, slabDurable, metaLines, acked>>

\* The RPC is acknowledged only after both layers are durable. AckBeforeMeta
\* permits a completion reply as soon as the visible batch is complete.
Acknowledge ==
    /\ ~acked
    /\ IF Mode = "AckBeforeMeta"
       THEN metaLines = 2
       ELSE metaDurable /\ metaLines = 2
    /\ acked' = TRUE
    /\ UNCHANGED <<slabWritten, slabDurable, metaLines, metaDurable>>

\* A crash discards volatile slab bytes and unsynced or partial journal data.
\* An already-returned acknowledgement remains part of the observed history.
Crash ==
    /\ slabWritten' = slabDurable
    /\ metaLines' = IF metaDurable THEN 2 ELSE 0
    /\ UNCHANGED <<slabDurable, metaDurable, acked>>

\* A peer can apply the complete metadata batch before its fsync. The objects it
\* names must already be durable at that point.
VisibleRootsHaveObjects ==
    metaLines = 2 => slabDurable

\* Durable metadata must never outlive a missing durable object graph.
DurableMetaHasObjects ==
    metaDurable => slabDurable

\* Only a complete two-line batch may become durable.
MetaBatchAtomic ==
    metaDurable => metaLines = 2

\* A successful commit acknowledgement requires both layers to be durable.
AckPublished ==
    acked => slabDurable /\ metaDurable /\ metaLines = 2

NonCrashNext ==
    \/ WriteObjects
    \/ SyncObjects
    \/ WriteMetaFirst
    \/ WriteMetaSecond
    \/ SyncMeta
    \/ Acknowledge

CommitProgress ==
    (<>[] [~Crash]_vars /\ WF_vars(NonCrashNext)) => <>(acked = TRUE)

Next ==
    \/ WriteObjects
    \/ SyncObjects
    \/ WriteMetaFirst
    \/ WriteMetaSecond
    \/ SyncMeta
    \/ Acknowledge
    \/ Crash

Spec == Init /\ [][Next]_vars

=============================================================================
