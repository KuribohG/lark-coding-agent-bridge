---------------------------- MODULE GivRefRename ----------------------------
\* Ref and workspace-attachment publication for branch rename, following
\* src/daemon/rename.rs.
\*
\* The ref rename and its receipt commit in one MetaStore batch. Attached
\* workspaces update their independent meta.json files afterwards. A durable
\* rename journal covers every workspace that has not yet reached the new name.
EXTENDS Naturals

CONSTANT Mode
ASSUME Mode \in {
    "Normal",
    "PublishBeforeJournal",
    "RemoveEarly",
    "AttachEarly",
    "Republish",
    "SkipWorkspace"
}

VARIABLES
    refPublished, publishCount, journal,
    ws1Visible, ws1Durable, ws2Visible, ws2Durable,
    phase

vars == <<
    refPublished, publishCount, journal,
    ws1Visible, ws1Durable, ws2Visible, ws2Durable,
    phase
>>

Init ==
    /\ refPublished = FALSE
    /\ publishCount = 0
    /\ journal = FALSE
    /\ ws1Visible = "old"
    /\ ws1Durable = "old"
    /\ ws2Visible = "old"
    /\ ws2Durable = "old"
    /\ phase = "running"

\* transaction::prepare durably records the old/new names, oid and all attached
\* persistent workspaces before the metadata batch can publish the rename.
PrepareJournal ==
    /\ phase = "running"
    /\ ~refPublished
    /\ ~journal
    /\ journal' = TRUE
    /\ UNCHANGED <<
        refPublished, publishCount,
        ws1Visible, ws1Durable, ws2Visible, ws2Durable, phase
        >>

\* MetaStore renaming publishes old -> new and the journal receipt atomically.
\* PublishBeforeJournal removes the journal-first dependency.
PublishRef ==
    /\ phase = "running"
    /\ ~refPublished
    /\ (journal \/ Mode = "PublishBeforeJournal")
    /\ refPublished' = TRUE
    /\ publishCount' = publishCount + 1
    /\ UNCHANGED <<
        journal, ws1Visible, ws1Durable, ws2Visible, ws2Durable, phase
        >>

\* Each workspace atomically replaces its meta.json. The rename is visible
\* before its directory entry is fsynced; a crash can keep either old or new.
\* AttachEarly updates an attachment before the ref rename is published.
AttachFirst ==
    /\ phase \in {"running", "crashed"}
    /\ journal
    /\ ws1Visible = "old"
    /\ (refPublished \/ Mode = "AttachEarly")
    /\ ws1Visible' = "new"
    /\ UNCHANGED <<
        refPublished, publishCount, journal, ws1Durable,
        ws2Visible, ws2Durable, phase
        >>

SyncFirst ==
    /\ phase \in {"running", "crashed"}
    /\ journal
    /\ ws1Visible = "new"
    /\ ws1Durable = "old"
    /\ ws1Durable' = "new"
    /\ UNCHANGED <<
        refPublished, publishCount, journal, ws1Visible,
        ws2Visible, ws2Durable, phase
        >>

AttachSecond ==
    /\ phase \in {"running", "crashed"}
    /\ journal
    /\ ws2Visible = "old"
    /\ (refPublished \/ Mode = "AttachEarly")
    /\ ws2Visible' = "new"
    /\ UNCHANGED <<
        refPublished, publishCount, journal,
        ws1Visible, ws1Durable, ws2Durable, phase
        >>

SyncSecond ==
    /\ phase \in {"running", "crashed"}
    /\ journal
    /\ ws2Visible = "new"
    /\ ws2Durable = "old"
    /\ ws2Durable' = "new"
    /\ UNCHANGED <<
        refPublished, publishCount, journal,
        ws1Visible, ws1Durable, ws2Visible, phase
        >>

\* A definite failure before ref publication may discard the unused journal.
AbortUnpublished ==
    /\ phase \in {"running", "crashed"}
    /\ ~refPublished
    /\ journal
    /\ journal' = FALSE
    /\ phase' = "done"
    /\ UNCHANGED <<
        refPublished, publishCount,
        ws1Visible, ws1Durable, ws2Visible, ws2Durable
        >>

AbortIdle ==
    /\ phase = "crashed"
    /\ ~refPublished
    /\ ~journal
    /\ phase' = "done"
    /\ UNCHANGED <<
        refPublished, publishCount, journal,
        ws1Visible, ws1Durable, ws2Visible, ws2Durable
        >>

\* Normal completion removes the journal only after both workspace
\* attachments are durable. RemoveEarly ignores that requirement.
RemoveJournal ==
    /\ phase \in {"running", "crashed"}
    /\ refPublished
    /\ journal
    /\ (Mode = "RemoveEarly" \/
        (ws1Durable = "new" /\ ws2Durable = "new"))
    /\ journal' = FALSE
    /\ UNCHANGED <<
        refPublished, publishCount,
        ws1Visible, ws1Durable, ws2Visible, ws2Durable, phase
        >>

Finish ==
    /\ phase \in {"running", "crashed"}
    /\ refPublished
    /\ ~journal
    /\ ws1Durable = "new"
    /\ ws2Durable = "new"
    /\ phase' = "done"
    /\ UNCHANGED <<
        refPublished, publishCount, journal,
        ws1Visible, ws1Durable, ws2Visible, ws2Durable
        >>

\* Recovery must not republish the ref rename.
RepublishDuringRecovery ==
    /\ Mode = "Republish"
    /\ phase = "crashed"
    /\ refPublished
    /\ publishCount' = publishCount + 1
    /\ UNCHANGED <<
        refPublished, journal,
        ws1Visible, ws1Durable, ws2Visible, ws2Durable, phase
        >>

\* SkipWorkspace models a buggy recovery that forgets one listed attachment
\* and removes the journal after updating only the first workspace.
SkipSecondAndFinish ==
    /\ Mode = "SkipWorkspace"
    /\ phase = "crashed"
    /\ refPublished
    /\ journal
    /\ ws1Durable = "new"
    /\ journal' = FALSE
    /\ phase' = "done"
    /\ UNCHANGED <<
        refPublished, publishCount,
        ws1Visible, ws1Durable, ws2Visible, ws2Durable
        >>

\* Atomic meta.json replacement is visible before its directory sync. A crash
\* therefore keeps either the old or new attachment, never a hybrid value.
Crash ==
    /\ phase \in {"running", "crashed"}
    /\ ws1Visible' = ws1Durable
    /\ ws2Visible' = ws2Durable
    /\ phase' = "crashed"
    /\ UNCHANGED <<
        refPublished, publishCount, journal, ws1Durable, ws2Durable
        >>

Done ==
    /\ phase = "done"
    /\ UNCHANGED vars

\* No workspace may point at the new branch before that rename is published.
AttachAfterPublish ==
    refPublished \/
        (ws1Visible = "old" /\ ws1Durable = "old" /\
         ws2Visible = "old" /\ ws2Durable = "old")

\* While any listed workspace still needs attachment, the journal must remain.
PublishedIntentRetained ==
    refPublished /\ (ws1Durable = "old" \/ ws2Durable = "old")
        => journal

\* A ref rename has one repository publication across retries.
PublishAtMostOnce ==
    publishCount <= 1

\* Completion means every durable workspace attachment names the new branch.
RecoveryComplete ==
    phase = "done" /\ refPublished
        => ws1Durable = "new" /\ ws2Durable = "new"

NonCrashNext ==
    \/ PrepareJournal
    \/ PublishRef
    \/ AttachFirst
    \/ SyncFirst
    \/ AttachSecond
    \/ SyncSecond
    \/ AbortUnpublished
    \/ AbortIdle
    \/ RemoveJournal
    \/ Finish
    \/ Done

RecoveryProgress ==
    (<>[] [~Crash]_vars /\ WF_vars(NonCrashNext)) => <>(phase = "done")

Next ==
    \/ PrepareJournal
    \/ PublishRef
    \/ AttachFirst
    \/ SyncFirst
    \/ AttachSecond
    \/ SyncSecond
    \/ AbortUnpublished
    \/ AbortIdle
    \/ RemoveJournal
    \/ Finish
    \/ RepublishDuringRecovery
    \/ SkipSecondAndFinish
    \/ Crash
    \/ Done

Spec == Init /\ [][Next]_vars

=============================================================================
