-------------------------- MODULE ConcurrentQueue --------------------------
EXTENDS QueueGraph

\* Two workers and one graph editor use a common durable queue. Keys 1
\* and Size name successive versions of the same physical work.
CONSTANT Fault, Repair
ASSUME /\ Size \in {3, 4} /\ Repair \in BOOLEAN
       /\ Fault \in {"Normal", "Overlap", "StaleOffer", "Torn", "DropEdge",
                      "Overwrite", "Discard", "Promote", "Forget", "Clobber",
                      "StaleNeeds", "Late", "Unfence", "Spin", "Strand",
                      "Bypass", "Fail"}
Workers == {1, 2}
Idle == [w \in Workers |-> 0]
Empty == [EmptyGraph EXCEPT !.running = Idle]
Initial == Insert(Insert(Empty, 1, {}), IF Size = 3 THEN 2 ELSE 3, {})
Commands ==
    (IF Size = 4 THEN <<"add">> ELSE <<>>) \o <<"link">> \o
    (IF Repair THEN <<"cancel">> ELSE <<>>) \o <<"replace">>
Count == Len(Commands)
Active(s) == {s.running[w] : w \in Workers} \ {0}
Resource(j) == IF j = Size THEN 1 ELSE j

\* The editor can lose a race with a grant or a completion. Commit a
\* rejection with its own receipt if the operation is no longer legal.
Allowed(s, cmd) ==
    CASE cmd = "add" -> 2 \notin s.known
      [] cmd = "link" -> 2 \in Queued(s)
      [] cmd = "cancel" -> 1 \notin s.done
      [] cmd = "replace" -> 1 \notin s.done
Transform(s, cmd) ==
    CASE cmd = "add" -> Insert(s, 2, {})
      [] cmd = "link" -> Edit(s, 2, {1})
      [] cmd = "cancel" -> Cancel(s, 1)
      [] cmd = "replace" -> Replace(s, 1, Size, {})

VARIABLES q, ack, receipt, stage, base, exclusive, online,
          offers, reports, revoked, stable
durable == <<q, ack, receipt>>
draft == <<stage, base, exclusive>>
host == <<offers, reports, revoked>>
vars == <<durable, draft, online, host, stable>>
Init ==
    /\ q = Initial /\ ack = 0 /\ receipt = "none"
    /\ stage = 0 /\ base = Empty /\ exclusive = FALSE /\ online = TRUE
    /\ offers = Idle /\ reports = Idle /\ revoked = {} /\ stable = FALSE

\* Private queue, edge and receipt fragments in order. Empty denotes
\* an invalidated snapshot, even if later commits restore the same graph.
Write ==
    /\ online /\ ack < Count /\ receipt = "none" /\ stage < 3
    /\ stage' = stage + 1 /\ base' = IF stage = 0 THEN q ELSE base
    /\ UNCHANGED <<durable, host, exclusive, online, stable>>
Invalidate ==
    /\ base' = IF Fault = "Overwrite" THEN base ELSE Empty
    /\ receipt' = IF Fault = "Clobber" THEN "none" ELSE receipt
    /\ UNCHANGED <<stage, exclusive, ack, online, stable>>

\* After a conflict, serialize one retry. Host stop confirmations and
\* crashes remain possible while the editor owns the publication slot.
Publish ==
    /\ online /\ stage = 3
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
    /\ stage' = 0 /\ base' = Empty /\ UNCHANGED <<online, host, stable>>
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
    /\ online /\ ~exclusive /\ reports[w] # 0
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
    /\ stage' \in 0..stage /\ base' = IF stage' = 0 THEN Empty ELSE base
    /\ exclusive' = FALSE /\ offers' = Idle /\ reports' = Idle
    /\ revoked' = {w \in Workers : q.running[w] # 0}
    /\ UNCHANGED <<durable, stable>>
Restart ==
    /\ ~online /\ online' = TRUE /\ stage' = 0 /\ base' = Empty
    /\ receipt' = IF Fault = "Forget" THEN "none" ELSE receipt
    /\ q' = IF Fault = "Promote" /\ stage = 1 /\ base # Empty
               /\ Allowed(base, Commands[ack + 1])
            THEN [Transform(base, Commands[ack + 1]) EXCEPT !.deps = q.deps]
            ELSE q
    /\ UNCHANGED <<ack, exclusive, host, stable>>
Recover ==
    /\ ~stable /\ stable' = TRUE
    /\ UNCHANGED <<durable, draft, host, online>>
Next ==
    \/ Write \/ Publish \/ Acknowledge \/ Crash \/ Restart \/ Recover \/ Offer
    \/ \E w \in Workers : Grant(w) \/ Stop(w) \/ Collect(w)
Spec == Init /\ [][Next]_vars

Unique == q.running[1] = 0 \/ q.running[1] # q.running[2]
Exclusion == \A j, k \in Active(q) : j = k \/ Resource(j) # Resource(k)
Coherent ==
    /\ q.known = Queued(q) \cup Active(q) \cup Fenced(q) \cup q.done
    /\ Queued(q) \cap (Active(q) \cup Fenced(q) \cup q.done) = {}
    /\ Len(q.line) = Cardinality(Queued(q))
    /\ \A j \in Current(q) : q.deps[j] \subseteq Current(q)
    /\ \A j \in q.done \cup (Active(q) \ Fenced(q)) : q.deps[j] \subseteq q.done
    /\ q.done \cap (Active(q) \cup Fenced(q)) = {}
Accepted(cmd) == receipt = "none" /\ receipt' = "ok" /\ Commands[ack + 1] = cmd
Retained == [][
    /\ q.known \subseteq q'.known /\ q.done \subseteq q'.done
    /\ q.cancelled \subseteq q'.cancelled /\ Retired(q) \subseteq Retired(q')
    /\ (q'.cancelled # q.cancelled => Accepted("cancel") /\ q'.cancelled = {1})
    /\ (Retired(q') # Retired(q) => Accepted("replace") /\ Retired(q') = {1})
    ]_vars
Rewired == [][1 \notin Retired(q) /\ 1 \in Retired(q') =>
    /\ q'.successor[1] = Size
    /\ \A j \in Current(q') : (1 \in q.deps[j]) <=> (Size \in q'.deps[j])
    ]_vars
EditIsolation == [][receipt = "none" /\ receipt' # "none" =>
    /\ base = q /\ stage = 3
    /\ UNCHANGED <<q.running, q.done>>
    /\ ((receipt' = "ok") <=> Allowed(q, Commands[ack + 1]))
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
Finished == (Service /\ <>stable) =>
    <>[](ack = Count /\ Active(q) = {} /\ Current(q) \ q.cancelled = q.done)
=============================================================================
