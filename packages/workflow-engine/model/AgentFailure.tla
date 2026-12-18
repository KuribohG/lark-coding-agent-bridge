--------------------------- MODULE AgentFailure --------------------------
EXTENDS CombinedQueue

\* An ID denotes one agent incarnation. Silent agents stop polling.
\* Other permanently broken agents can still pull and report failures.
CONSTANT Silent, Defect
ASSUME Silent \subseteq Workers /\ Policy = "Fair"
ASSUME Defect \in {"Normal", "Transient", "Duplicate", "Forget", "Revive",
                   "Absent", "WrongJob", "NoSignal", "WaitAgent"}
VARIABLES lost, events
failureState == <<state, lost, events>>
Failed == {events[i].agent : i \in DOMAIN events}
StartAgents == Batch /\ lost = {} /\ events = <<>>

\* Environment truth, invisible to selection. A loss can precede detection
\* by any number of steps, including a crash or a voluntary departure.
LoseAgent(w) ==
    /\ w \notin lost /\ lost' = lost \cup {w}
    /\ UNCHANGED <<state, events>>

\* The durable event and loss of authority are one decision. Replaying a
\* notification for the same incarnation adds no event. The job describes
\* the slot at this decision, even if the worker already left the roster.
RecordFailure(w, cohort) ==
    /\ online /\ (w \in lost \/ (Defect = "Transient" /\ w \in missed))
    /\ (w \notin Failed \/ (Defect = "Duplicate" /\ Len(events) < WorkerCount))
    /\ (Defect # "Absent" \/ w \in present)
    /\ events' = Append(events, [agent |-> w,
          job |-> IF Defect = "WrongJob" THEN 0 ELSE q.running[w],
          needsStaff |-> (Defect # "NoSignal" /\ Failed \cup {w} = cohort)])
    /\ IF w \in present THEN Leave(w) ELSE UNCHANGED system
    /\ UNCHANGED <<lost, owed, high>>
AgentFailed(w) == RecordFailure(w, Workers)

\* Existing reports can win a race with detection. A failed owner's
\* delayed success after revocation can confirm a stop but earns no credit.
CanStop(w) == Defect # "WaitAgent" \/ w \notin Failed
Ordinary ==
    /\ Move
    /\ (Defect = "Revive" \/ present' \cap Failed = {})
    /\ \A w \in lost :
         /\ (w \in Silent \cap (awake \ awake') => w \in missed')
         /\ (reports[w] = 0 /\ reports'[w] # 0 =>
              CanStop(w) /\ (reports'[w] = 1 \/ w \in revoked))
    /\ events' = IF Defect = "Forget" /\ ~online THEN <<>> ELSE events
    /\ UNCHANGED lost
FailureStep == Ordinary \/ \E w \in Workers : LoseAgent(w) \/ AgentFailed(w)
FailureSpec == StartAgents /\ [][FailureStep]_failureState

\* A temporary absence, timeout or failed attempt is insufficient evidence.
ValidEntry(cohort) == events' # events =>
    /\ online /\ online' /\ Len(events') = Len(events) + 1
    /\ \A i \in DOMAIN events : events'[i] = events[i]
    /\ LET e == events'[Len(events')] IN
        /\ e.agent \in lost \ Failed /\ e.job = q.running[e.agent]
        /\ e.needsStaff = (Len(events') = Cardinality(cohort))
    /\ UNCHANGED <<durable, reports, high, owed>>
Journal == [][ValidEntry(Workers)]_failureState
Isolated ==
    /\ Failed \cap (present \cup awake) = {} /\ Failed \subseteq missed
    /\ \A w \in Failed : q.running[w] = 0 \/ w \in revoked
NoDeadCredit == [][\A w \in Failed :
    LET j == q.running[w] IN
    (j # 0 /\ q'.running[w] = 0 /\ j \notin Fenced(q)) =>
        j \in Queued(q') /\ j \notin q'.done /\ last'[j] = w
    ]_failureState

\* Eventual evidence is an environmental assumption. Reporting a loss
\* does not require cooperation, a free slot or any surviving worker.
Detection == Uptime /\ \A w \in Workers : WF_failureState(AgentFailed(w))
Reported == Detection => \A w \in Workers : (w \in lost) ~> (w \in Failed)
Reclaimed == (Uptime /\ \A w \in Workers :
    WF_failureState(CanStop(w) /\ Stop(w) /\ UNCHANGED <<present, high, owed, lost, events>>)
    /\ WF_vars(Collect(w))) =>
    \A w \in Workers : (w \in Failed) ~> (q.running[w] = 0)
Handoff == (Detection /\ Fair /\ <>(Failed # {}) /\
            (\E w \in Workers : [](w \notin lost) /\ Stays(w))) => WaitersServed

\* Only an actual survivor can provide execution capability. A worker
\* permanently excluded from grants would never report another failure.
Survivor(j) == \E w \in Workers :
    [](w \notin lost) /\ Stays(w) /\ <>[](q.running[w] = j => reports[w] # 1)
Recovered == (Detection /\ Fair /\ <>(Failed # {})) =>
    /\ \A j \in Keys \ Streams :
        Survivor(j) => (j \in Ready ~> j \in q.done \cup Fenced(q))
    /\ \A j \in Streams : Survivor(j) => []<><<Delivered(j)>>_state

\* Reporting exhaustion must not wait for cleanup. Settling all old slots
\* additionally requires the host to confirm termination and collect.
NeedsStaff == Len(events) > 0 /\ events[Len(events)].needsStaff
AllDown == (Detection /\ Host /\ <>(lost = Workers)) =>
    <>[](NeedsStaff /\ Active(q) = {} /\ awake = {} /\
         Queued(q) = Current(q) \ (q.done \cup q.cancelled))

\* Reach a handoff and then exhaustion in one run. The failed owner of
\* parent 1 cannot earn its success. The child still needs a new worker.
Unreached == ~(Len(events) = 2 /\ events[1].agent = 1 /\ events[1].job = 1
               /\ events[2].agent = 2 /\ events[2].job = 0 /\ NeedsStaff
               /\ 1 \in q.done /\ 2 \in Queued(q) /\ Active(q) = {})
=============================================================================
