-------------------------- MODULE ConcurrentQueue --------------------------
EXTENDS QueueGraph

\* Two workers and one graph editor use a common durable queue. Keys 1
\* and Size name successive versions of the same physical work.
CONSTANT Fault, Commands
ASSUME /\ Size \in {3, 4}
       /\ Fault \in {"Normal", "Overlap", "StaleOffer", "Torn", "DropEdge",
                      "Overwrite", "Discard", "Promote", "Forget", "Clobber",
                      "StaleNeeds", "Late", "Unfence", "Spin", "Strand",
                      "Bypass", "Fail", "Refuse", "Amnesia", "EarlyFree", "Cut",
                      "OldKey"}
       /\ \A i \in DOMAIN Commands : Commands[i] \in {"add", "link", "cancel", "replace"}
Workers == {1, 2}
Idle == [w \in Workers |-> 0]
Empty == [EmptyGraph EXCEPT !.running = Idle]
Initial == Insert(Insert(Empty, 1, {}), IF Size = 3 THEN 2 ELSE 3, {})

\* The configuration selects the editor's input independently of the protocol.
Load == IF Size = 4 THEN <<"add">> ELSE <<>>
Forward == Load \o <<"link", "replace">>
Repair == Load \o <<"link", "cancel", "replace">>
CancelOnly == Load \o <<"link", "cancel">>
OldRequests == Load \o <<"replace", "link", "cancel", "replace">>
LateAdd == <<"link", "add", "add", "link", "replace">>
CancelFirst == Load \o <<"cancel", "cancel", "link", "replace">>
NoEdits == <<>>
Count == Len(Commands)
Active(s) == {s.running[w] : w \in Workers} \ {0}
Resource(j) == IF j = Size THEN 1 ELSE j

\* The editor can lose a race with a grant or a completion. Commit a
\* rejection with its own receipt if the operation is no longer legal.
Allowed(s, cmd) ==
    /\ Fault # "Refuse"
    /\ CASE cmd = "add" -> 2 \notin s.known
         [] cmd = "link" -> 2 \in Queued(s) /\ (1 \in Current(s) \/ Fault = "OldKey")
         [] cmd = "cancel" -> 1 \in Current(s) \ (s.done \cup s.cancelled)
         [] cmd = "replace" -> 1 \in Current(s) \ s.done /\ Size \notin s.known
Transform(s, cmd) ==
    CASE cmd = "add" -> Insert(s, 2, {})
      [] cmd = "link" -> Edit(s, 2, {1})
      [] cmd = "cancel" -> Cancel(s, 1)
      [] cmd = "replace" -> Replace(s, 1, Size, {})

VARIABLES q, ack, receipt, writing, base, exclusive, online,
          offers, reports, revoked, stable
durable == <<q, ack, receipt>>
draft == <<writing, base, exclusive>>
host == <<offers, reports, revoked>>
vars == <<durable, draft, online, host, stable>>
Init ==
    /\ q = Initial /\ ack = 0 /\ receipt = "none"
    /\ writing = FALSE /\ base = Empty /\ exclusive = FALSE /\ online = TRUE
    /\ offers = Idle /\ reports = Idle /\ revoked = {} /\ stable = FALSE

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
       ELSE /\ LET cmd == Commands[ack + 1]
                   accept == Allowed(base, cmd)
                   image == IF accept THEN Transform(base, cmd) ELSE base
               IN /\ q' = CASE Fault = "Torn" /\ cmd = "replace" ->
                                   [image EXCEPT !.deps = base.deps]
                             [] Fault = "DropEdge" /\ accept /\ cmd = "replace" ->
                                   [image EXCEPT !.deps[2] = {}]
                             [] OTHER -> image
                  /\ receipt' = IF accept THEN "ok" ELSE "rejected"
            /\ UNCHANGED ack /\ exclusive' = FALSE
    /\ writing' = FALSE /\ base' = Empty /\ UNCHANGED <<online, host, stable>>
Acknowledge ==
    /\ online /\ receipt # "none"
    /\ ack' = ack + 1 /\ receipt' = "none"
    /\ UNCHANGED <<q, draft, online, host, stable>>

\* Offers are speculative. A worker must revalidate the head, dependencies
\* and physical resource at the durable grant, before starting any work.
Free(j) == Fault = "Overlap" \/ \A k \in Active(q) : Resource(k) # Resource(j)
Positions == {i \in DOMAIN q.line : Eligible(q, q.line[i]) /\ Free(q.line[i])}
Choices == {q.line[i] : i \in {h \in Positions :
               Fault = "Bypass" \/ \A k \in Positions : h <= k}}
Offer ==
    /\ online
    /\ \E w \in Workers, j \in Choices :
        /\ q.running[w] = 0 /\ offers[w] = 0
        /\ offers' = [offers EXCEPT ![w] = j]
    /\ UNCHANGED <<durable, draft, reports, revoked, online, stable>>
Grant(w) ==
    /\ online /\ ~exclusive /\ offers[w] # 0
    /\ LET j == offers[w] IN
       IF j \in Choices \/ Fault = "StaleOffer"
          \/ (Fault = "Cut" /\ j \in Queued(q) /\ Eligible(q, j) /\ Free(j))
          \/ (Fault = "StaleNeeds" /\ j \in Queued(q) /\ ~Eligible(q, j))
       THEN /\ q' = [Claim(q, j) EXCEPT !.running = [q.running EXCEPT ![w] = j]]
            /\ Invalidate
       ELSE UNCHANGED <<durable, draft, online, stable>>
    /\ offers' = [offers EXCEPT ![w] = 0]
    /\ UNCHANGED <<reports, revoked>>

\* The durable slot covers a live process or a reservation. Reports 1
\* and 2 certify quiescence with failure and success respectively. The
\* supervisor can always supply failure for a silent attempt before recovery.
Stop(w) ==
    /\ online /\ q.running[w] # 0 /\ reports[w] = 0
    /\ \E result \in (IF stable /\ Fault # "Fail" THEN {2} ELSE {1, 2}) :
         reports' = [reports EXCEPT ![w] = result]
    /\ UNCHANGED <<durable, draft, online, offers, revoked, stable>>

\* Project a single slot through the same release rule as DynamicQueue.
\* Check authority at publication, even if success arrived before the edit.
Collect(w) ==
    /\ online /\ ~exclusive
    /\ (reports[w] # 0 \/ (Fault = "EarlyFree" /\ w \in revoked))
    /\ (Fault # "Strand" \/ w \notin revoked)
    /\ LET j == q.running[w]
           single == [q EXCEPT !.running = j]
           updated == Release(single, reports[w] = 2 /\
                              (w \notin revoked \/ Fault = "Unfence"))
           slots == [q.running EXCEPT ![w] = 0]
       IN q' = CASE Fault = "Late" /\ reports[w] = 2 /\ j \in Retired(q) ->
                       [q EXCEPT !.running = slots, !.done = @ \cup {j}]
                 [] Fault = "Discard" /\ reports[w] = 1 /\ j \notin Fenced(q) ->
                       [q EXCEPT !.running = slots, !.known = @ \ {j}]
                 [] OTHER -> [updated EXCEPT !.running = slots]
    /\ reports' = [reports EXCEPT ![w] = 0] /\ revoked' = revoked \ {w}
    /\ UNCHANGED offers /\ Invalidate

Crash ==
    /\ online /\ online' = FALSE
    /\ writing' \in (IF writing THEN BOOLEAN ELSE {FALSE})
    /\ base' = IF writing' THEN base ELSE Empty
    /\ exclusive' = FALSE /\ offers' = Idle /\ reports' = Idle
    /\ revoked' = {w \in Workers : q.running[w] # 0}
    /\ UNCHANGED <<durable, stable>>
Restart ==
    /\ ~online /\ online' = TRUE /\ writing' = FALSE /\ base' = Empty
    /\ receipt' = IF Fault = "Forget" THEN "none" ELSE receipt
    /\ q' = IF Fault = "Promote" /\ writing /\ base # Empty
               /\ Allowed(base, Commands[ack + 1])
            THEN [Transform(base, Commands[ack + 1]) EXCEPT !.deps = q.deps]
            ELSE q
    /\ revoked' = IF Fault = "Amnesia" THEN {} ELSE revoked
    /\ UNCHANGED <<ack, exclusive, offers, reports, stable>>
Recover ==
    /\ ~stable /\ stable' = TRUE
    /\ UNCHANGED <<durable, draft, host, online>>
Next ==
    \/ Write \/ Publish \/ Acknowledge \/ Crash \/ Restart \/ Recover \/ Offer
    \/ \E w \in Workers : Grant(w) \/ Stop(w) \/ Collect(w)
Spec == Init /\ [][Next]_vars

Unique == q.running[1] = 0 \/ q.running[1] # q.running[2]
Exclusion == \A j, k \in Active(q) : j = k \/ Resource(j) # Resource(k)
Coherent == AccountedFor(q, Active(q)) /\ InDependencyOrder(q, Active(q))
Accepted(cmd) == receipt = "none" /\ receipt' = "ok" /\ Commands[ack + 1] = cmd
Retained == [][
    /\ PreservesHistory(q, q')
    /\ (q'.cancelled # q.cancelled => Accepted("cancel") /\ q'.cancelled = {1})
    /\ (Retired(q') # Retired(q) => Accepted("replace") /\ Retired(q') = {1})
    ]_vars
Rewired == [][Redirects(q, q')]_vars

\* Check a rejection against the public state, independently of Allowed.
\* Only the four commands above exist, and key 1 is present initially.
Rejectable(cmd) ==
    CASE cmd = "add" -> 2 \in q.known
      [] cmd = "link" -> 2 \notin q.known \/ 2 \in Active(q) \cup q.done
                         \/ q.successor[1] # 0
      [] cmd = "cancel" -> 1 \in q.done \cup Fenced(q)
      [] cmd = "replace" -> 1 \in q.done \/ q.successor[1] # 0
EditIsolation == [][receipt = "none" /\ receipt' # "none" =>
    /\ base = q /\ writing
    /\ UNCHANGED <<q.running, q.done>>
    /\ receipt' = IF Rejectable(Commands[ack + 1]) THEN "rejected" ELSE "ok"
    /\ (receipt' = "rejected" => q' = q)
    /\ (Accepted("add") => 2 \in Queued(q'))
    /\ (Accepted("link") => q'.deps[2] = {1})
    /\ (Accepted("cancel") => 1 \in q'.cancelled)
    /\ (Accepted("replace") => 1 \in Retired(q') /\ Size \in Queued(q'))
    ]_vars
Durable == [][(~online \/ ~online') => UNCHANGED durable]_vars
ReceiptStable == [][
    /\ (ack' # ack => ack' = ack + 1 /\ receipt # "none" /\ receipt' = "none")
    /\ (receipt # "none" /\ ack' = ack => receipt' = receipt)
    ]_vars
\* The authorization check alone cannot detect a lost revocation bit.
SlotSafety == [][\A w \in Workers :
    /\ (~online' /\ q'.running[w] # 0 => w \in revoked')
    /\ (q.running[w] # 0 =>
        IF q'.running[w] = 0 THEN reports[w] # 0
        ELSE q'.running[w] = q.running[w] /\ (w \in revoked => w \in revoked'))
    ]_vars
\* A failed job can reappear at the tail while another worker still
\* holds an old offer for it. Eligibility alone does not preserve FIFO.
GrantOrder == [][\A j \in Active(q') \ Active(q) :
    \E i \in DOMAIN q.line :
        /\ q.line[i] = j
        /\ \A h \in 1..(i-1) :
            ~Eligible(q, q.line[h]) \/ \E k \in Active(q) : Resource(k) = Resource(q.line[h])
    ]_vars
Authorized == [][\A j \in q'.done \ q.done :
    /\ j \notin Fenced(q)
    /\ \E w \in Workers \ revoked : q.running[w] = j /\ reports[w] = 2]_vars

\* Progress assumes eventual uptime. No fairness names a job or requires
\* a successful CAS. Publication can make progress by reporting a conflict.
Editor == <>[]online /\ WF_vars(Write) /\ WF_vars(Publish) /\ WF_vars(Acknowledge)
Edited == Editor => <>(ack = Count)
Host == Editor /\ \A w \in Workers : WF_vars(Stop(w)) /\ WF_vars(Collect(w))
Drained == Host => \A w \in Workers : (q.running[w] # 0) ~> (q.running[w] = 0)
Service == Host /\ WF_vars(Offer) /\ (\A w \in Workers : WF_vars(Grant(w)))
Picked == Service => \A j \in Keys :
    (j \in Queued(q) /\ Eligible(q, j)) ~>
        (j \in Active(q) \/ j \in Fenced(q) \/ ~Eligible(q, j))
\* Explicit cancellation may permanently block a waiting descendant.
\* Once repaired, the old cancellation no longer excuses a pending job.
Finished == (Service /\ <>stable) =>
    <>[](ack = Count /\ Active(q) = {} /\
         \A j \in Current(q) \ (q.done \cup q.cancelled) :
              j \in Queued(q) /\ BlockedByCancel(q, j))
=============================================================================
