------------------------------- MODULE GivRotate -----------------------------
\* Active-segment rotation in ObjectStore::put_encoded_with_oid.
\*
\* At the rotation threshold the old active segment is synced and sealed, a
\* fresh empty segment is created and directory-synced, manifest.json is
\* replaced with the same generation, and only then does the writer switch.
\* A crash before manifest replacement leaves a higher-numbered file that
\* startup/recovery must discover from the directory.
EXTENDS FiniteSets

CONSTANT Mode
ASSUME Mode \in {
    "Normal",
    "PublishEarly",
    "IgnoreExtra",
    "DropOld"
}

VARIABLES files, manifest, memory, phase
vars == <<files, manifest, memory, phase>>

Init ==
    /\ files = {1}
    /\ manifest = {1}
    /\ memory = {1}
    /\ phase = "rotating"

\* The old segment is already synced when put() crosses the rotate threshold;
\* creating the next segment and syncing its directory makes file 2 durable.
CreateNext ==
    /\ phase = "rotating"
    /\ files' = files \cup {2}
    /\ phase' = "created"
    /\ UNCHANGED <<manifest, memory>>

\* write_manifest makes the same-generation replacement visible. PublishEarly
\* names segment 2 before its directory entry is durable.
PublishManifest ==
    /\ (phase = "created" \/
        (Mode = "PublishEarly" /\ phase = "rotating"))
    /\ manifest' = manifest \cup {2}
    /\ phase' = "published"
    /\ UNCHANGED <<files, memory>>

\* In-memory segment ownership changes only after the manifest replacement.
SwitchMemory ==
    /\ phase = "published"
    /\ memory' =
        IF Mode = "DropOld" THEN {2} ELSE memory \cup {2}
    /\ phase' = "running"
    /\ UNCHANGED <<files, manifest>>

\* Crash reload starts from the durable manifest. Startup then scans for
\* higher-numbered durable segment files; IgnoreExtra omits that directory scan.
Crash ==
    /\ phase # "crashed"
    /\ phase # "done"
    /\ memory' = manifest
    /\ phase' = "crashed"
    /\ UNCHANGED <<files, manifest>>

Recover ==
    /\ phase = "crashed"
    /\ memory' =
        IF Mode = "IgnoreExtra" THEN manifest ELSE files
    /\ phase' =
        IF 2 \in files THEN "running" ELSE "rotating"
    /\ UNCHANGED <<files, manifest>>

Finish ==
    /\ phase = "running"
    /\ phase' = "done"
    /\ UNCHANGED <<files, manifest, memory>>

Done ==
    /\ phase = "done"
    /\ UNCHANGED vars

ManifestNamesDurable ==
    manifest \subseteq files

DurableFilesVisible ==
    phase = "done" => files \subseteq memory

OldSegmentRetained ==
    1 \in memory

Next ==
    \/ CreateNext
    \/ PublishManifest
    \/ SwitchMemory
    \/ Crash
    \/ Recover
    \/ Finish
    \/ Done

Spec == Init /\ [][Next]_vars

=============================================================================
