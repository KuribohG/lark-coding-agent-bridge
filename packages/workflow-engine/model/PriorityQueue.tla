-------------------------- MODULE PriorityQueue --------------------------
EXTENDS QueueCases
CONSTANT Preference
ASSUME Preference \in {"Fair", "Strict", "Forget", "NoPriority", "FirstOnly"}
VARIABLE owed
state == <<vars, owed>>
Start == Init /\ owed = FALSE
\* The streams represent high-priority arrivals. When a priority grant
\* is allowed, pick the oldest high-priority job that can actually start.
Urgent(j) == j \in Streams /\ (Preference = "FirstOnly" \/
             (C!Ready(j) /\ CanStart(j, Eligible[j])))
Order == IF owed \/ Preference = "NoPriority" THEN line
         ELSE SelectSeq(line, LAMBDA j : Urgent(j)) \o
              SelectSeq(line, LAMBDA j : ~Urgent(j))
\* After a bypass, reserve the oldest ready job's whole resource set.
\* Disjoint work can continue, but that grant cannot discharge the debt.
Oldest == line[Least(ReadyPositions(line, Eligible))]
Admit ==
    /\ SelectGrant(Order, Eligible)
    /\ owed' = (Preference # "Strict" /\ Oldest \in pending' /\
                ~(Preference = "Forget" /\ owed))
Step ==
    \/ Admit
    \/ /\ UNCHANGED owed
       /\ (Recover \/ (\E w \in Workers : Resolve(w))
           \/ (\E j \in Jobs \ Streams : Cancel(j)))
    \/ C!Active = {} /\ ReadyPositions(line, Eligible) = {} /\ UNCHANGED state
Run == Start /\ [][Step]_state
Supported == WF_state(Admit) /\ AttemptsEnd
Picked == Supported => C!Pickup
Finished == (Supported /\ <>stable) => (C!Completion /\ C!AllDone)
\* Inspect the pre-grant queue directly, without consulting Order.
Preferred == [][(~owed /\ C!Active' \ C!Active # {}) =>
    \A i \in DOMAIN line :
        (line[i] \in Streams /\ C!Ready(line[i]) /\ CanStart(line[i], Eligible[line[i]]))
        => \E h \in 1..i : line[h] \in Streams \cap (C!Active' \ C!Active)]_state

\* Stream 3 can continue during the drain of resources 1 and 2.
Background == [j \in Jobs |-> CASE j = 1 -> {1,2} [] j = 2 -> {1} [] OTHER -> {}]
=============================================================================
