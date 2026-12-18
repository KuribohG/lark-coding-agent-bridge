-------------------------- MODULE AgentStaffing --------------------------
EXTENDS AgentFailure

\* Seats are logical positions. Workers bounds the lifetime supply of
\* distinct incarnations. Qualified is the declared skill for job 1.
CONSTANT Seats, Qualified, Bug
ASSUME Seats \in 1..WorkerCount /\ Qualified \subseteq Workers /\ Defect = "Normal"
ASSUME Bug \in {"Normal", "Drop", "Amnesia", "Duplicate", "Bypass", "WaitDrain",
                "FirstOnly", "Alias", "Pretend", "Mute", "Speculate", "Repeat", "ForgetAlert"}
VARIABLES tickets, hires, alerts, late
staffState == <<failureState, tickets, hires, alerts, late>>
\* hires[i] identifies the failed predecessor of incarnation Seats + i.
Admitted == 1..(Seats + Len(hires))
Replaced == {hires[i] : i \in DOMAIN hires}
Team == Admitted \ Failed
StaffStart ==
    /\ BatchWith(1..Seats) /\ lost = {} /\ events = <<>>
    /\ tickets = {} /\ hires = <<>> /\ alerts = <<>> /\ late = FALSE

\* Each confirmed loss opens a position, including losses with a peer
\* still working. needsStaff also flags the loss of the last member.
Confirm(w) ==
    /\ RecordFailure(w, Admitted)
    /\ tickets' = IF Bug = "Drop" THEN tickets ELSE tickets \cup {w}
    /\ UNCHANGED <<hires, alerts, late>>

\* Provisioning consumes one durable request. A retry after a committed
\* join cannot consume that request again. No stop or idle slot is needed.
Hire ==
    /\ Admitted # Workers /\ (Bug # "FirstOnly" \/ hires = <<>>)
    /\ \E w \in (IF Bug = "Duplicate" THEN Failed ELSE tickets) :
        /\ (Bug # "WaitDrain" \/ q.running[w] = 0)
        /\ Join(Seats + Len(hires) + 1)
        /\ hires' = Append(hires, w) /\ tickets' = tickets \ {w}
    /\ UNCHANGED <<lost, events, high, owed, alerts, late>>

\* A delayed duplicate success for the same job can arrive even after
\* its original slot has drained. The bit makes delivery observable.
Replay ==
    /\ online
    /\ \E fresh \in Team, e \in DOMAIN events :
        /\ events[e].job # 0 /\ q.running[events[e].agent] = 0
        /\ q.running[fresh] = events[e].job /\ reports[fresh] = 0
        /\ reports' = IF Bug = "Alias" THEN [reports EXCEPT ![fresh] = 2] ELSE reports
    /\ late' = ~late
    /\ UNCHANGED <<durable, online, revoked, awake, missed, scan, present,
                   owed, high, lost, events, tickets, hires, alerts>>

\* One durable warning per confirmed team revision for the watched key.
\* A temporary absence does not change qualifications. An empty team
\* already has the last failure's needsStaff signal.
Revision == Len(events) + Len(hires)
Pending == 1 \notin q.done \cup Fenced(q)
Warned == Len(alerts) > 0 /\ alerts[Len(alerts)].revision = Revision
NoExpert == Pending /\ Team # {} /\ Team \cap Qualified = {}
Warn ==
    /\ online /\ Bug # "Mute" /\ Pending /\ Team # {}
    /\ (IF Bug = "Speculate" THEN Team \ missed ELSE Team) \cap Qualified = {}
    /\ (~Warned \/ (Bug = "Repeat" /\ Len(alerts) < 2 * WorkerCount))
    /\ alerts' = Append(alerts, [job |-> 1, team |-> Team, revision |-> Revision])
    /\ UNCHANGED <<failureState, tickets, hires, late>>

Schedule ==
    /\ Ordinary
    /\ (Bug = "Bypass" \/ present' \subseteq Admitted)
    /\ (Bug = "Pretend" \/ \A w \in Workers \ Qualified :
          q.running[w] = 1 /\ w \notin revoked => reports'[w] # 2)
    /\ tickets' = IF Bug = "Amnesia" /\ ~online THEN {} ELSE tickets
    /\ alerts' = IF Bug = "ForgetAlert" /\ ~online THEN <<>> ELSE alerts
    /\ UNCHANGED <<hires, late>>
StaffStep ==
    \/ Schedule \/ Hire \/ Warn \/ Replay
    \/ \E w \in Admitted : Confirm(w) \/
          (LoseAgent(w) /\ UNCHANGED <<tickets, hires, alerts, late>>)
StaffSpec == StaffStart /\ [][StaffStep]_staffState

PositionsOK ==
    /\ present \cup lost \subseteq Admitted /\ Admitted \subseteq Workers
    /\ tickets = Failed \ Replaced /\ Replaced \subseteq Failed
    /\ Cardinality(Replaced) = Len(hires)
    /\ Cardinality(Team) + Cardinality(tickets) = Seats
    /\ \A w \in Workers \ Admitted : q.running[w] = 0
StaffHistory == [][
    /\ ValidEntry(Admitted)
    /\ (hires' # hires =>
         /\ online /\ online' /\ Len(hires') = Len(hires) + 1
         /\ \A i \in DOMAIN hires : hires'[i] = hires[i]
         /\ hires'[Len(hires')] \in tickets
         /\ present' = present \cup {Seats + Len(hires')}
         /\ UNCHANGED <<durable, missed, awake, revoked, reports, events, high, owed>>)
    ]_staffState
NoAlias == [][late' # late =>
    UNCHANGED <<failureState, tickets, hires, alerts>>]_staffState
QualifiedResult == [][1 \in q'.done \ q.done =>
    \E w \in Qualified : q.running[w] = 1 /\ w \notin revoked]_staffState
AlertHistory == [][alerts' # alerts =>
    /\ online /\ online' /\ NoExpert /\ ~Warned
    /\ alerts' = Append(alerts, [job |-> 1, team |-> Team, revision |-> Revision])
    /\ UNCHANGED <<failureState, tickets, hires, late>>]_staffState

\* Reporting and provisioning need neither polling nor termination.
Escalated == (Uptime /\ WF_staffState(Warn)) => (NoExpert ~> (Warned \/ ~NoExpert))
Provision == Uptime /\ WF_staffState(Hire) /\ \A w \in Workers : WF_staffState(Confirm(w))
Restaffed == Provision => \A w \in Workers :
    (w \in lost) ~> (w \in Failed /\ (w \in Replaced \/ Admitted = Workers))
Exhausted == (Provision /\ Host /\ <>(lost = Workers)) =>
    <>[](NeedsStaff /\ Cardinality(tickets) = Seats /\ Active(q) = {} /\ awake = {} /\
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
