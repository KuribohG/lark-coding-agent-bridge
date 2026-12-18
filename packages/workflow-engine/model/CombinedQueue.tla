--------------------------- MODULE CombinedQueue --------------------------
EXTENDS RosterPull

\* 1 is the parent of 2. Size is reserved for its replacement. The other
\* keys refill independently of priority. Every attempt keeps all resources until
\* collection, including a revoked writer on a retired version.
CONSTANT Uses, Policy, Urgent
ASSUME Urgent \subseteq Keys
ASSUME Refill /\ Membership = "Fair"
ASSUME Policy \in {"Fair", "Churn", "Early", "Blocked", "Stale", "Local", "SkipHead", "Cascade", "Leak"}
Both == [j \in Keys |-> CASE j \in {1, Size} -> {1,2} [] j = 3 -> {1} [] OTHER -> {2}]
Split == [j \in Keys |-> IF j \in {1, Size} THEN {1} ELSE {2}]
VARIABLE owed
state == <<system, owed>>
Batch ==
    /\ q = [Empty EXCEPT !.known = 1..(Size-1), !.line = [j \in 1..(Size-1) |-> j],
                         !.deps[2] = {1}]
    /\ online = TRUE /\ reports = Idle /\ revoked = {} /\ InitCalls
    /\ present = Workers /\ owed = FALSE

\* A cancellation can be repaired. Replacement transfers a queued
\* position and redirects its child, even while the old writer drains.
ChangeParent ==
    /\ online /\ 1 \in Current(q) \ q.done
    /\ (\/ /\ 1 \notin q.cancelled
           /\ q' = IF Policy = "Cascade" THEN Cancel(Cancel(q, 1), 2) ELSE Cancel(q, 1)
        \/ LET next == Replace(q, 1, Size, {})
           IN q' = IF Policy = "Stale" THEN [next EXCEPT !.deps[2] = {1}] ELSE next)
    /\ last' = [last EXCEPT ![1] = 0] /\ scan' = TRUE
    /\ UNCHANGED <<ack, box, online, present, awake, missed, reports, revoked, owed>>

Ready == {j \in Queued(q) : Eligible(q, j)}
First(jobs) == SelectSeq(q.line, LAMBDA j : j \in jobs)[1]
Available == {j \in Ready :
    /\ ~(Policy = "Blocked" /\ j = 2 /\ 1 \in q.cancelled)
    /\ \A k \in Active(q) :
        (Policy = "Early" /\ k \in Fenced(q)) \/ Uses[j] \cap Uses[k] = {}}
Wake ==
    /\ Available # {} /\ Signal(IdleWorkers \cap present)
    /\ UNCHANGED <<present, owed>>

\* Protect the oldest ready job. Other work may use disjoint resources
\* only while that job cannot start. This rule has no priority state.
FairChoices(head, pool) ==
    IF head \in pool THEN {head} ELSE {j \in pool : Uses[j] \cap Uses[head] = {}}

\* Only runnable urgent work can override the fair choice. Filter by
\* caller last, so an empty pull cannot steal a peer's turn.
Offers(w) ==
    LET turn == [j \in Available |-> Turn(w, j)]
        jobs == {j \in DOMAIN turn : turn[j] = w}
        pool == {j \in DOMAIN turn : turn[j] \in IdleWorkers}
        priority == IF Policy = "Leak" THEN Streams ELSE Urgent
        fast == (IF Policy = "Local" THEN jobs ELSE pool) \cap priority
    IN IF jobs = {} THEN {}
       ELSE jobs \cap (IF ~owed /\ fast # {} THEN {First(fast)}
                       ELSE FairChoices(First(Ready), IF Policy = "SkipHead" THEN jobs ELSE pool))
Pull(w) ==
    /\ RespondTo(w, Offers(w)) /\ UNCHANGED present
    /\ owed' = IF q.running[w] = q'.running[w] THEN owed
               ELSE Urgent # {} /\ q'.running[w] # First(Ready)
Move ==
    \/ ChangeParent \/ Wake \/ \E w \in Workers : Pull(w)
    \/ /\ \E w \in Workers : Join(w) \/ Leave(w)
       /\ owed' = (owed /\ Policy # "Churn")
    \/ /\ UNCHANGED <<present, owed>>
       /\ (Crash \/ Restart \/ \E w \in Workers : Stop(w) \/ Collect(w))
Run == Batch /\ [][Move]_state

Parent == IF Size \in q.known THEN Size ELSE 1
Linked ==
    /\ Current(q) = {Parent, 2} \cup Streams
    /\ \A j \in Current(q) : q.deps[j] = IF j = 2 THEN {Parent} ELSE {}
Exclusive == \A j,k \in Active(q) : j = k \/ Uses[j] \cap Uses[k] = {}
\* Observe availability independently of the selection order. Missing
\* workers are skipped, except for the one who is actually making the call.
Possible(w, j) ==
    /\ q.deps[j] \subseteq q.done
    /\ \A k \in Active(q) : Uses[j] \cap Uses[k] = {}
    /\ \E v \in Workers :
        /\ q.running[v] = 0 /\ v \in present /\ (v = w \/ v \notin missed)
        /\ NextInOrder(v, j, (Workers \ missed) \cup {w})
StartsClear == ~owed
Protected == [][LET granted == Active(q') \ Active(q) IN
    IF granted = {} THEN UNCHANGED owed
    ELSE \A i \in DOMAIN q.line :
        (Eligible(q, q.line[i]) /\ \A h \in 1..(i-1) : ~Eligible(q, q.line[h])) =>
            /\ owed' = (Urgent # {} /\ q.line[i] \notin granted)
            /\ ((owed \/ granted \cap Urgent = {}) /\ q.line[i] \notin granted =>
                 \A w \in IdleWorkers : q'.running[w] # 0 =>
                     ~Possible(w, q.line[i]) /\ Uses[q'.running[w]] \cap Uses[q.line[i]] = {})
    ]_state
Priority == [][~owed => \A w \in IdleWorkers : q'.running[w] # 0 =>
    \A i \in DOMAIN q.line :
        (q.line[i] \in Urgent /\ Possible(w, q.line[i])) =>
           \E h \in 1..i : q.line[h] = q'.running[w] /\ q.line[h] \in Urgent
    ]_state

HistoryOK == [][
    /\ PreservesHistory(q, q')
    /\ (q.cancelled # q'.cancelled => 1 \in Current(q) \ q.done /\ q' = Cancel(q, 1))
    /\ (q.known # q'.known => 1 \in Current(q) \ q.done /\ q'.successor[1] = Size)
    ]_state

\* Fairness covers supervision and resolving a wake by a pull or timeout.
\* No individual job or successful call is assumed fair.
Fair == Host /\ WF_state(Wake) /\ \A w \in Workers : WF_state(Pull(w))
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
