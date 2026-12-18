---------------------------- MODULE FlappingQueue ----------------------------
EXTENDS ServiceQueue

\* Jobs 1 and 2 wait on separate resources. Streams 3 and 4 repeatedly
\* request the corresponding resource. Only the staff of queue 2 changes.
Pairs == [j \in Jobs |-> IF j \in {1, 3} THEN {1} ELSE {2}]
Begin ==
    /\ Start
    /\ line = <<4, 2, 1, 3>> /\ roster = <<1, 1, 0>> /\ credits = Limit
Actions ==
    \/ Admit \/ Refill \/ (Recover /\ UNCHANGED <<roster, credits, online, revoked>>)
    \/ Move(3, 0) \/ Move(3, 2)
    \/ \E w \in Workers : Settle(w)
Flapping == Begin /\ [][Actions]_system
=============================================================================
