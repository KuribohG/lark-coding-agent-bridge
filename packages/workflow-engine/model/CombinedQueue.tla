--------------------------- MODULE CombinedQueue --------------------------
EXTENDS SwarmQueue

\* Standalone queue contract. The manager checks the same obligations
\* with restricted admission and permanent departure.
Move == MoveFor(Workers)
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
    /\ online /\ UNCHANGED <<durable, present, online, reports, awake, missed>>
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
