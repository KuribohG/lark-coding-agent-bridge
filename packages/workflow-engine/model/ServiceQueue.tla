--------------------------- MODULE ServiceQueue ----------------------------
EXTENDS QueueCases

\* Route maps jobs to queues. Eligible is the static permission boundary.
\* Each worker serves one queue at a time or is absent (0).
CONSTANTS Route, Limit, Mode
Queues == {Route[j] : j \in Jobs}
ASSUME /\ DOMAIN Route = Jobs /\ 0 \notin Queues /\ Limit \in Nat \ {0}
       /\ Mode \in {"Normal", "QueueBias", "RestartCredit", "Reanimate", "Premature", "KeepRank"}

VARIABLES roster, credits, online, revoked
system == <<vars, roster, credits, online, revoked>>
durable == <<line, owner, last, requested, done, credits>>
Assigned(j) == {w \in Eligible[j] : roster[w] = Route[j]}
Leaving == {owner[k] : k \in revoked}
PoolFor(j) == Assigned(j) \ Leaving
Pools == [j \in Jobs |-> IF Mode = "Premature" THEN Assigned(j) ELSE PoolFor(j)]

Start ==
    /\ Init
    /\ roster \in [Workers -> Queues \cup {0}]
    /\ credits \in 0..Limit
    /\ online = TRUE /\ revoked = {}

\* Independent queues share a single admission order for contended resources.
Order == IF Mode = "QueueBias"
         THEN SelectSeq(line, LAMBDA j : Route[j] = 1) \o
              SelectSeq(line, LAMBDA j : Route[j] # 1)
         ELSE line
Admit ==
    /\ online /\ credits > 0
    /\ SelectGrant(Order, Pools)
    /\ credits' = credits - 1
    /\ UNCHANGED <<roster, online, revoked>>

Refill ==
    /\ online /\ credits = 0 /\ credits' = Limit
    /\ UNCHANGED <<vars, roster, online, revoked>>

\* A job that loses its last effective worker loses its place in the
\* admission order. Otherwise a flapping older queue can repeatedly take
\* protection away from a continuously staffed job between two grants.
AfterMove(w) ==
    LET paused == {j \in pending : PoolFor(j) = {w}} IN
    IF Mode = "KeepRank" \/ paused = {} THEN line
    ELSE SelectSeq(line, LAMBDA j : j \notin paused) \o
         SelectSeq(line, LAMBDA j : j \in paused)

\* Removal or reassignment invalidates the attempt. A quick rejoin must
\* not restore authority to an old process, even under the same name.
Move(w, q) ==
    /\ online /\ roster[w] # q
    /\ roster' = [roster EXCEPT ![w] = q]
    /\ LET mine == {j \in C!Active : owner[j] = w} IN
       revoked' = IF Mode = "Reanimate" /\ q # 0 THEN revoked \ mine
                  ELSE revoked \cup mine
    /\ line' = AfterMove(w)
    /\ UNCHANGED <<owner, done, requested, last, stable, credits, online>>

Crash ==
    /\ online /\ online' = FALSE
    /\ revoked' = C!Active
    /\ UNCHANGED <<vars, roster, credits>>

Restart ==
    /\ ~online /\ online' = TRUE
    /\ credits' = IF Mode = "RestartCredit" THEN Limit ELSE credits
    /\ UNCHANGED <<vars, roster, revoked>>

\* Resolution includes confirmed termination. An interrupted claim keeps
\* the worker slot and all its resources until this transition.
\* A timed-out writer loses its authority to commit. Its worker can still
\* belong to the same queue and keep its place in the retry rotation.
SettleWith(w, expired) ==
    /\ online /\ EndAttempt(w, revoked \cup expired)
    /\ revoked' = {j \in revoked : owner[j] # w}
    /\ UNCHANGED <<roster, credits, online>>

Settle(w) == SettleWith(w, {})

Step ==
    \/ Admit \/ Refill \/ Crash \/ Restart
    \/ \E w \in Workers : Settle(w) \/ \E q \in Queues \cup {0} : Move(w, q)
    \/ /\ online /\ (Recover \/ \E j \in Jobs \ Streams : Cancel(j))
       /\ UNCHANGED <<roster, credits, online, revoked>>
Run == Start /\ [][Step]_system

Accounting ==
    /\ credits \in 0..Limit
    /\ revoked \subseteq C!Active
    /\ \A j \in C!Active \ revoked : online /\ owner[j] \in PoolFor(j)
CrashSafe == [][(~online \/ ~online') => UNCHANGED durable]_system
Fence ==
    [][\A j \in revoked :
        j \notin done' /\ (owner'[j] = 0 \/ j \in revoked')]_system
Admission ==
    [][\A j \in C!Active' \ C!Active :
        online /\ credits > 0 /\ credits' = credits - 1 /\ owner'[j] \in PoolFor(j)]_system

\* Neither staffing, controller recovery nor budget refills are forced.
\* Weak fairness applies to the dispatcher as a whole, never per queue.
Reclaims == (<>[]online) /\ (\A w \in Workers : WF_system(Settle(w)))
Supplied == Reclaims /\ ([]<>(credits > 0)) /\ WF_system(Admit)
Staffed(j) == <>[](PoolFor(j) # {})
Reliable(j) == \E w \in Workers : <>[](w \in CanFinish[j] /\ roster[w] = Route[j])
ServicePickup == Supplied => \A j \in Jobs :
    Staffed(j) => ((C!Ready(j) /\ j \in pending) ~> (j \in C!Active \/ j \in C!Cancelled))
ServiceDrain == Reclaims => C!Drain
ServiceCompletion == (Supplied /\ <>stable) => \A j \in Jobs \ Streams :
    Reliable(j) => (C!Ready(j) ~> (j \in done \/ j \in C!Cancelled))
ServiceAllDone ==
    (Supplied /\ <>stable /\ (\A j \in Jobs \ Streams : Reliable(j))) => C!AllDone

\* Deliberately stronger claim. Continuous coverage alone may mean an
\* infinite succession of capable workers who leave before they finish.
CoverageAlone == (Supplied /\ <>stable) => \A j \in Jobs \ Streams :
    (<>[](PoolFor(j) \cap CanFinish[j] # {})) => (C!Ready(j) ~> (j \in done \/ j \in C!Cancelled))
=============================================================================
