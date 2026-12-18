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
Candidates(j, pool) ==
    IF last[j] = 0 \/ pool = {} \/ Policy = "Greedy" THEN pool
    ELSE LET later == {w \in pool : w > last[j]}
         IN {Least(IF later = {} THEN pool ELSE later)}

Idle == Workers \ {owner[k] : k \in C!Active}
Free(j) == \A k \in C!Active : Uses[j] \cap Uses[k] = {}
CanStart(j, pool) == Free(j) /\ Candidates(j, pool) \cap Idle # {}
ReadyPositions(order, pools) ==
    {i \in DOMAIN order : C!Ready(order[i]) /\ pools[order[i]] # {}}

\* Protect the oldest ready job's resources until they drain together.
\* While it waits, even its preferred worker may do disjoint work. Once
\* that job can start, the next grant has to be its own.
SelectGrant(order, pools) ==
    /\ ReadyPositions(order, pools) # {}
    /\ LET head == order[Least(ReadyPositions(order, pools))] IN
       \E j \in pending, w \in Idle :
          /\ C!Ready(j) /\ w \in Candidates(j, pools[j]) /\ Free(j)
          /\ (j = head \/ (~CanStart(head, pools[head]) /\
                 (Policy = "NoDrain" \/ Uses[j] \cap Uses[head] = {})))
          /\ owner' = [owner EXCEPT ![j] = w]
          /\ line' = SelectSeq(line, LAMBDA k : k # j)
    /\ UNCHANGED <<done, requested, last, stable>>

Grant == SelectGrant(line, Eligible)

Cancel(j) ==
    /\ j \in (pending \cup C!Active) \ (Streams \cup requested)
    /\ requested' = requested \cup {j}
    /\ line' = SelectSeq(line, LAMBDA k : k # j)
    /\ UNCHANGED <<owner, done, last, stable>>

\* An unsuccessful attempt includes voluntary return, checkpoint, crash
\* or lease recovery. Resolving a stopped worker requires confirmed quiescence.
Outcomes(j) ==
    IF owner[j] \notin CanFinish[j] THEN {FALSE}
    ELSE IF stable THEN {TRUE} ELSE BOOLEAN

ApplyOutcome(j, ok) ==
    /\ j \in C!Active
    /\ owner' = [owner EXCEPT ![j] = 0]
    /\ UNCHANGED <<requested, stable>>
    /\ IF j \in requested THEN UNCHANGED <<line, done, last>>
       ELSE IF ok
            THEN /\ IF j \in Streams
                    THEN /\ line' = Append(line, j) /\ UNCHANGED done
                    ELSE /\ done' = done \cup {j} /\ UNCHANGED line
                 /\ last' = [last EXCEPT ![j] = 0]
            ELSE /\ line' = IF Policy = "Drop" THEN line ELSE Append(line, j)
                 /\ last' = [last EXCEPT ![j] = owner[j]]
                 /\ UNCHANGED done

\* The abstract scheduler observes the outcome and commits in one step.
EndAttempt(w, revoked) ==
    \E j \in C!Active :
        /\ owner[j] = w
        /\ \E ok \in (IF j \in revoked \cup requested THEN {FALSE} ELSE Outcomes(j)) :
            ApplyOutcome(j, ok)

Resolve(w) == EndAttempt(w, {})

\* Transient failures may continue forever. Recovery is optional and can
\* happen after any finite prefix. Only completion depends on it.
Recover == ~stable /\ stable' = TRUE /\ UNCHANGED <<line, owner, done, requested, last>>
Next ==
    \/ Grant
    \/ \E w \in Workers : Resolve(w)
    \/ \E j \in Jobs \ Streams : Cancel(j)
    \/ Recover
    \/ /\ C!Active = {} /\ ReadyPositions(line, Eligible) = {} /\ UNCHANGED vars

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
