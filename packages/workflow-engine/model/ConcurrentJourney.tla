------------------------- MODULE ConcurrentJourney --------------------------
EXTENDS ConcurrentQueue

\* This observer never selects a transition. Find one run that combines a
\* conflicting edit, two busy workers, crashes and a superseded success.
VARIABLE milestone
trace == <<vars, milestone>>
PendingSuccess == \E w \in Workers \ revoked : q.running[w] = 1 /\ reports[w] = 2
Observe ==
    /\ Next
    /\ milestone' =
        CASE milestone = 0 /\ ~exclusive /\ exclusive' -> 1
          [] milestone = 1 /\ online /\ ~online' /\ stage' = 1 /\ base' # Empty
             /\ ack = Count - 1 /\ Active(q) = {1, 3} /\ q.deps[2] = {1} -> 2
          [] milestone = 2 /\ Accepted("replace") /\ PendingSuccess
             /\ Active(q') = {1, 3} /\ q'.deps[2] = {4} -> 3
          [] milestone = 3 /\ PendingSuccess /\ Active(q) = {1}
             /\ 4 \in Queued(q) /\ Active(q') = {} /\ q'.done = {3} -> 4
          [] milestone = 4 /\ online /\ ~online' /\ receipt = "ok"
             /\ Queued(q) = {2, 4} /\ q.done = {3} -> 5
          [] milestone = 5 /\ ack' = Count /\ q'.done = {2, 3, 4} -> 6
          [] OTHER -> milestone
Journey == Init /\ milestone = 0 /\ [][Observe]_trace
Unreached == milestone < 6
=============================================================================
