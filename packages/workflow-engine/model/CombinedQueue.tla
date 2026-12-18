--------------------------- MODULE CombinedQueue --------------------------
EXTENDS RosterPull

\* Keys after the initial batch are fresh versions of parent 1.
\* Configurations can reserve two such keys and allow rank changes.
CONSTANT Uses, Policy, Urgent
Editable == {}
OneStream == {3}
Seed == {1,2} \cup Streams
Versions == Keys \ (Streams \cup {2})
ASSUME Urgent \subseteq Keys /\ Editable \subseteq Keys
ASSUME Refill /\ Membership = "Fair" /\ Streams \in {{3}, {3,4}} /\ Size \notin Streams
ASSUME Policy \in {"Fair", "Churn", "Early", "Blocked", "Stale", "Local", "SkipHead",
                   "Cascade", "Leak", "Switch", "Passive", "EditSpin", "Reset", "Short",
                   "ForgetTurn", "Inherit", "Omit", "Defer", "ReservePeer",
                   "MissPeers", "RevokePeers", "AnySpare", "LocalSpare", "SerialSpare"}
Both == [j \in Keys |-> CASE j \in Versions -> {1,2} [] j = 3 -> {1} [] OTHER -> {2}]
Split == [j \in Keys |-> IF j \in Versions THEN {1} ELSE {2}]
NoLocks == [j \in Keys |-> {}]
\* Both streams need a shared third resource as well as one side of the parent.
Contended == [j \in Keys |-> IF j \in Streams THEN Both[j] \cup {3} ELSE Both[j]]
VARIABLES owed, high
state == <<system, owed, high>>
\* Fresh keys are allocated consecutively, so the latest version follows
\* from the admitted keys, independently of the child edge.
Parent == IF q.known = Seed THEN 1 ELSE Cardinality(q.known)
BatchWith(team) ==
    /\ q = [Empty EXCEPT !.known = Seed, !.line = [j \in Seed |-> j], !.deps[2] = {1}]
    /\ online = TRUE /\ reports = Idle /\ revoked = {} /\ InitCallsWith(Workers \ team)
    /\ present = team /\ owed = FALSE /\ high = Urgent
Batch == BatchWith(Workers)

\* A cancellation can be repaired. Replacement transfers a queued
\* position and redirects its child, even while the old writer drains.
ChangeParent ==
    /\ online /\ q.known # Keys /\ Parent \notin q.done
    /\ (\/ /\ Parent \notin q.cancelled
           /\ q' = IF Policy = "Cascade" THEN Cancel(Cancel(q, Parent), 2) ELSE Cancel(q, Parent)
        \/ LET next == Replace(q, Parent, Cardinality(q.known) + 1, {})
           IN q' = IF Policy = "Stale" \/ (Policy = "Short" /\ Parent # 1)
                 THEN [next EXCEPT !.deps[2] = {Parent}] ELSE next)
    /\ last' = CASE Policy = "ForgetTurn" -> [j \in Keys |-> 0]
                  [] Policy = "Inherit" /\ q'.known # q.known ->
                       [last EXCEPT ![Parent] = 0, ![q'.successor[Parent]] = last[Parent]]
                  [] OTHER -> [last EXCEPT ![Parent] = 0]
    /\ scan' = TRUE
    /\ UNCHANGED <<ack, box, online, present, awake, missed, reports, revoked, owed, high>>

Ready == {j \in Queued(q) : Eligible(q, j)}
First(jobs) == SelectSeq(q.line, LAMBDA j : j \in jobs)[1]
Available == {j \in Ready :
    /\ ~(Policy = "Blocked" /\ j = 2 /\ 1 \in q.cancelled)
    /\ \A k \in Active(q) :
        (Policy = "Early" /\ k \in Fenced(q)) \/ Uses[j] \cap Uses[k] = {}}
\* Fault controls isolate a fresh stream after the ordinary jobs finish.
\* A successful peer can mask starvation of the other consumer.
FreshStream == 2 \in q.done /\ last[3] = 0 /\ 1 \notin missed
Wake ==
    /\ Available # {}
    /\ Signal(IF Policy = "Omit" /\ FreshStream /\ 1 \in IdleWorkers
              THEN awake \cup {1} ELSE IdleWorkers \cap present)
    /\ UNCHANGED <<present, owed, high>>

\* A promotion can change whose turn it is after a peer already polled.
\* On demotion of available work, serve the oldest ready job before
\* allowing another override. Further edits cannot rearm a protected scan.
Reprioritize ==
    /\ online
    /\ \E j \in Editable \cap (Current(q) \ (q.done \cup q.cancelled)) :
        /\ high' = IF j \in high THEN high \ {j} ELSE high \cup {j}
        /\ owed' = (owed \/ (Policy # "Switch" /\ j \in high \cap Available))
        /\ scan' = (scan \/ Policy = "EditSpin" \/
                    (Policy # "Passive" /\ ~owed /\ j \in Available))
    /\ UNCHANGED <<durable, present, online, reports, revoked, awake, missed>>

\* When the head cannot start, protect the oldest runnable alternative
\* across the pool. A caller can still take work disjoint from both.
FairChoices(head, pool, jobs) ==
    IF head \in pool THEN {head}
    ELSE LET spare == {j \in pool : Uses[j] \cap Uses[head] = {}}
             mine == spare \cap jobs
         IN IF mine = {} \/ Policy = "AnySpare" THEN mine
            ELSE LET first == First(spare)
                     allowed == {j \in mine : j = first \/ Uses[j] \cap Uses[first] = {}}
                 IN CASE Policy = "LocalSpare" -> {First(mine)}
                      [] Policy = "SerialSpare" -> {first}
                      [] OTHER -> IF allowed = {} THEN {} ELSE {First(allowed)}

\* Only runnable urgent work can override the fair choice. Filter by
\* caller last, so an empty pull cannot steal a peer's turn.
Offers(w) ==
    LET turn == [j \in Available |-> Turn(w, j)]
        jobs == {j \in DOMAIN turn : turn[j] = w}
        pool == {j \in DOMAIN turn : turn[j] \in IdleWorkers}
        priority == IF Policy = "Leak" THEN Streams ELSE high
        fast == (IF Policy = "Local" THEN jobs ELSE pool) \cap priority
    IN IF jobs = {} THEN {}
       ELSE jobs \cap (IF ~owed /\ fast # {} THEN {First(fast)}
                       ELSE FairChoices(First(Ready), IF Policy = "SkipHead" THEN jobs ELSE pool, jobs))
WaitForPeer(w) == w = 2 /\ 1 \in awake /\ FreshStream
Pull(w) ==
    /\ ~(Policy = "Defer" /\ WaitForPeer(w))
    /\ RespondTo(w, IF Policy = "ReservePeer" /\ WaitForPeer(w) THEN {} ELSE Offers(w))
    /\ UNCHANGED <<present, high>>
    /\ owed' = IF q.running[w] = q'.running[w] THEN owed
               ELSE (Urgent # {} \/ Editable # {}) /\ q'.running[w] # First(Ready)

\* Fault controls. A late stop corrupts the status of unrelated workers.
BadStop(w) ==
    /\ Policy \in {"MissPeers", "RevokePeers"} /\ q.running[w] \in Fenced(q)
    /\ Report(w, FALSE)
    /\ missed' = IF Policy = "MissPeers" THEN missed \cup IdleWorkers ELSE missed
    /\ revoked' = IF Policy = "RevokePeers"
                  THEN revoked \cup {v \in Workers : reports[v] = 2 /\ q.running[v] \notin Fenced(q)}
                  ELSE revoked
    /\ UNCHANGED <<durable, awake, online, scan>>
Move ==
    \/ ChangeParent \/ Reprioritize \/ Wake \/ \E w \in Workers : Pull(w)
    \/ /\ \E w \in Workers : Join(w) \/ Leave(w)
       /\ owed' = (owed /\ Policy # "Churn") /\ UNCHANGED high
    \/ /\ UNCHANGED <<present, owed>>
       /\ (Crash \/ Restart \/ \E w \in Workers : Stop(w) \/ Collect(w) \/ BadStop(w))
       /\ high' = IF Policy = "Reset" /\ ~online THEN Urgent ELSE high
Run == Batch /\ [][Move]_state

Linked ==
    /\ Current(q) = {Parent, 2} \cup Streams
    /\ \A v \in Retired(q) : q.successor[v] = IF v = 1 THEN Cardinality(Seed) + 1 ELSE v + 1
    /\ \A j \in Current(q) : q.deps[j] = IF j = 2 THEN {Parent} ELSE {}
Exclusive == \A j,k \in Active(q) : j = k \/ Uses[j] \cap Uses[k] = {}
\* Observe availability independently of the selection order. Missing
\* workers are skipped, except for the one who is actually making the call.
Unblocked(j) ==
    /\ q.deps[j] \subseteq q.done
    /\ \A k \in Active(q) : Uses[j] \cap Uses[k] = {}
Possible(w, j) ==
    /\ Unblocked(j)
    /\ \E v \in Workers :
        /\ q.running[v] = 0 /\ v \in present /\ (v = w \/ v \notin missed)
        /\ NextInOrder(v, j, (Workers \ missed) \cup {w})
\* Audit an empty reply by position and retry distance. A peer's hint
\* alone never reserves a job. A busy retry owner can still block it.
ClaimDue(w) ==
    LET urgent == {i \in DOMAIN q.line : q.line[i] \in high /\ Possible(w, q.line[i])}
        order == IF ~owed /\ urgent # {} THEN urgent
                 ELSE {i \in DOMAIN q.line : Eligible(q, q.line[i])}
    IN \E i \in order :
        /\ \A h \in order : i <= h
        /\ IF Possible(w, q.line[i]) THEN NextInOrder(w, q.line[i], Workers \ missed)
           ELSE LET spare == {k \in DOMAIN q.line :
                        Possible(w, q.line[k]) /\ Uses[q.line[k]] \cap Uses[q.line[i]] = {}}
                IN \E h \in spare :
                    /\ \A k \in spare : h <= k
                    /\ \E k \in spare :
                        /\ NextInOrder(w, q.line[k], Workers \ missed)
                        /\ (k = h \/ Uses[q.line[k]] \cap Uses[q.line[h]] = {})
JustifiedEmpty == [][\A w \in awake \ awake' :
    w \notin missed' /\ q'.running[w] = 0 => ~ClaimDue(w)]_state

StartsClear == ~owed /\ high = Urgent
Protected == [][LET granted == Active(q') \ Active(q) IN
    IF granted = {} THEN
        owed' = (owed \/ \E j \in (high \ high') \cap Queued(q) : Unblocked(j))
    ELSE \A i \in DOMAIN q.line :
        (Eligible(q, q.line[i]) /\ \A h \in 1..(i-1) : ~Eligible(q, q.line[h])) =>
            /\ owed' = ((Urgent # {} \/ Editable # {}) /\ q.line[i] \notin granted)
            /\ ((owed \/ granted \cap high = {}) /\ q.line[i] \notin granted =>
                 \A w \in IdleWorkers : q'.running[w] # 0 =>
                     ~Possible(w, q.line[i]) /\ Uses[q'.running[w]] \cap Uses[q.line[i]] = {})
    ]_state
Priority == [][~owed => \A w \in IdleWorkers : q'.running[w] # 0 =>
    \A i \in DOMAIN q.line :
        (q.line[i] \in high /\ Possible(w, q.line[i])) =>
           \E h \in 1..i : q.line[h] = q'.running[w] /\ q.line[h] \in high
    ]_state

RankEdit == [][high # high' =>
    LET changed == (high \ high') \cup (high' \ high) IN
    /\ online /\ UNCHANGED <<durable, present, online, reports, revoked, awake, missed>>
    /\ Cardinality(changed) = 1
    /\ changed \subseteq (Editable \cap Current(q)) \ (q.done \cup q.cancelled)
    ]_state
HistoryOK == [][
    /\ PreservesHistory(q, q')
    /\ (q.cancelled # q'.cancelled => Parent \notin q.done /\ q' = Cancel(q, Parent))
    /\ (q.known # q'.known => Parent \notin q.done /\
          q'.known \ q.known = {q'.successor[Parent]} /\ Retired(q') \ Retired(q) = {Parent})
    ]_state

\* Fairness covers supervision and resolving a wake by a pull or timeout.
\* No individual job or successful call is assumed fair.
Fair == Host /\ WF_state(Wake) /\ \A w \in Workers : WF_state(Pull(w))
\* No response assumption on the pool. Even if every hint times out,
\* recurring opportunities must reach idle residents and rotating staff.
WakeCoverage == (Fair /\ []<>(\E j \in Queued(q) : Unblocked(j))) =>
    /\ (<>[](present # {}) => []<>(awake # {}))
    /\ \A w \in Workers : <>[](w \in present) => []<>(w \in awake)
\* A flickering guard can evade weak fairness while a hint stays pending.
WakeResolved == \A w \in Workers :
    WF_state(Pull(w)) => ((w \in awake) ~> (w \notin awake))
\* Do not assume cleanup here. Even with a stuck owner, empty polls
\* must settle once the queue and membership stop changing.
QuietPool == (Uptime /\ (\A w \in Workers : WF_state(Pull(w)) /\ Responsive(w))
              /\ <>[][UNCHANGED <<q, present>>]_state) => <>[](awake = {})
Pickup == (Fair /\ []<>(missed # Workers)) => WaitersServed
\* A report is provisional until the host collects it. A departure or
\* outage between the two steps revokes even a reported success.
Delivered(j) == \E w \in Workers :
    q.running[w] = j /\ Succeeded(w) /\ q'.running[w] = 0
Turns == Fair => \A w \in Workers : Stays(w) =>
    /\ \A j \in Keys \ Streams :
        (j \in Ready) ~> (q.running[w] = j \/ j \in q.done \cup Fenced(q))
    /\ \A j \in Streams : []<>(q.running[w] = j) \/ []<><<Delivered(j)>>_state
Capable(j) == \E w \in Workers :
    Stays(w) /\ <>[](q.running[w] = j => reports[w] # 1)
Finish == Fair => \A j \in Keys \ Streams :
    Capable(j) => (j \in Ready ~> j \in q.done \cup Fenced(q))
Chain == (Fair /\ <>[](Parent \notin q.cancelled) /\
          (\A j \in Keys \ Streams : Capable(j))) => <>[](2 \in q.done)
Progress == Fair => \A j \in Streams : Capable(j) =>
    []<><<Delivered(j)>>_state
=============================================================================
