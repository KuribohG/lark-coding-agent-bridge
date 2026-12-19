------------------------------ MODULE GivRootPin ------------------------------
\* Publication of a previously detached slab object during a GC scan.
\*
\* Writing a new object is covered by gc_inflight. Referencing an object that
\* already exists in slab but was absent from the scan's root snapshot needs a
\* separate publisher fence: compaction must wait for active root transactions
\* before freezing the root set, and new root transactions must wait while the
\* frozen root set is being compacted.
EXTENDS FiniteSets

CONSTANT Mode
ASSUME Mode \in {
    "Normal",
    "NoPublisherFence",
    "DropCapturedRoots"
}

VARIABLES
    roots, currentObjects, scanKeep,
    txActive, txAdopted, frozen, scanDone

vars == <<
    roots, currentObjects, scanKeep,
    txActive, txAdopted, frozen, scanDone
>>

Init ==
    /\ roots = {1}
    /\ currentObjects = {1, 2}
    /\ scanKeep = {}
    /\ txActive = FALSE
    /\ txAdopted = FALSE
    /\ frozen = FALSE
    /\ scanDone = FALSE

\* A transaction takes the shared publisher side before resolving an object.
\* After the compaction freeze it must wait until the scan completes.
BeginTx ==
    /\ ~txActive
    /\ (~frozen \/ Mode = "NoPublisherFence")
    /\ txActive' = TRUE
    /\ UNCHANGED <<roots, currentObjects, scanKeep,
                    txAdopted, frozen, scanDone>>

\* The transaction reads an already existing object by raw OID. It does not
\* call put(), so gc_inflight has no record of the object.
AdoptExisting ==
    /\ txActive
    /\ ~txAdopted
    /\ 2 \in currentObjects
    /\ txAdopted' = TRUE
    /\ UNCHANGED <<roots, currentObjects, scanKeep,
                    txActive, frozen, scanDone>>

\* Root publication releases the transaction's shared publisher guard.
PublishRoot ==
    /\ txActive
    /\ txAdopted
    /\ roots' = roots \cup {2}
    /\ txActive' = FALSE
    /\ txAdopted' = FALSE
    /\ UNCHANGED <<currentObjects, scanKeep, frozen, scanDone>>

\* If the referenced object was already reclaimed, the operation fails and
\* releases its transaction guard without publishing a root.
AbortTx ==
    /\ txActive
    /\ ~txAdopted
    /\ txActive' = FALSE
    /\ UNCHANGED <<roots, currentObjects, scanKeep,
                    txAdopted, frozen, scanDone>>

\* Normal compaction acquires the exclusive publisher side before collecting
\* roots, so an active transaction publishes first. NoPublisherFence snapshots
\* the old roots without waiting.
Freeze ==
    /\ ~frozen
    /\ ~scanDone
    /\ (Mode = "NoPublisherFence" \/ ~txActive)
    /\ frozen' = TRUE
    /\ scanKeep' = roots
    /\ UNCHANGED <<roots, currentObjects, txActive, txAdopted, scanDone>>

\* Compaction keeps the frozen root set. DropCapturedRoots models losing part
\* of that set before the new segment is written.
Compact ==
    /\ frozen
    /\ currentObjects' =
        IF Mode = "DropCapturedRoots" THEN {} ELSE scanKeep
    /\ UNCHANGED <<roots, scanKeep, txActive, txAdopted, frozen, scanDone>>

\* Releasing the freeze allows a blocked publisher to proceed. An operation
\* that found the object gone must fail; PublishRoot here represents a caller
\* that kept the old OID and publishes without rechecking the compacted store.
FinishScan ==
    /\ frozen
    /\ ~scanDone
    /\ frozen' = FALSE
    /\ scanDone' = TRUE
    /\ UNCHANGED <<roots, currentObjects, scanKeep, txActive, txAdopted>>

Done ==
    /\ scanDone
    /\ ~txActive
    /\ UNCHANGED vars

RootsReadable ==
    roots \subseteq currentObjects

CapturedRootsRetained ==
    scanKeep \subseteq currentObjects

NoTransactionAcrossFreeze ==
    frozen => ~txActive

Next ==
    \/ BeginTx
    \/ AdoptExisting
    \/ PublishRoot
    \/ AbortTx
    \/ Freeze
    \/ Compact
    \/ FinishScan
    \/ Done

Progress ==
    (SF_vars(PublishRoot) /\ SF_vars(AbortTx) /\
     SF_vars(Freeze) /\ SF_vars(Compact) /\ SF_vars(FinishScan))
        => <>(scanDone)

Spec == Init /\ [][Next]_vars

=============================================================================
