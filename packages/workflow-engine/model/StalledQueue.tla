--------------------------- MODULE StalledQueue --------------------------
EXTENDS CombinedQueue

\* The old and new parent share a resource. The two streams are
\* independent of the parent but may compete with each other.
Apart == [j \in Keys |-> IF j \in Versions THEN {1} ELSE {j}]
ASSUME Streams = {3,4} /\ WorkerCount >= 2 /\ Uses \in {Split, Apart}

\* Restrict the environment, starting from the ordinary batch. Worker 1
\* only takes the original parent. Peers stay and answer but can fail.
Steady == Batch /\ [][Move /\ online' /\ q'.cancelled = {}
                       /\ q'.running[1] \in {0,1} /\ missed' \subseteq {1}]_state

\* Host would assume away this failure. Only the other workers must
\* eventually stop. No fairness on any particular job or successful call.
IndependentPickup ==
    (Uptime /\ WF_state(Wake)
     /\ (\A w \in Workers : WF_state(Pull(w)) /\ WF_vars(Collect(w)))
     /\ (\A w \in Workers \ {1} : WF_vars(Stop(w)))
     /\ <>[](1 \notin present /\ q.running[1] = 1 /\ 1 \in Retired(q))
     /\ []<>(missed # Workers))
    => \A j \in Streams : []<>(j \in Active(q))
=============================================================================
