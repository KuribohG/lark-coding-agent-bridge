----------------------------- MODULE FairQueue -----------------------------
EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS Jobs, Workers, Streams, Uses, Requires, Eligible, CanFinish, Policy

ASSUME /\ Jobs # {} /\ Workers # {} /\ IsFiniteSet(Jobs) /\ IsFiniteSet(Workers)
       /\ Workers \subseteq Nat
       /\ Policy \in {"Fair", "Drop", "Greedy", "NoDrain"}

VARIABLES line, owner, done, requested, last, stable
vars == <<line, owner, done, requested, last, stable>>
Members(s) == {s[i] : i \in DOMAIN s}
pending == Members(line)
C == INSTANCE QueueContract WITH pending <- pending
ASSUME C!WellFormed

Init ==
    /\ line \in [1..Cardinality(Jobs) -> Jobs]
    /\ pending = Jobs
    /\ owner = [j \in Jobs |-> 0]
    /\ done = {} /\ requested = {}
    /\ last = [j \in Jobs |-> 0]
    /\ stable = FALSE

Representation ==
    /\ Len(line) = Cardinality(pending)
    /\ last \in [Jobs -> Workers \cup {0}]
    /\ stable \in BOOLEAN
    /\ \A j \in Jobs : last[j] = 0 \/ last[j] \in Eligible[j]

\* On retry choose the next eligible worker in cyclic order, even if busy.
\* The scheduler knows eligibility, never which worker can finish the job.
Least(S) == CHOOSE x \in S : \A y \in S : x <= y
Candidates(j) ==
    IF last[j] = 0 \/ Policy = "Greedy" THEN Eligible[j]
    ELSE LET later == {w \in Eligible[j] : w > last[j]}
         IN {Least(IF later = {} THEN Eligible[j] ELSE later)}

Idle == Workers \ {owner[k] : k \in C!Active}
Free(j) == \A k \in C!Active : Uses[j] \cap Uses[k] = {}
CanStart(j) == Free(j) /\ Candidates(j) \cap Idle # {}
ReadyPositions == {i \in DOMAIN line : C!Ready(line[i])}

\* Protect the oldest ready job's resources until they drain together.
\* While it waits, even its preferred worker may do disjoint work. Once
\* that job can start, the next grant has to be its own.
Grant ==
    /\ ReadyPositions # {}
    /\ LET head == line[Least(ReadyPositions)] IN
       \E j \in pending, w \in Idle :
          /\ C!Ready(j) /\ w \in Candidates(j) /\ Free(j)
          /\ (j = head \/ (~CanStart(head) /\
                 (Policy = "NoDrain" \/ Uses[j] \cap Uses[head] = {})))
          /\ owner' = [owner EXCEPT ![j] = w]
          /\ line' = SelectSeq(line, LAMBDA k : k # j)
    /\ UNCHANGED <<done, requested, last, stable>>

Cancel(j) ==
    /\ j \in (pending \cup C!Active) \ (Streams \cup requested)
    /\ requested' = requested \cup {j}
    /\ line' = SelectSeq(line, LAMBDA k : k # j)
    /\ UNCHANGED <<owner, done, last, stable>>

\* An unsuccessful attempt includes voluntary return, checkpoint, crash
\* or lease recovery. Resolving a stopped worker requires confirmed quiescence.
Resolve(w) ==
    \E j \in C!Active :
       /\ owner[j] = w
       /\ owner' = [owner EXCEPT ![j] = 0]
       /\ UNCHANGED <<requested, stable>>
       /\ IF j \in requested THEN UNCHANGED <<line, done, last>>
          ELSE \/ /\ w \in CanFinish[j]
                  /\ IF j \in Streams
                     THEN /\ line' = Append(line, j) /\ UNCHANGED done
                     ELSE /\ done' = done \cup {j} /\ UNCHANGED line
                  /\ last' = [last EXCEPT ![j] = 0]
               \/ /\ ~stable \/ w \notin CanFinish[j]
                  /\ line' = IF Policy = "Drop" THEN line ELSE Append(line, j)
                  /\ last' = [last EXCEPT ![j] = w]
                  /\ UNCHANGED done

\* Transient failures may continue forever. Recovery is optional and can
\* happen after any finite prefix. Only completion depends on it.
Recover == ~stable /\ stable' = TRUE /\ UNCHANGED <<line, owner, done, requested, last>>
Next ==
    \/ Grant
    \/ \E w \in Workers : Resolve(w)
    \/ \E j \in Jobs \ Streams : Cancel(j)
    \/ Recover
    \/ /\ C!Active = {} /\ ReadyPositions = {} /\ UNCHANGED vars

Spec == Init /\ [][Next]_vars
AttemptsEnd == \A w \in Workers : WF_vars(Resolve(w))
Service == WF_vars(Grant) /\ AttemptsEnd

\* Safety also covers indefinite pauses. Fairness is a premise only for
\* progress, never a promise that a particular job will be selected.
Conservation == C!Conservation
Exclusion == C!Exclusion
LegalHistory == C!LegalHistory
Pickup == Service => C!Pickup
Drain == AttemptsEnd => C!Drain
AfterRecovery == (Service /\ <>stable) => C!Completion
AllDone == (Service /\ <>stable) => C!AllDone
=============================================================================
