--------------------------- MODULE RosterPull ---------------------------
EXTENDS PullQueue
\* Fixed IDs can leave and rejoin arbitrarily often. Only a real poll
\* establishes retry priority. Leaving never proves the attempt stopped.
CONSTANT Membership
ASSUME Programs = NoChanges
ASSUME Membership \in {"Fair", "Eager", "Rejoin", "Ghost", "NoScan"}
VARIABLE present
system == <<vars, present>>
Start == Init /\ present = Workers

Contact == Positions # {} /\ Signal(IdleWorkers \cap present) /\ UNCHANGED present
Join(w) ==
    /\ online /\ w \notin present
    /\ present' = present \cup {w}
    /\ missed' = IF Membership = "Eager" THEN missed \ {w} ELSE missed
    /\ revoked' = IF Membership = "Rejoin" THEN revoked \ {w} ELSE revoked
    /\ scan' = TRUE
    /\ UNCHANGED <<durable, online, reports, awake>>
Leave(w) ==
    /\ online /\ w \in present
    /\ present' = present \ {w}
    /\ missed' = missed \cup {w} /\ awake' = awake \ {w}
    /\ scan' = (scan \/ Membership # "NoScan")
    /\ revoked' = IF q.running[w] = 0 \/ Membership = "Ghost"
                  THEN revoked ELSE revoked \cup {w}
    /\ UNCHANGED <<durable, online, reports>>
Step ==
    \/ Contact
    \/ \E w \in Workers : Join(w) \/ Leave(w)
    \/ /\ UNCHANGED present
       /\ (Crash \/ Restart \/ \E w \in Workers : Respond(w) \/ Stop(w) \/ Collect(w))
Live == Start /\ [][Step]_system

MembershipOK ==
    /\ awake \subseteq present \cap IdleWorkers
    /\ Workers \ present \subseteq missed
    /\ \A w \in Workers \ present : q.running[w] = 0 \/ w \in revoked
Authority == [][\A w \in Workers :
    /\ (w \in revoked /\ q'.running[w] # 0 => w \in revoked')
    /\ (q.running[w] = 0 /\ q'.running[w] # 0 => w \in present \cap present')
    ]_system
\* Check the source of the marks used by retry order and collection.
\* A timeout consumes this worker's hint. Only departure or host failure
\* can revoke an occupied slot. Cancellation fences the key separately.
WorkerEvidence == [][
    /\ \A w \in missed' \ missed :
        ~online' \/ w \in present \ present' \/ w \in awake \ awake'
    /\ \A w \in revoked' \ revoked :
        q.running[w] # 0 /\ (~online' \/ w \in present \ present')
    ]_system

\* Churn is unrestricted. Fairness only covers work the host controls.
Support == Host /\ RepliesHandled /\ WF_system(Contact)
Stays(w) == <>[](w \in present) /\ Responsive(w)
Contacted == (Support /\ []<>(Positions # {})) => \A w \in Workers :
    <>[](w \in present) => []<>(w \notin IdleWorkers \/ w \in awake)
Served == (Support /\ []<>(missed # Workers)) => WaitersServed
Rotates == Support => \A w \in Workers : Stays(w) =>
    \A j \in Keys : (j \in Queued(q)) ~> (q.running[w] = j \/ j \in q.done)
Completes == Support => \A j \in Keys :
    (\E w \in Workers : Stays(w) /\ <>[](q.running[w] = j => reports[w] # 1)) =>
         (j \in Queued(q) ~> j \in q.done)
=============================================================================
