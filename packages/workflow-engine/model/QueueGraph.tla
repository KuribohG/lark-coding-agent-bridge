----------------------------- MODULE QueueGraph -----------------------------
EXTENDS Naturals, Sequences, FiniteSets

\* A key is never reused. A retired key may still occupy the execution slot
\* while its writer drains. Dependencies always name current keys.
CONSTANT Size
ASSUME Size \in Nat /\ Size >= 3
Keys == 1..Size
EmptyGraph ==
    [known |-> {}, line |-> <<>>, running |-> 0, done |-> {}, cancelled |-> {},
     successor |-> [k \in Keys |-> 0], deps |-> [k \in Keys |-> {}]]
Queued(s) == {s.line[i] : i \in DOMAIN s.line}
Retired(s) == {k \in s.known : s.successor[k] # 0}
Current(s) == s.known \ Retired(s)
Fenced(s) == Retired(s) \cup s.cancelled
Eligible(s, j) == s.deps[j] \subseteq s.done
Remove(line, j) == SelectSeq(line, LAMBDA k : k # j)

Insert(s, j, needs) ==
    [s EXCEPT !.known = @ \cup {j}, !.line = Append(@, j), !.deps[j] = needs]
Edit(s, j, needs) == [s EXCEPT !.deps[j] = needs]
Cancel(s, j) ==
    [s EXCEPT !.cancelled = @ \cup {j}, !.line = Remove(@, j)]
Replace(s, old, fresh, needs) ==
    [s EXCEPT !.known = @ \cup {fresh}, !.successor[old] = fresh,
        !.line = IF old \in Queued(s)
                 THEN [i \in DOMAIN s.line |-> IF s.line[i] = old THEN fresh ELSE s.line[i]]
                 ELSE Append(s.line, fresh),
        !.deps = [k \in Keys |->
            CASE k = old -> {}
              [] k = fresh -> needs
              [] old \in s.deps[k] -> (s.deps[k] \ {old}) \cup {fresh}
              [] OTHER -> s.deps[k]]]
Claim(s, j) == [s EXCEPT !.running = j, !.line = Remove(@, j)]
Release(s, ok) ==
    LET j == s.running
        idle == [s EXCEPT !.running = 0]
    IN IF j \in Fenced(s) THEN idle
       ELSE IF ok THEN [idle EXCEPT !.done = @ \cup {j}]
       ELSE [idle EXCEPT !.line = Append(@, j)]
=============================================================================
