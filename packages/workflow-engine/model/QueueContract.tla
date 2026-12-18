--------------------------- MODULE QueueContract ---------------------------
EXTENDS Naturals

\* A job has a stable identity. A stream is a slot for successive unrelated
\* jobs, refilled immediately on success. Only ordinary jobs are prerequisites.
CONSTANTS Jobs, Workers, Streams, Uses, Requires, Eligible, CanFinish
VARIABLES pending, owner, done, requested

WellFormed ==
    /\ Workers # {} /\ 0 \notin Workers /\ Streams \subseteq Jobs
    /\ DOMAIN Requires = Jobs /\ DOMAIN Uses = Jobs
    /\ DOMAIN Eligible = Jobs /\ DOMAIN CanFinish = Jobs
    /\ \A j \in Jobs :
        /\ Requires[j] \subseteq Jobs \ Streams
        /\ CanFinish[j] \subseteq Eligible[j] /\ Eligible[j] \subseteq Workers
    \* Every nonempty subgraph has a source, so prerequisites cannot cycle.
    /\ \A S \in (SUBSET Jobs) \ {{}} : \E j \in S : Requires[j] \cap S = {}

Public == <<pending, owner, done, requested>>
Active == {j \in Jobs : owner[j] # 0}
Cancelled == requested \ Active
Ready(j) == Requires[j] \subseteq done /\ Eligible[j] # {}

\* No work can disappear, including while a cancellation is draining.
Conservation ==
    /\ pending \subseteq Jobs
    /\ owner \in [Jobs -> Workers \cup {0}]
    /\ done \subseteq Jobs \ Streams
    /\ requested \subseteq Jobs \ Streams
    /\ Jobs = pending \cup Active \cup done \cup Cancelled
    /\ pending \cap (Active \cup done \cup requested) = {}
    /\ done \cap (Active \cup requested) = {}

Exclusion ==
    \A j \in Active :
        /\ Ready(j) /\ owner[j] \in Eligible[j]
        /\ \A k \in Active \ {j} :
            /\ owner[k] # owner[j]
            /\ Uses[k] \cap Uses[j] = {}

Claim(j) ==
    /\ j \in pending /\ Ready(j)
    /\ pending' = pending \ {j}
    /\ \E w \in Eligible[j] : owner' = [owner EXCEPT ![j] = w]
    /\ UNCHANGED <<done, requested>>

\* Request wins over a later reply. A running claim still excludes other
\* writers until its owner finishes or the host confirms it has stopped.
Cancel(j) ==
    /\ j \in (pending \cup Active) \ (Streams \cup requested)
    /\ requested' = requested \cup {j}
    /\ pending' = pending \ {j}
    /\ UNCHANGED <<owner, done>>

Resolve(j) ==
    /\ j \in Active
    /\ owner' = [owner EXCEPT ![j] = 0]
    /\ UNCHANGED requested
    /\ IF j \in requested
       THEN UNCHANGED <<pending, done>>
       ELSE \/ /\ pending' = pending \cup {j}
               /\ UNCHANGED done
            \/ /\ j \notin Streams /\ owner[j] \in CanFinish[j]
               /\ done' = done \cup {j}
               /\ UNCHANGED pending

\* A stream completion plus replacement looks like a return at this level.
Init == pending = Jobs /\ Active = {} /\ done = {} /\ requested = {}
Next == \E j \in Jobs : Claim(j) \/ Cancel(j) \/ Resolve(j)
LegalHistory == Init /\ [][Next]_Public

\* No fairness assumption here. These are obligations for a scheduler.
Pickup == \A j \in Jobs :
    (j \in pending /\ Ready(j)) ~> (j \in Active \/ j \in Cancelled)
Drain == \A j \in Jobs \ Streams : (j \in requested) ~> (j \in Cancelled)
Completion == \A j \in Jobs \ Streams :
    (Ready(j) /\ CanFinish[j] # {}) ~> (j \in done \/ j \in Cancelled)

\* End-to-end check without a readiness guard. A scheduler that never
\* releases dependencies must not pass merely because no child is ready.
AllDone ==
    ((\A j \in Jobs \ Streams : CanFinish[j] # {}) /\ [](requested = {}))
        => <>(done = Jobs \ Streams)
=============================================================================
