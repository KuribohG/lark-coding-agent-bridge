---------------------------- MODULE DynamicQueue ----------------------------
EXTENDS QueueGraph
CONSTANT Fault
ASSUME Fault \in {"Normal", "Drop", "Cycle", "MissingEdge", "Cascade", "Late",
                  "NoDrain", "Bypass", "Forever", "EditActive", "Forget", "ReuseSlot", "IgnoreNeeds"}
VARIABLES q, stable
vars == <<q, stable>>
Init == q = EmptyGraph /\ stable = FALSE

\* A new prerequisite must not depend (even indirectly) on the edited key.
\* Test for a closed region containing all new prerequisites but excluding j.
Safe(j, needs) ==
    /\ needs \subseteq Current(q) \ {j}
    /\ \/ Fault = "Cycle"
       \/ \E S \in SUBSET (Current(q) \ {j}) :
             needs \subseteq S /\ \A k \in S : q.deps[k] \subseteq S
Add ==
    \E j \in Keys \ q.known, needs \in SUBSET Current(q) :
        q' = Insert(q, j, needs)
Change ==
    \E j \in Current(q) \ (q.done \cup q.cancelled), needs \in SUBSET Current(q) :
        /\ (j # q.running \/ Fault = "EditActive")
        /\ needs # q.deps[j] /\ Safe(j, needs)
        /\ q' = Edit(q, j, needs)
Supersede ==
    \E old \in Current(q) \ q.done, fresh \in Keys \ q.known,
       needs \in SUBSET Current(q) :
        /\ Safe(old, needs)
        /\ LET updated == Replace(q, old, fresh, needs)
           IN q' = CASE Fault = "MissingEdge" ->
                       [updated EXCEPT !.deps = [k \in Keys |->
                           IF old \in q.deps[k] THEN updated.deps[k] \ {fresh}
                           ELSE updated.deps[k]]]
                     [] Fault = "ReuseSlot" /\ q.running = old /\ old \notin q.cancelled ->
                       [updated EXCEPT !.running = 0]
                     [] OTHER -> updated
RequestCancel ==
    \E j \in Current(q) \ (q.done \cup q.cancelled) :
        /\ q' = IF Fault = "Cascade"
                THEN [Cancel(q, j) EXCEPT
                        !.cancelled = @ \cup {k \in Queued(q) : j \in q.deps[k]},
                        !.line = SelectSeq(@, LAMBDA k : j \notin q.deps[k])]
                ELSE Cancel(q, j)
Dispatch ==
    /\ q.running = 0
    /\ \E i \in DOMAIN q.line :
         /\ (Fault = "IgnoreNeeds" \/ Eligible(q, q.line[i]))
         /\ (Fault = "Bypass" \/ \A h \in 1..(i-1) : ~Eligible(q, q.line[h]))
         /\ q' = Claim(q, q.line[i])
    /\ UNCHANGED stable
Settle ==
    /\ q.running # 0
    /\ \E ok \in (IF Fault = "Forever" THEN {FALSE} ELSE IF stable THEN {TRUE} ELSE BOOLEAN) :
        q' = CASE Fault = "NoDrain" /\ q.running \in Fenced(q) -> q
               [] Fault = "Drop" /\ ~ok -> [q EXCEPT !.running = 0]
               [] Fault = "Late" /\ ok /\ q.running \in Retired(q) ->
                    [q EXCEPT !.running = 0, !.done = @ \cup {q.running}]
               [] OTHER -> Release(q, ok)
    /\ UNCHANGED stable
Next ==
    \/ (Add \/ Change \/ Supersede \/ RequestCancel) /\ UNCHANGED stable
    \/ Fault = "Forget" /\ q.known # {} /\ q' = EmptyGraph /\ UNCHANGED stable
    \/ Dispatch \/ Settle
    \/ ~stable /\ stable' = TRUE /\ UNCHANGED q
    \/ q.running = 0 /\ (\A j \in Queued(q) : ~Eligible(q, j)) /\ UNCHANGED vars
Spec == Init /\ [][Next]_vars

\* The oracle checks for a source in every nonempty induced subgraph,
\* independently of the edit guard. The running slot may hold a fenced key.
Acyclic ==
    \A S \in (SUBSET Current(q)) \ {{}} :
        \E j \in S : q.deps[j] \cap S = {}
Accounted ==
    /\ q.known = Queued(q) \cup ({q.running} \ {0}) \cup q.done \cup Fenced(q)
    /\ Len(q.line) = Cardinality(Queued(q))
    /\ Queued(q) \cap ({q.running} \cup q.done \cup Fenced(q)) = {}
    /\ q.done \cap ({q.running} \cup Fenced(q)) = {}
    /\ \A j \in Current(q) : q.deps[j] \subseteq Current(q)
InOrder == \A j \in q.done \cup ({q.running} \ (Fenced(q) \cup {0})) :
    q.deps[j] \subseteq q.done
Identity == [][
    /\ q.known \subseteq q'.known /\ q.done \subseteq q'.done
    /\ q.cancelled \subseteq q'.cancelled
    /\ \A j \in Retired(q) : q'.successor[j] = q.successor[j]
    ]_vars
\* Administrative changes do not prove that the old writer has stopped.
SlotHeld == [][
    (q.known # q'.known \/ q.cancelled # q'.cancelled \/ q.deps # q'.deps)
        => q.running = q'.running
    ]_vars
Frozen == [][
    \A j \in ({q.running} \cup q.done) \ (Retired(q') \cup {0}) :
        q'.deps[j] = q.deps[j]
    ]_vars
Replacement == [][
    \A old \in Retired(q') \ Retired(q) :
        LET fresh == q'.successor[old] IN
        /\ fresh \in q'.known \ q.known
        /\ \A k \in Current(q) \ {old} :
            q'.deps[k] = IF old \in q.deps[k]
                         THEN (q.deps[k] \ {old}) \cup {fresh} ELSE q.deps[k]
        /\ IF old \in Queued(q)
           THEN /\ Len(q'.line) = Len(q.line)
                /\ \A i \in DOMAIN q.line :
                    q'.line[i] = IF q.line[i] = old THEN fresh ELSE q.line[i]
           ELSE q'.line = Append(q.line, fresh)
    ]_vars
ExplicitCancel == [][q'.cancelled # q.cancelled =>
    \E j \in Current(q) \ (q.done \cup q.cancelled) :
        q'.cancelled = q.cancelled \cup {j} /\ q'.line = Remove(q.line, j)]_vars
NoLateResult == [][q.running \in Fenced(q) /\ q'.running = 0 =>
    UNCHANGED <<q.done, q.line, q.deps, q.successor, q.cancelled>>]_vars

Drain == WF_vars(Settle) => \A j \in Keys :
    (q.running = j) ~> (q.running # j)
Service == WF_vars(Dispatch) /\ WF_vars(Settle)
\* New grants, returns and edits elsewhere must not starve a continuously
\* ready waiter. An edit that blocks it starts a new wait once ready again.
Pickup == Service => \A j \in Keys :
    (j \in Queued(q) /\ Eligible(q, j)) ~>
        (q.running = j \/ j \in Fenced(q) \/ ~Eligible(q, j))
\* Every closed set containing j includes a cancelled prerequisite iff a
\* dependency path from j ends at a cancellation.
Blocked(j) ==
    \A S \in SUBSET Current(q) :
        (j \in S /\ \A k \in S : q.deps[k] \subseteq S) => S \cap q.cancelled # {}
Progress == (Service /\ <>stable) => \A j \in Keys :
    (j \in q.known) ~> (j \in q.done \cup Fenced(q) \/ (j \in Queued(q) /\ Blocked(j)))
=============================================================================
