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

\* Independent observations shared by the one-slot and multi-slot models.
\* A fenced writer still occupies its slot until termination is confirmed.
AccountedFor(s, busy) ==
    /\ s.known = Queued(s) \cup busy \cup s.done \cup Fenced(s)
    /\ Len(s.line) = Cardinality(Queued(s))
    /\ Queued(s) \cap (busy \cup s.done \cup Fenced(s)) = {}
    /\ s.done \cap (busy \cup Fenced(s)) = {}
    /\ \A j \in Current(s) : s.deps[j] \subseteq Current(s)
InDependencyOrder(s, busy) == \A j \in s.done \cup (busy \ Fenced(s)) :
    s.deps[j] \subseteq s.done
PreservesHistory(s, t) ==
    /\ s.known \subseteq t.known /\ s.done \subseteq t.done
    /\ s.cancelled \subseteq t.cancelled
    /\ \A j \in Retired(s) : t.successor[j] = s.successor[j]
Redirects(s, t) ==
    \A old \in Retired(t) \ Retired(s) :
        LET fresh == t.successor[old] IN
        /\ fresh \in t.known \ s.known
        /\ \A k \in Current(s) \ {old} :
            t.deps[k] = IF old \in s.deps[k]
                         THEN (s.deps[k] \ {old}) \cup {fresh} ELSE s.deps[k]
        /\ IF old \in Queued(s)
           THEN /\ Len(t.line) = Len(s.line)
                /\ \A i \in DOMAIN s.line :
                    t.line[i] = IF s.line[i] = old THEN fresh ELSE s.line[i]
           ELSE t.line = Append(s.line, fresh)
\* Every closed set containing j includes a cancelled prerequisite iff a
\* dependency path from j ends at a cancellation.
BlockedByCancel(s, j) ==
    \A S \in SUBSET Current(s) :
        (j \in S /\ \A k \in S : s.deps[k] \subseteq S) => S \cap s.cancelled # {}
=============================================================================
