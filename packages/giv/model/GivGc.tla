------------------------------ MODULE GivGc ------------------------------
\* A finite model of the ObjectStore slab GC and compaction protocol in
\* src/store.rs. Segment 1 starts with one published root (1) and one garbage
\* object (2). The writer publishes objects <<3, 2, 4>> in separate transactions;
\* object 2 is also a dedup hit on an object that was already in the slab.
\*
\* Mode is a negative control. Normal is the protocol implemented by Giv.
\* Each other value removes one safety mechanism so mutations.sh can prove
\* that a specific invariant detects its removal.
EXTENDS Naturals, FiniteSets, Sequences

CONSTANT Mode
ASSUME Mode \in {
    "Normal",
    "NoFence",
    "IgnoreInflight",
    "DropPin",
    "ManifestEarly",
    "UnlinkLive",
    "DropCopy",
    "PathReader"
}

Objects == 1..4
Segments == 1..3
TxObjects == <<3, 2, 4>>

VARIABLES
    roots, stableFiles, files, stableFilesPresent, filesPresent,
    manifest, stableManifest, memSegments, activeSegment,
    txIndex, txPhase, txObject, txSegment,
    scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
    compPhase, compObjects, compOld, graceExpired,
    readerPhase, readerManifest, readerExpected, readerContents

vars == <<
    roots, stableFiles, files, stableFilesPresent, filesPresent,
    manifest, stableManifest, memSegments, activeSegment,
    txIndex, txPhase, txObject, txSegment,
    scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
    compPhase, compObjects, compOld, graceExpired,
    readerPhase, readerManifest, readerExpected, readerContents
>>

InitialManifest ==
    [generation |-> 1, segments |-> {1}, retired |-> {}]

InitialFiles ==
    [s \in Segments |-> IF s = 1 THEN {1, 2} ELSE {}]

Init ==
    /\ roots = {1}
    /\ stableFiles = InitialFiles
    /\ files = InitialFiles
    /\ stableFilesPresent = {1}
    /\ filesPresent = {1}
    /\ manifest = InitialManifest
    /\ stableManifest = InitialManifest
    /\ memSegments = {1}
    /\ activeSegment = 1
    /\ txIndex = 0
    /\ txPhase = "idle"
    /\ txObject = 0
    /\ txSegment = 0
    /\ scanPhase = "idle"
    /\ scanKeep = {}
    /\ scanPins = {}
    /\ scanObserved = {}
    /\ pinDropped = FALSE
    /\ compPhase = "idle"
    /\ compObjects = {}
    /\ compOld = {}
    /\ graceExpired = FALSE
    /\ readerPhase = "none"
    /\ readerManifest = {}
    /\ readerExpected = {}
    /\ readerContents = {}

WriterFree == compPhase \in {"idle", "done"}
ScanLive == scanPhase \in {"capturing", "ready"}

\* Held by begin_write_tx from before the first slab write through publication
\* of the root. A GC scan normally starts only after every such transaction has
\* finished. The NoFence mutant removes that wait.
BeginTx ==
    /\ txPhase = "idle"
    /\ txIndex < Len(TxObjects)
    /\ txObject' = TxObjects[txIndex + 1]
    /\ txPhase' = "open"
    /\ txSegment' = 0
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compPhase, compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* put()/put_object_with_oid() serialize on the writer lock. If a scan is
\* active, both a new record and a dedup hit are put into gc_inflight.
WriteTx ==
    /\ txPhase = "open"
    /\ WriterFree
    /\ files' = [files EXCEPT ![activeSegment] =
                    files[activeSegment] \cup {txObject}]
    /\ txPhase' = "written"
    /\ txSegment' = activeSegment
    /\ IF ScanLive /\ ~pinDropped
       THEN /\ scanPins' = scanPins \cup {txObject}
            /\ scanObserved' = scanObserved \cup {txObject}
       ELSE /\ UNCHANGED scanPins
            /\ UNCHANGED scanObserved
    /\ UNCHANGED <<
        roots, stableFiles, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txObject, scanPhase, scanKeep, pinDropped,
        compPhase, compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* sync_slab() makes the bytes in the segment chosen by WriteTx durable. It
\* does not relocate an object if compaction switched segments in between.
SyncTx ==
    /\ txPhase = "written"
    /\ WriterFree
    /\ stableFiles' = [stableFiles EXCEPT ![txSegment] =
                         stableFiles[txSegment] \cup {txObject}]
    /\ txPhase' = "synced"
    /\ UNCHANGED <<
        roots, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compPhase, compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* Publishing the root is the transaction's last action. At this point the
\* write transaction guard is released.
PublishTx ==
    /\ txPhase = "synced"
    /\ roots' = roots \cup {txObject}
    /\ txPhase' = "idle"
    /\ txIndex' = txIndex + 1
    /\ txObject' = 0
    /\ txSegment' = 0
    /\ UNCHANGED <<
        stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compPhase, compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* begin_gc_scan() takes gc_tx exclusively long enough to wait for pre-scan
\* writers, then enables gc_scans before collecting roots.
BeginScan ==
    /\ scanPhase = "idle"
    /\ compPhase = "idle"
    /\ (Mode = "NoFence" \/ txPhase = "idle")
    /\ scanPhase' = "capturing"
    /\ scanKeep' = {}
    /\ scanPins' = {}
    /\ scanObserved' = {}
    /\ pinDropped' = FALSE
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        compPhase, compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* The reachability traversal records the roots visible at this instant.
\* Later writes are covered by gc_inflight rather than by this snapshot.
CaptureRoots ==
    /\ scanPhase = "capturing"
    /\ scanPhase' = "ready"
    /\ scanKeep' = roots
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPins, scanObserved, pinDropped,
        compPhase, compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* DropPin models GcScanGuard::drop() after the last scan counter reaches zero:
\* gc_inflight is cleared and subsequent writes are no longer pinned.
DropPin ==
    /\ Mode = "DropPin"
    /\ scanPhase = "ready"
    /\ ~pinDropped
    /\ scanPins' = {}
    /\ pinDropped' = TRUE
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanObserved,
        compPhase, compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* compact_guarded() first takes the writer lock, then copies the active
\* gc_inflight pins into keep. IgnoreInflight removes that merge.
StartCompaction ==
    /\ scanPhase = "ready"
    /\ compPhase = "idle"
    /\ manifest.generation = 1
    /\ compPhase' = "prepared"
    /\ compObjects' =
        IF Mode = "IgnoreInflight" THEN scanKeep ELSE scanKeep \cup scanPins
    /\ compOld' = manifest.segments
    /\ graceExpired' = FALSE
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* The compactor writes the selected objects to a fresh segment. DropCopy
\* publishes an empty segment while still claiming the selected object set.
BuildSegment ==
    /\ compPhase = "prepared"
    /\ files' = [files EXCEPT ![2] = IF Mode = "DropCopy" THEN {} ELSE compObjects]
    /\ filesPresent' = filesPresent \cup {2}
    /\ compPhase' = "built"
    /\ UNCHANGED <<
        roots, stableFiles, stableFilesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* compact_file.sync_all() before the manifest can name the segment.
SyncSegment ==
    /\ compPhase = "built"
    /\ stableFiles' = [stableFiles EXCEPT ![2] = files[2]]
    /\ stableFilesPresent' = stableFilesPresent \cup {2}
    /\ compPhase' = "synced"
    /\ UNCHANGED <<
        roots, files, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* The manifest names both the compacted sealed segment (2) and a fresh active
\* segment (3). Creating the latter and fsyncing the directory makes it durable.
OpenActiveSegment ==
    /\ compPhase \in {"built", "synced"}
    /\ files' = [files EXCEPT ![3] = {}]
    /\ stableFiles' = [stableFiles EXCEPT ![3] = {}]
    /\ filesPresent' = filesPresent \cup {3}
    /\ stableFilesPresent' = stableFilesPresent \cup {3}
    /\ compPhase' = "active"
    /\ UNCHANGED <<
        roots, manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* write_manifest() atomically replaces manifest.json after the new segment is
\* durable and directory-synced. ManifestEarly allows publication without the
\* compact segment's sync_all(), which a crash can expose as a missing segment.
PublishManifest ==
    /\ compPhase = "active"
    /\ (Mode = "ManifestEarly" \/
        (2 \in stableFilesPresent /\ stableFiles[2] = files[2]))
    /\ manifest' = [
         generation |-> manifest.generation + 1,
         segments |-> {2, 3},
         retired |-> compOld
       ]
    /\ stableManifest' = manifest'
    /\ compPhase' = "published"
    /\ graceExpired' = FALSE
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compObjects, compOld,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* The in-memory reader switches only after manifest replacement succeeds.
SwitchMemory ==
    /\ compPhase = "published"
    /\ memSegments' = {2, 3}
    /\ activeSegment' = 3
    /\ compPhase' = "switched"
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* Returning from compact_guarded() drops the writer lock and releases the GC
\* scan guard. Open file handles remain valid independently of retired paths.
FinishCompaction ==
    /\ compPhase = "switched"
    /\ compPhase' = "done"
    /\ scanPhase' = "done"
    /\ scanPins' = {}
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanKeep, scanObserved, pinDropped,
        compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* The grace period bounds when a retired path may be removed. A reader that
\* already opened the old segment keeps an independent file descriptor.
ExpireGrace ==
    /\ compPhase \in {"switched", "done"}
    /\ ~graceExpired
    /\ graceExpired' = TRUE
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compPhase, compObjects, compOld,
        readerPhase, readerManifest, readerExpected, readerContents
        >>

\* sweep_retired() removes only paths that the new manifest no longer names.
\* UnlinkLive removes the new-manifest check; PathReader additionally models
\* a reader that reopens by path instead of retaining its file handle.
UnlinkOld ==
    /\ compPhase \in {"prepared", "built", "synced", "active",
                       "published", "switched", "done"}
    /\ (Mode = "UnlinkLive" \/ compPhase \in {"switched", "done"})
    /\ \E s \in Segments :
        /\ s \in filesPresent
        /\ IF Mode = "UnlinkLive"
           THEN TRUE
           ELSE s \in manifest.retired /\ graceExpired
        /\ files' = [files EXCEPT ![s] = {}]
        /\ stableFiles' = [stableFiles EXCEPT ![s] = {}]
        /\ filesPresent' = filesPresent \ {s}
        /\ stableFilesPresent' = stableFilesPresent \ {s}
        /\ manifest' = [manifest EXCEPT !.retired = manifest.retired \ {s}]
        /\ stableManifest' =
             [stableManifest EXCEPT !.retired = stableManifest.retired \ {s}]
        /\ readerContents' =
             IF Mode = "PathReader" /\ readerPhase = "open"
             THEN readerContents \ files[s]
             ELSE readerContents
    /\ UNCHANGED <<
        roots, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compPhase, compObjects, compOld, graceExpired,
        readerPhase, readerManifest, readerExpected
        >>

\* A read-only peer reads manifest.json, then opens every segment it names.
\* This snapshot can be taken before or after compaction's manifest switch.
ReadManifest ==
    /\ readerPhase = "none"
    /\ readerPhase' = "manifest"
    /\ readerManifest' = manifest.segments
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compPhase, compObjects, compOld, graceExpired,
        readerExpected, readerContents
        >>

\* Opening the segment stores an OS file handle, represented here by a copy of
\* the objects readable through that handle. Later unlinking the path does not
\* invalidate the handle.
OpenReader ==
    /\ readerPhase = "manifest"
    /\ readerManifest \subseteq filesPresent
    /\ LET opened == UNION {files[s] : s \in readerManifest}
       IN /\ readerExpected' = opened
          /\ readerContents' = opened
    /\ readerPhase' = "open"
    /\ UNCHANGED <<
        roots, stableFiles, files, stableFilesPresent, filesPresent,
        manifest, stableManifest, memSegments, activeSegment,
        txIndex, txPhase, txObject, txSegment,
        scanPhase, scanKeep, scanPins, scanObserved, pinDropped,
        compPhase, compObjects, compOld, graceExpired,
        readerManifest
        >>

\* A crash discards volatile writes and process state. The durable manifest,
\* segment files and published roots survive. A recovery reader uses the durable
\* manifest and the last active segment named by it.
Restart ==
    /\ files' = stableFiles
    /\ filesPresent' = stableFilesPresent
    /\ manifest' = stableManifest
    /\ memSegments' = stableManifest.segments
    /\ activeSegment' = IF 3 \in stableManifest.segments THEN 3 ELSE 1
    /\ txIndex' = 0
    /\ txPhase' = "idle"
    /\ txObject' = 0
    /\ txSegment' = 0
    /\ scanPhase' = "idle"
    /\ scanKeep' = {}
    /\ scanPins' = {}
    /\ scanObserved' = {}
    /\ pinDropped' = FALSE
    /\ compPhase' = "idle"
    /\ compObjects' = {}
    /\ compOld' = {}
    /\ graceExpired' = FALSE
    /\ readerPhase' = "none"
    /\ readerManifest' = {}
    /\ readerExpected' = {}
    /\ readerContents' = {}
    /\ UNCHANGED <<roots, stableFiles, stableFilesPresent, stableManifest>>

Available(segmentSet, present, data) ==
    UNION {data[s] : s \in segmentSet \cap present}

LiveObjects == Available(memSegments, filesPresent, files)
StableObjects == Available(stableManifest.segments, stableFilesPresent, stableFiles)

\* A published root stays readable by this process.
RootsReadable == roots \subseteq LiveObjects

\* A published root survives a crash and can be read by the next process.
DurableRootsReadable == roots \subseteq StableObjects

\* No visible or durable manifest may name a segment whose bytes were not made
\* durable before the manifest replacement.
ManifestDurable ==
    /\ manifest.segments \subseteq stableFilesPresent
    /\ stableManifest.segments \subseteq stableFilesPresent

\* Path unlinking must happen after the manifest stops referencing that path.
ReferencedFilesPresent ==
    /\ manifest.segments \subseteq filesPresent
    /\ stableManifest.segments \subseteq filesPresent

\* Once compaction publishes, it contains every object observed through
\* gc_inflight while the scan was active.
CompactionKeepsScanWrites ==
    compPhase \in {"published", "switched", "done"}
        => scanObserved \subseteq compObjects

\* An already-open read handle remains readable when an old segment is retired.
OpenHandleReadable ==
    readerPhase = "open" => readerExpected \subseteq readerContents

Next ==
    \/ BeginTx
    \/ WriteTx
    \/ SyncTx
    \/ PublishTx
    \/ BeginScan
    \/ CaptureRoots
    \/ DropPin
    \/ StartCompaction
    \/ BuildSegment
    \/ SyncSegment
    \/ OpenActiveSegment
    \/ PublishManifest
    \/ SwitchMemory
    \/ FinishCompaction
    \/ ExpireGrace
    \/ UnlinkOld
    \/ ReadManifest
    \/ OpenReader
    \/ Restart

Spec == Init /\ [][Next]_vars

=============================================================================
