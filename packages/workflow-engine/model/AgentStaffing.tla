-------------------------- MODULE AgentStaffing --------------------------
EXTENDS AgentFailure

PositionsOK ==
    /\ present \cup lost \subseteq Admitted /\ Admitted \subseteq Workers
    /\ Team = {w \in Workers : w <= Seats + Len(hires)
                               /\ \A i \in DOMAIN events : events[i].agent # w}
    /\ Replaced \subseteq Failed /\ Tickets \cap Replaced = {}
    /\ Cardinality(Replaced) = Len(hires)
    /\ Cardinality(Team) + Cardinality(Tickets) = Seats
    /\ \A w \in Workers \ Admitted : q.running[w] = 0

\* Independently count empty positions. The most recent event may
\* still say needsStaff after a hire and a live team may be all away.
DemandOK == NeedsStaff = (Cardinality(Tickets) = Seats)
StaffHistory == [][
    /\ ValidEntry(Admitted)
    /\ (hires' # hires =>
         /\ online /\ online' /\ Len(hires') = Len(hires) + 1
         /\ \A i \in DOMAIN hires : hires'[i] = hires[i]
         /\ hires'[Len(hires')] \in Tickets
         /\ Tickets' = Tickets \ {hires'[Len(hires')]}
         /\ present' = present \cup {Seats + Len(hires')}
         /\ UNCHANGED <<durable, missed, awake, reports, events, high, owed>>)
    ]_swarm
QualifiedResult == [][1 \in q'.done \ q.done =>
    \E w \in Qualified : q.running[w] = 1 /\ w \notin revoked]_swarm

\* Audit the public job and recorded notices independently of the
\* manager's gap, revision and de-duplication predicates.
Uncovered ==
    /\ 1 \in (Queued(q) \cup Active(q)) \ (q.cancelled \cup Retired(q))
    /\ Team # {} /\ \A w \in Qualified : w \notin Team
Notice == [job |-> 1, team |-> Team, revision |-> Cardinality(Failed) + Cardinality(Replaced)]
Notified == \E i \in DOMAIN alerts : alerts[i] = Notice
AlertHistory == [][alerts' # alerts =>
    /\ online /\ online' /\ Uncovered /\ ~Notified
    /\ alerts' = Append(alerts, Notice)
    /\ UNCHANGED <<state, membership, lost, late>>]_swarm

\* Inspect every outstanding predecessor, including one still executing.
AdmissionReady == (online /\ Seats + Len(hires) < WorkerCount) =>
    \A w \in Failed \ Replaced : ENABLED (SwarmStep /\ hires' = Append(hires, w))
AlertReady == (online /\ Uncovered /\ ~Notified) =>
    ENABLED (SwarmStep /\ alerts' = Append(alerts, Notice))

\* Reporting and provisioning need neither polling nor termination.
Escalated == (Uptime /\ WF_managed(Warn)) => (Uncovered ~> (Notified \/ ~Uncovered))
Provision == Uptime /\ WF_swarm(Hire) /\ \A w \in Workers : WF_swarm(Confirm(w))
Restaffed == Provision => \A w \in Workers :
    (w \in lost) ~> (w \in Failed /\ (w \in Replaced \/ Admitted = Workers))
Exhausted == (Provision /\ Host /\ <>(lost = Workers)) =>
    <>[](NeedsStaff /\ Cardinality(Tickets) = Seats /\ Active(q) = {} /\ awake = {} /\
         Queued(q) = Current(q) \ (q.done \cup q.cancelled))
\* Require enough losses to need the final incarnation. Do not assume
\* admission, a grant, or the return of the failed owner's job.
Resumed ==
    LET final == WorkerCount IN
    (Provision /\ Fair /\ <>(Cardinality(lost) >= WorkerCount - Seats)
     /\ [](final \notin lost) /\ final \in Qualified
     /\ <>[](final \in Admitted => final \in present) /\ Responsive(final)
     /\ <>[](q.running[final] = 1 => reports[final] # 1))
    => <>(1 \in q.done \cup Fenced(q))
=============================================================================
