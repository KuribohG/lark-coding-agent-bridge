--------------------------- MODULE CombinedJourney -----------------------
EXTENDS CombinedQueue

\* One execution must connect priority, revocation, replacement and
\* recovery. The original writer holds its slot across the entire repair.
VARIABLE milestone
Observe ==
    /\ Move
    /\ milestone' =
        CASE milestone = 0 /\ 1 \in Queued(q) /\ owed' /\ 3 \in Active(q') \ Active(q) -> 1
          [] milestone = 1 /\ (\E w \in present \ present' : q.running[w] = 1) -> 2
          [] milestone = 2 /\ 1 \in Active(q') /\ 1 \in q'.cancelled \ q.cancelled -> 3
          [] milestone = 3 /\ Size \notin q.known /\ q'.successor[1] = Size /\
                (\E w \in Workers \ present' : q'.running[w] = 1 /\ reports'[w] = 0) -> 4
          [] milestone = 4 /\ (\E w \in present' \ present :
                q'.running[w] = 1 /\ reports'[w] = 0 /\ w \in revoked') -> 5
          [] milestone = 5 /\ (\E w \in revoked : q.running[w] = 1 /\
                reports[w] = 2 /\ q'.running[w] = 0) /\ q'.done = {} -> 6
          [] milestone = 6 /\ Size \in q'.done /\ {2,3} \subseteq Active(q') -> 7
          [] milestone = 7 /\ q'.done = {2, Size} /\ Delivered(3) -> 8
          [] OTHER -> milestone
Journey == Batch /\ milestone = 0 /\ [][Observe]_<<state, milestone>>
Unreached == milestone < 8
=============================================================================
