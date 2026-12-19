--------------------------- MODULE CrossQueue ---------------------------
EXTENDS QueueChoice, FiniteSets

\* One consumer per named queue. Each successful x or y adds a new job at
\* the tail. The parent p needs both locks. Its child c needs just y.
\* A turn can survive completion and poll again without releasing its slot.
CONSTANT Fault
VARIABLES limit, shared, urgent, line, turns, used, held, done, owed, incident, revoked, extra
settings == <<limit, shared, urgent>>
state == <<settings, line, turns, used, held, done, owed, incident, revoked, extra>>
Streams == {"x","y"}
Jobs == Streams \cup {"p","c"}
Workers == Jobs \cup {"r"}
Job(w) == IF w = "r" THEN "p" ELSE w
Locks(j) == CASE j = "p" -> Streams [] j = "c" -> {"y"} [] OTHER -> {j}
Trees == {{}, {"x","p"}, {"y","p"}, {"x","c"}}
Failed == incident \in {"failed","hired"}
Worker(j) == IF j # "p" THEN j ELSE CASE incident = "hired" -> "r" [] Failed -> "" [] OTHER -> "p"
Pending == {line[i] : i \in DOMAIN line}
Ready == {j \in Pending : Worker(j) # "" /\ (j # "c" \/ "p" \in done)}
Free(j) == \A w \in held : Locks(j) \cap Locks(Job(w)) = {}
First(pool) == IF pool = {} THEN "" ELSE FirstIn(line, pool)
Oldest == First(Ready)
Fits(w, others) ==
    /\ Cardinality(others) < limit
    /\ (w \notin shared \/ others \cap shared = {})

\* Start just after the parent and child arrive, with producers already
\* running up to capacity. Settings stay fixed throughout one execution.
Start(n, tree, high) ==
    /\ limit = n /\ shared = tree /\ urgent = high
    /\ held = IF n = 1 THEN {"x"} ELSE Streams
    /\ turns = held /\ used = held
    /\ line = IF n = 1 THEN <<"y","p","c">> ELSE <<"p","c">>
    /\ owed = FALSE /\ done = {} /\ incident = "none" /\ revoked = FALSE /\ extra = {}
Init == \E n \in 1..4, tree \in Trees, high \in SUBSET Streams : Start(n, tree, high)

\* Only the mutant removes a queue from the order when somebody other
\* than the caller still occupies its workspace.
View(w) == IF Fault = "HideBusy"
           THEN First({j \in Ready : Worker(j) \in turns \/ Fits(Worker(j), turns \ {w})})
           ELSE Oldest
Bypass(j) == j \in urgent /\ (~owed \/ Fault = "IgnoreDebt")
Offer(w) ==
    LET j == Job(w)
        h == View(w)
    IN /\ j \in Ready /\ Worker(j) = w /\ Free(j)
       /\ \/ j = h \/ Bypass(j)
          \/ /\ Locks(j) \cap Locks(h) = {}
             /\ ~(Fault # "KeepSlot" /\ w \in used /\ Worker(h) \notin turns /\ Free(h)
                   /\ Fits(Worker(h), turns \ {w}) /\ ~Fits(Worker(h), turns))

\* Dispatch ranks eligible pulls by urgency and then queue position.
\* Replay and mail to the superseded owner can each wake an extra
\* turn once. Such a turn must still poll under the same grant rules.
\* A consumer waiting to poll can reserve a hint for the next start.
\* The awakened consumer must still compete at its poll.
Hinted == {v \in turns \ held : Offer(v)}
Waiting == {w \in Workers \ turns : Fits(w, turns) /\ Offer(w)
            /\ (\A v \in Hinted : Locks(Job(w)) \cap Locks(Job(v)) = {})}
Ranked(w) ==
    LET keys == {Job(v) : v \in Waiting}
        fast == {j \in keys : Bypass(j)}
    IN Job(w) = First(IF fast = {} THEN keys ELSE fast)
Wake(w) ==
    /\ \/ w \in Waiting /\ Ranked(w)
       \/ w \in extra \ turns /\ Fits(w, turns)
    /\ turns' = turns \cup {w} /\ extra' = extra \ {w}
    /\ UNCHANGED <<settings, line, used, held, done, owed, incident, revoked>>
Poll(w) ==
    /\ w \in turns \ held
    /\ IF Offer(w)
       THEN /\ held' = held \cup {w} /\ used' = used \cup {w}
            /\ line' = SelectSeq(line, LAMBDA j : j # Job(w))
            /\ owed' = (Job(w) # View(w)) /\ UNCHANGED turns
       ELSE /\ turns' = turns \ {w} /\ used' = used \ {w}
            /\ UNCHANGED <<held, line, owed>>
    /\ UNCHANGED <<settings, done, incident, revoked, extra>>
Complete(w) ==
    /\ w \in held /\ ~(w = "p" /\ revoked)
    /\ held' = held \ {w}
    /\ IF w \in Streams
       THEN /\ line' = Append(line, w) /\ UNCHANGED done
       ELSE /\ done' = done \cup {Job(w)} /\ UNCHANGED line
    /\ UNCHANGED <<settings, turns, used, owed, incident, revoked, extra>>

\* At most one disturbance while the parent is held. No other job can
\* hold a lock then. A restart here includes all exit acknowledgements.
Disrupt(kind) ==
    /\ "p" \in held /\ incident = "none" /\ incident' = kind
    /\ kind \in {"return","restart","failed","replace"}
    /\ revoked' = (kind \in {"failed","replace"})
    /\ line' = IF kind = "failed" THEN line ELSE Append(line, "p")
    /\ held' = IF revoked' /\ Fault # "EarlyStop" THEN held ELSE {}
    /\ turns' = CASE kind = "restart" -> {} [] kind = "return" -> turns \ {"p"} [] OTHER -> turns
    /\ extra' = CASE kind = "restart" -> turns [] kind = "replace" -> {"p"} [] OTHER -> {}
    /\ used' = used \cap turns'
    /\ UNCHANGED <<settings, done, owed>>
Hire ==
    /\ incident = "failed" /\ incident' = "hired"
    /\ UNCHANGED <<settings, line, turns, used, held, done, owed, revoked, extra>>
Stop ==
    /\ revoked /\ revoked' = FALSE
    /\ turns' = turns \ {"p"} /\ used' = used \ {"p"} /\ held' = held \ {"p"}
    /\ line' = IF Failed THEN Append(line, "p") ELSE line
    /\ done' = IF Fault = "AcceptLate" THEN done \cup {"p"} ELSE done
    /\ UNCHANGED <<settings, owed, incident, extra>>

Dispatch == \E w \in Workers : Wake(w)
Respond(w) == Poll(w) \/ Complete(w) \/ (w = "p" /\ Stop)
Next == Dispatch \/ Hire \/ (\E w \in Workers : Respond(w))
        \/ (\E k \in {"return","restart","failed","replace"} : Disrupt(k))
Spec == Init /\ [][Next]_state

Exclusive ==
    /\ held \subseteq used /\ used \subseteq turns /\ Cardinality(turns) <= limit
    /\ Cardinality(turns \cap shared) <= 1
    /\ \A w \in held : \A v \in held \ {w} : Locks(Job(w)) \cap Locks(Job(v)) = {}
    /\ ("c" \in held \cup done => "p" \in done)
    /\ (revoked => "p" \in held /\ "p" \notin done)
Fence == [][revoked => done' = done]_state
Protected == [][\A w \in held' \ held :
    Job(w) = Oldest \/ (w \in urgent /\ ~owed) \/ Locks(Job(w)) \cap Locks(Oldest) = {}]_state
\* Fair service of the pump, live turns and an outstanding vacancy.
\* No fairness on an individual queue winning a slot, lock or grant.
Fair == WF_state(Dispatch) /\ WF_state(Hire) /\ (\A w \in Workers : WF_state(Respond(w)))
Finish == Fair => <>("c" \in done)
Refill == Fair => (\A w \in Streams : []<>(w \in held))
=============================================================================
