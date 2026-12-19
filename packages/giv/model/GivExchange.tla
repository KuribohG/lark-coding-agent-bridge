---------------------------- MODULE GivExchange -----------------------------
\* A finite model of recoverable exchange in src/workspace/exchange.rs.
\*
\* Filesystems without RENAME_EXCHANGE implement exchange as three
\* RENAME_NOREPLACE moves while holding the exclusive workspace gate:
\*
\*   from -> kept,  to -> from,  kept -> to
\*
\* The durable journal records the two inode identities before the first move.
\* Recovery observes which of the four legal namespace layouts is present,
\* fsyncs that prefix, and performs the one move that advances the exchange.
\* After a rename but before its parent fsync, a crash may expose either the
\* old layout or the new one. Both are in the four-state prefix.
EXTENDS Naturals, FiniteSets

CONSTANT Mode
ASSUME Mode \in {
    "Normal",
    "ForgetJournal",
    "FinishEarly",
    "Overwrite",
    "ReuseDone"
}

\* `src` is `from`, `dst` is `to`, and `hold` is the hidden `exchange-data`
\* name. Inode value 0 means that the path is absent.
Initial == [src |-> 1, dst |-> 2, hold |-> 0]
AfterFrom == [src |-> 0, dst |-> 2, hold |-> 1]
AfterTo == [src |-> 2, dst |-> 0, hold |-> 1]
Final == [src |-> 2, dst |-> 1, hold |-> 0]

AllowedStates == {Initial, AfterFrom, AfterTo, Final}
IntermediateStates == {AfterFrom, AfterTo}

VARIABLES visible, durable, journal, phase, plan
vars == <<visible, durable, journal, phase, plan>>

Init ==
    /\ visible = Initial
    /\ durable = Initial
    /\ journal = FALSE
    /\ phase = "running"
    /\ plan = "none"

\* Normal recovery derives the unique movement from the exact identity triple.
\* ReuseDone intentionally treats the completed layout as the initial layout,
\* exposing what happens when recovery keeps running after success.
ExpectedPlan(state) ==
    IF state = Initial THEN "from"
    ELSE IF state = AfterFrom THEN "to"
    ELSE IF state = AfterTo THEN "kept"
    ELSE IF state = Final THEN "finish"
    ELSE "invalid"

ChosenPlan(state) ==
    IF Mode = "ReuseDone" /\ state = Final
    THEN "from"
    ELSE ExpectedPlan(state)

\* Apply the move selected from the observed layout. The overwrite mutant models
\* replacing a non-empty destination instead of using RENAME_NOREPLACE.
ApplyPlan(state, action) ==
    IF Mode = "Overwrite"
    THEN [src |-> 0, dst |-> state.src, hold |-> 0]
    ELSE CASE action = "from" ->
                  [state EXCEPT !.src = 0, !.hold = state.src]
           [] action = "to" ->
                  [state EXCEPT !.dst = 0, !.src = state.dst]
           [] action = "kept" ->
                  [state EXCEPT !.hold = 0, !.dst = state.hold]

\* write_record fsyncs exchange.json before the first rename.
WriteJournal ==
    /\ phase = "running"
    /\ ~journal
    /\ journal' = TRUE
    /\ UNCHANGED <<visible, durable, phase, plan>>

\* Recovery reads the three inode identities and selects one exact next step.
\* An identity triple outside the three legal prefixes fences for repair.
Observe ==
    /\ phase = "running"
    /\ journal
    /\ ChosenPlan(visible) # "invalid"
    /\ plan' = ChosenPlan(visible)
    /\ UNCHANGED <<visible, durable, journal, phase>>

\* finish() syncs every affected parent before performing or repeating a move.
\* This advances the crash-durable prefix to the layout recovery just observed.
Fence ==
    /\ phase = "running"
    /\ plan # "none"
    /\ journal
    /\ durable' = visible
    /\ phase' = "ready"
    /\ UNCHANGED <<visible, journal, plan>>

\* Every actual exchange move is one atomic rename and may occur only after the
\* observed prefix is durable.
Move ==
    /\ phase = "ready"
    /\ plan \in {"from", "to", "kept"}
    /\ visible' = ApplyPlan(visible, plan)
    /\ phase' = "running"
    /\ plan' = "none"
    /\ UNCHANGED <<durable, journal>>

\* The journal is removed only after recovery has observed and synced the final
\* layout. FinishEarly removes it before that fence, so a crash can roll the
\* namespace back after completion was reported.
Finish ==
    /\ ((phase = "ready") \/
        (Mode = "FinishEarly" /\ phase = "running"))
    /\ plan = "finish"
    /\ journal' = FALSE
    /\ phase' = "done"
    /\ plan' = "none"
    /\ UNCHANGED <<visible, durable>>

\* Rename is atomic, but a crash before parent-directory fsync may retain either
\* the observed layout or the version before the last move. The journal was
\* written durably before any move, so recovery still has the inode identities.
\* ForgetJournal models losing that durable record at the same crash.
Crash ==
    /\ phase \in {"running", "ready"}
    /\ (visible' = visible \/ visible' = durable)
    /\ durable' = durable
    /\ journal' =
        IF Mode = "ForgetJournal" THEN FALSE ELSE journal
    /\ phase' = "crashed"
    /\ plan' = "none"

Restart ==
    /\ phase = "crashed"
    /\ phase' = "running"
    /\ UNCHANGED <<visible, durable, journal, plan>>

AbortNoJournal ==
    /\ phase = "crashed"
    /\ ~journal
    /\ phase' = "aborted"
    /\ UNCHANGED <<visible, durable, journal, plan>>

Done ==
    /\ phase \in {"done", "aborted"}
    /\ UNCHANGED vars

Copies(layout, inode) ==
    (IF layout.src = inode THEN 1 ELSE 0)
    + (IF layout.dst = inode THEN 1 ELSE 0)
    + (IF layout.hold = inode THEN 1 ELSE 0)

\* An exchange moves the two original directories; it never duplicates or
\* destroys either identity, including across an interrupted rename.
ContentsConserved ==
    /\ Copies(visible, 1) = 1
    /\ Copies(visible, 2) = 1
    /\ Copies(durable, 1) = 1
    /\ Copies(durable, 2) = 1

\* Atomic renames preserve one of the four exact prefixes and never create an
\* ambiguous intermediate namespace.
NamespaceAllowed ==
    /\ visible \in AllowedStates
    /\ durable \in AllowedStates

\* Recovery can distinguish every intermediate layout from a different prefix
\* only while its durable inode journal is present.
JournalCoversIntermediates ==
    (visible \in IntermediateStates \/ durable \in IntermediateStates) => journal

\* Reporting completion means both crash-visible layouts reached the exchanged
\* state and the recovery record has been removed.
CompletionDurable ==
    phase = "done"
        => /\ visible = Final
           /\ durable = Final
           /\ ~journal

\* Before every movement the recovery plan is exactly the one selected by the
\* observed identity triple.
RecoveryPlanExact ==
    phase = "ready" => plan = ExpectedPlan(visible)

NonCrashNext ==
    \/ Restart
    \/ WriteJournal
    \/ Observe
    \/ Fence
    \/ Move
    \/ Finish
    \/ AbortNoJournal
    \/ Done

\* Under a finite crash prefix and fair scheduling of every non-crash step,
\* recovery cannot remain forever in one of the four legal prefix layouts.
RecoveryProgress ==
    (<>[] [~Crash]_vars /\ WF_vars(NonCrashNext))
        => <>(phase \in {"done", "aborted"})

Next ==
    \/ WriteJournal
    \/ Observe
    \/ Fence
    \/ Move
    \/ Finish
    \/ Crash
    \/ Restart
    \/ AbortNoJournal
    \/ Done

Spec == Init /\ [][Next]_vars

=============================================================================
