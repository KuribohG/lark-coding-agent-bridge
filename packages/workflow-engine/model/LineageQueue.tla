------------------------- MODULE LineageQueue -------------------------
EXTENDS DynamicQueue
CONSTANT Damage
ASSUME Size \in {5,6} /\ Damage \in {"Normal","ForgetNeeds","OldCancel"}
\* The request explicitly preserves prerequisites. The first three or
\* four keys form a chain or diamond. Two spare keys allow two successive
\* replacements of any unfinished role, even a cancelled one.
Base == 1..(Size - 2)
Needs == IF Size = 5 THEN <<{}, {1}, {2}>> ELSE <<{}, {1}, {1}, {2,3}>>
Start ==
    /\ q = [EmptyGraph EXCEPT !.known = Base, !.line = [k \in Base |-> k],
              !.deps = [k \in Keys |-> IF k \in Base THEN Needs[k] ELSE {}]]
    /\ stable = FALSE
Update ==
    /\ q.known # Keys
    /\ \E old \in Current(q) \ q.done :
        LET fresh == Cardinality(q.known) + 1
            needs == IF Damage = "ForgetNeeds" THEN {} ELSE q.deps[old]
        IN q' = Replace(q, old, fresh, needs)
Attempt == Dispatch /\ (Damage # "OldCancel" \/ q.cancelled \cap Retired(q) = {})
Step ==
    \/ (RequestCancel \/ Update) /\ UNCHANGED stable
    \/ Attempt
    \/ Settle
    \/ ~stable /\ stable' = TRUE /\ UNCHANGED q
    \/ q.running = 0 /\ ~ENABLED Attempt /\ UNCHANGED vars
Run == Start /\ [][Step]_vars

\* Up to two upgrades can target the same role.
Latest(j) ==
    LET first == q.successor[j]
    IN IF first = 0 THEN j ELSE IF q.successor[first] = 0 THEN first ELSE q.successor[first]
Exact ==
    /\ Cardinality(Current(q)) = Cardinality(Base)
    /\ Current(q) = {Latest(j) : j \in Base}
    /\ \A j \in Base : q.deps[Latest(j)] = {Latest(k) : k \in Needs[j]}
\* Independent ancestral paths include the role itself. A cancellation
\* in the other branch of a diamond must not excuse a stuck sibling.
Paths == IF Size = 5 THEN <<{1}, {1,2}, {1,2,3}>>
         ELSE <<{1}, {1,2}, {1,3}, {1,2,3,4}>>
Finishable == (WF_vars(Attempt) /\ WF_vars(Settle) /\ <>stable) =>
    \A j \in Base : <>[](\A k \in Paths[j] : Latest(k) \notin q.cancelled)
                    => <>[](Latest(j) \in q.done)
=============================================================================
