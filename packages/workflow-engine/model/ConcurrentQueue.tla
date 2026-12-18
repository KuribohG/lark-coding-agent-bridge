-------------------------- MODULE ConcurrentQueue --------------------------
EXTENDS QueueCore

\* Two workers and one graph editor use a common durable queue. Keys 1
\* and Size name successive versions of the same physical work.
CONSTANT Commands
ASSUME /\ Size \in {3, 4}
       /\ Fault \in {"Normal", "Overlap", "StaleOffer", "Torn", "DropEdge",
                      "Overwrite", "Discard", "Promote", "Forget", "Clobber",
                      "StaleNeeds", "Late", "Unfence", "Spin", "Strand",
                      "Bypass", "Fail", "Refuse", "Amnesia", "EarlyFree", "Cut",
                      "OldKey"}
       /\ \A i \in DOMAIN Commands : Commands[i] \in {"add", "link", "cancel", "replace"}
Count == Len(Commands)

VARIABLES stable, ack, receipt, writing, base, exclusive, offers
durable == <<q, ack, receipt>>
draft == <<writing, base, exclusive>>
host == <<offers, reports, missed>>
vars == <<durable, draft, online, host, stable>>
Init ==
    /\ Begin /\ missed = {} /\ stable = FALSE /\ ack = 0 /\ receipt = "none" /\ offers = Idle
    /\ writing = FALSE /\ base = Empty /\ exclusive = FALSE

\* GraphJournal checks fragment ordering. Here a draft is either absent,
\* current or invalidated. A worker commit invalidates even an ABA snapshot.
Write ==
    /\ online /\ ack < Count /\ receipt = "none" /\ ~writing
    /\ writing' = TRUE /\ base' = q
    /\ UNCHANGED <<durable, host, exclusive, online, stable>>
Invalidate ==
    /\ base' = IF Fault = "Overwrite" THEN base ELSE Empty
    /\ receipt' = IF Fault = "Clobber" THEN "none" ELSE receipt
    /\ UNCHANGED <<writing, exclusive, ack, online, stable>>

\* After a conflict, serialize one retry. Host stop confirmations and
\* crashes remain possible while the editor owns the publication slot.
Publish ==
    /\ online /\ writing
    /\ IF base = Empty
       THEN /\ UNCHANGED durable /\ exclusive' = (Fault # "Spin")
       ELSE /\ Decide(base, Commands[ack + 1], receipt')
            /\ UNCHANGED ack /\ exclusive' = FALSE
    /\ writing' = FALSE /\ base' = Empty /\ UNCHANGED <<online, host, stable>>
Acknowledge ==
    /\ online /\ receipt # "none"
    /\ ack' = ack + 1 /\ receipt' = "none"
    /\ UNCHANGED <<q, draft, online, host, stable>>

\* Offers are speculative. A worker must revalidate the head, dependencies
\* and physical resource at the durable grant, before starting any work.
Offer ==
    /\ online
    /\ \E w \in Workers, j \in Choices :
        /\ q.running[w] = 0 /\ offers[w] = 0
        /\ offers' = [offers EXCEPT ![w] = j]
    /\ UNCHANGED <<durable, draft, reports, missed, online, stable>>
Grant(w) ==
    /\ online /\ ~exclusive /\ offers[w] # 0
    /\ LET j == offers[w] IN
       IF j \in Choices \/ Fault = "StaleOffer"
          \/ (Fault = "Cut" /\ j \in Queued(q) /\ Eligible(q, j) /\ Free(j))
          \/ (Fault = "StaleNeeds" /\ j \in Queued(q) /\ ~Eligible(q, j))
       THEN /\ Reserve(w, j)
            /\ Invalidate
       ELSE UNCHANGED <<durable, draft, online, stable>>
    /\ offers' = [offers EXCEPT ![w] = 0]
    /\ UNCHANGED <<reports, missed>>

Stop(w) ==
    /\ Report(w, stable /\ Fault # "Fail")
    /\ UNCHANGED <<durable, draft, online, offers, missed, stable>>
Collect(w) ==
    /\ online /\ ~exclusive /\ CanCollect(w)
    /\ Resolve(w, {}) /\ missed' = missed \ {w}
    /\ UNCHANGED offers /\ Invalidate

Crash ==
    /\ PowerLoss /\ missed' = Workers \ IdleWorkers
    /\ writing' \in (IF writing THEN BOOLEAN ELSE {FALSE})
    /\ base' = IF writing' THEN base ELSE Empty
    /\ exclusive' = FALSE /\ offers' = Idle
    /\ UNCHANGED <<durable, stable>>
Restart ==
    /\ ResumeHost /\ writing' = FALSE /\ base' = Empty
    /\ receipt' = IF Fault = "Forget" THEN "none" ELSE receipt
    /\ q' = IF Fault = "Promote" /\ writing /\ base # Empty
               /\ Allowed(base, Commands[ack + 1])
            THEN [Transform(base, Commands[ack + 1]) EXCEPT !.deps = q.deps]
            ELSE q
    /\ UNCHANGED <<ack, exclusive, offers, reports, stable>>
Recover ==
    /\ ~stable /\ stable' = TRUE
    /\ UNCHANGED <<durable, draft, host, online>>
Next ==
    \/ Write \/ Publish \/ Acknowledge \/ Crash \/ Restart \/ Recover \/ Offer
    \/ \E w \in Workers : Grant(w) \/ Stop(w) \/ Collect(w)
Spec == Init /\ [][Next]_vars

Accepted(cmd) == receipt = "none" /\ receipt' = "ok" /\ Commands[ack + 1] = cmd
Retained == [][History(Accepted("cancel"), Accepted("replace"))]_vars
EditIsolation == [][receipt = "none" /\ receipt' # "none" =>
    /\ base = q /\ writing
    /\ DecisionOK(Commands[ack + 1], receipt')
    ]_vars
Durable == [][(~online \/ ~online') => UNCHANGED durable]_vars
ReceiptStable == [][
    /\ (ack' # ack => ack' = ack + 1 /\ receipt # "none" /\ receipt' = "none")
    /\ (receipt # "none" /\ ack' = ack => receipt' = receipt)
    ]_vars
\* Progress assumes eventual uptime. No fairness names a job or requires
\* a successful CAS. Publication can make progress by reporting a conflict.
Editor == <>[]online /\ WF_vars(Write) /\ WF_vars(Publish) /\ WF_vars(Acknowledge)
Edited == Editor => <>(ack = Count)
Host == Editor /\ \A w \in Workers : WF_vars(Stop(w)) /\ WF_vars(Collect(w))
Drained == Host => SlotsDrain
Service == Host /\ WF_vars(Offer) /\ (\A w \in Workers : WF_vars(Grant(w)))
Picked == Service => WaitersServed
\* Explicit cancellation may permanently block a waiting descendant.
\* Once repaired, the old cancellation no longer excuses a pending job.
Finished == (Service /\ <>stable) => <>[](ack = Count /\ Settled({}))
=============================================================================
