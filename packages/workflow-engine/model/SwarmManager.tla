-------------------------- MODULE SwarmManager ---------------------------
EXTENDS SwarmMembership, SwarmQueue

\* One authority per workflow. Each input commits in the same transaction
\* as its queue effect. The host supplies evidence and provisioning replies.
CONSTANT Qualified
ASSUME Seats \in 1..WorkerCount /\ Qualified \subseteq Workers /\ Policy = "Fair"
VARIABLE alerts
managed == <<state, membership, alerts>>
StartManager ==
    /\ BatchWith(InitialTeam)
    /\ events = <<>> /\ hires = <<>> /\ alerts = <<>>

\* Retiring an ID also fences its slot. Leave preserves the resources.
\* A previous departure already fenced the slot and still needs an event.
CanRetire(w) == w \in Team
Detach(w) == IF w \in present THEN Leave(w) ELSE UNCHANGED system
AgentFailed(w) ==
    /\ online /\ CanRetire(w)
    /\ events' = Append(events, FailureEvent(w, q.running[w]))
    /\ Detach(w) /\ UNCHANGED <<owed, high, hires, alerts>>

\* A provisioning reply names its predecessor. Allocate once in receipt
\* order. Neither termination nor a poll from the predecessor is required.
CanAdmit(w) == w \in Tickets /\ FreshID \in Workers
Admit(w) ==
    /\ CanAdmit(w) /\ Join(FreshID)
    /\ hires' = Append(hires, w)
    /\ UNCHANGED <<events, high, owed, alerts>>

\* The lead declares qualifications for the watched key. Report an
\* uncovered key once per team revision, even if other work progresses.
Pending == 1 \notin q.done \cup Fenced(q)
Warned == Len(alerts) > 0 /\ alerts[Len(alerts)].revision = Revision
NoExpert == Pending /\ Team # {} /\ Team \cap Qualified = {}
WarningDue == NoExpert /\ ~Warned
Warn ==
    /\ online /\ WarningDue
    /\ alerts' = Append(alerts, [job |-> 1, team |-> Team, revision |-> Revision])
    /\ UNCHANGED <<state, membership>>

\* A temporary rejoin cannot create a member. Ordinary queue operations,
\* including recovery, preserve all three histories.
AllowedBack == Team
KeepHistory == UNCHANGED <<membership, alerts>>
Serve == MoveFor(AllowedBack) /\ KeepHistory
=============================================================================
