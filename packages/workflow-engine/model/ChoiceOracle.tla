------------------------- MODULE ChoiceOracle -------------------------
EXTENDS QueueChoice, TLC
VARIABLE x
Jobs == 1..4
Line == <<1,2,3,4>>
Masks == [i \in 0..3 |-> {r \in 1..2 : (i \div r) % 2 = 1}]
\* Resource bits give all subsets of two locks. A pool entry is unavailable
\* (0), available to a peer (1), or available to this caller (2).
\* Print each case once at initialization for check-choice.mjs.
Init ==
  \/ /\ x \in [kind: {1}, u: [Jobs -> 0..3], p: [Jobs -> 0..2]]
     /\ LET uses == [j \in Jobs |-> Masks[x.u[j]]]
            pool == {j \in Jobs : x.p[j] > 0}
            mine == {j \in Jobs : x.p[j] = 2}
            c == FifoChoice(Line, uses, 1, pool, mine)
        IN PrintT(<<"fifo",x.u,x.p,IF c = {} THEN 0 ELSE FirstIn(Line,c)>>)
  \/ /\ x \in [kind: {2}, prev: Jobs, caller: Jobs, a: [Jobs -> 0..1]]
     /\ PrintT(<<"ring",x.prev,x.caller,x.a,RetryTurn(4,x.prev,x.caller,{j \in Jobs : x.a[j] = 1})>>)
Next == UNCHANGED x
=================================================================
