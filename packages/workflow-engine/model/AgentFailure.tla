--------------------------- MODULE AgentFailure --------------------------
EXTENDS Swarm, CombinedQueue

\* A temporary absence, timeout or failed attempt is insufficient evidence.
ValidEntry(cohort) == events' # events =>
    /\ online /\ online' /\ Len(events') = Len(events) + 1
    /\ \A i \in DOMAIN events : events'[i] = events[i]
    /\ LET e == events'[Len(events')] IN
        /\ e.agent \in lost \ Failed /\ e.job = q.running[e.agent]
        /\ e.needsStaff = (Len(events') = Cardinality(cohort))
    /\ UNCHANGED <<durable, reports, high, owed>>
Journal == [][ValidEntry(Workers)]_swarm

\* Check the entire public handoff at the event boundary, including
\* other members. The queue cannot observe an intermediate owner.
AtomicExit == [][Len(events') > Len(events) =>
    LET w == events'[Len(events')].agent IN
    /\ present' = present \ {w} /\ awake' = awake \ {w}
    /\ missed' = missed \cup {w} /\ scan' = (scan \/ w \in present)
    /\ Tickets' = Tickets \cup {w}
    /\ UNCHANGED <<durable, reports, high, owed, hires, alerts>>
    ]_swarm
Isolated ==
    /\ Failed \cap (present \cup awake) = {} /\ Failed \subseteq missed
    /\ \A w \in Failed : q.running[w] = 0 \/ w \in revoked
NoDeadCredit == [][\A w \in Failed :
    LET j == q.running[w] IN
    (j # 0 /\ q'.running[w] = 0 /\ j \notin Fenced(q)) =>
        j \in Queued(q') /\ j \notin q'.done /\ last'[j] = w
    ]_swarm

\* Fairness on Confirm cannot establish that SwarmStep admits it.
\* Check the visible effects of each input before assuming fairness.
LossReady == \A w \in Admitted \ lost :
    ENABLED (SwarmStep /\ lost' = lost \cup {w} /\ managed' = managed /\ late' = late)
ConfirmationReady == online => \A w \in lost \ Failed :
    ENABLED (SwarmStep /\ w \in Failed')

\* Check the work side of the same composition. A pending hint can time
\* out even when a silent worker cannot poll. Host supervision can still
\* report a stopped attempt after its owner has permanently departed.
HostReady ==
    IF ~online THEN ENABLED (SwarmStep /\ online')
    ELSE (scan /\ (IdleWorkers \cap present) \ awake # {}
          /\ \E j \in Queued(q) : Unblocked(j)) =>
         ENABLED (SwarmStep /\ awake' \ awake # {})
PollReady == online => \A w \in awake :
    /\ ENABLED (SwarmStep /\ online' /\ w \in present' \ awake' /\ w \in missed')
    /\ (w \notin lost \cap Silent => ENABLED (SwarmStep /\ w \notin awake' \cup missed'))
SettlementReady == online => \A w \in Workers \ IdleWorkers :
    IF reports[w] # 0 THEN ENABLED (SwarmStep /\ q'.running[w] = 0)
    ELSE /\ ENABLED (SwarmStep /\ reports'[w] = 1)
         /\ (w \notin lost \cup revoked /\ (q.running[w] # 1 \/ w \in Qualified) =>
                ENABLED (SwarmStep /\ reports'[w] = 2))

\* Unique ownership and permanent retirement imply the old slot drained.
\* Check input coverage as well as the effect of an observed delivery.
ReplayReady == \A w \in Workers :
    (online /\ q.running[w] # 0 /\ \E i \in DOMAIN events :
        events[i].agent # w /\ events[i].job = q.running[w]) =>
        ENABLED (Replay(w) /\ late' # late /\ SwarmStep)
NoAlias == [][late' # late => UNCHANGED <<managed, lost>>]_swarm

\* Eventual evidence is an environmental assumption. Reporting a loss
\* does not require cooperation, a free slot or any surviving worker.
Detection == Uptime /\ \A w \in Workers : WF_swarm(Confirm(w))
Reported == Detection => \A w \in Workers : (w \in lost) ~> (w \in Failed)
Reclaimed == Host =>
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
AllDown == (Detection /\ Host /\ <>(lost = Workers)) =>
    <>[](NeedsStaff /\ Active(q) = {} /\ awake = {} /\
         Queued(q) = Current(q) \ (q.done \cup q.cancelled))

\* Reach a handoff and then exhaustion in one run. The failed owner of
\* parent 1 cannot earn its success. The child still needs a new worker.
Unreached == ~(Len(events) = 2 /\ events[1].agent = 1 /\ events[1].job = 1
               /\ events[2].agent = 2 /\ events[2].job = 0 /\ NeedsStaff
               /\ 1 \in q.done /\ 2 \in Queued(q) /\ Active(q) = {})
=============================================================================
