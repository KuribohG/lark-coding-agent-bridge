----------------------------- MODULE QueueCore -----------------------------
EXTENDS QueueGraph

\* Shared work and host state. The controller chooses how to serialize
\* requests. Safety is checked at the public transition, under either policy.
CONSTANT Fault, WorkerCount
ASSUME WorkerCount \in Nat \ {0}
VARIABLES q, online, reports, missed
core == <<q, online, reports, missed>>
Workers == 1..WorkerCount
IdleWorkers == {w \in Workers : q.running[w] = 0}
\* Only idle workers can renew contact. A missed owner therefore
\* stays fenced until collection, even across a rejoin or restart.
revoked == missed \ IdleWorkers
Idle == [w \in Workers |-> 0]
Empty == [EmptyGraph EXCEPT !.running = Idle]
Initial == Insert(Insert(Empty, 1, {}), IF Size = 3 THEN 2 ELSE 3, {})

\* Test programs describe requests independently of the protocol.
Load == IF Size = 4 THEN <<"add">> ELSE <<>>
Forward == Load \o <<"link", "replace">>
Repair == Load \o <<"link", "cancel", "replace">>
CancelOnly == Load \o <<"link", "cancel">>
OldRequests == Load \o <<"replace", "link", "cancel", "replace">>
LateAdd == <<"link", "add", "add", "link", "replace">>
CancelFirst == Load \o <<"cancel", "cancel", "link", "replace">>
NoEdits == <<>>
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

Begin ==
    /\ q = Initial /\ online = TRUE /\ reports = Idle

\* A rejection is also a durable decision. Only the caller installs its receipt.
Decide(snapshot, cmd, reply) ==
    LET accept == Allowed(snapshot, cmd)
        image == IF accept THEN Transform(snapshot, cmd) ELSE snapshot
    IN /\ q' = CASE Fault = "Prepend" /\ accept /\ cmd = "add" ->
                        [image EXCEPT !.line = <<2>> \o snapshot.line]
                  [] Fault = "Torn" /\ cmd = "replace" ->
                        [image EXCEPT !.deps = snapshot.deps]
                  [] Fault = "DropEdge" /\ accept /\ cmd = "replace" ->
                        [image EXCEPT !.deps[2] = {}]
                  [] OTHER -> image
       /\ reply = IF accept THEN "ok" ELSE "rejected"

Free(j) == Fault = "Overlap" \/ \A k \in Active(q) : Resource(k) # Resource(j)
Positions == {i \in DOMAIN q.line : Eligible(q, q.line[i]) /\ Free(q.line[i])}
Choices == {q.line[i] : i \in {h \in Positions :
               Fault = "Bypass" \/ \A k \in Positions : h <= k}}
Reserve(w, j) ==
    q' = [Claim(q, j) EXCEPT !.running = [q.running EXCEPT ![w] = j]]

\* The durable slot covers a live process or a reservation. Reports 1
\* and 2 certify quiescence with failure and success respectively. The
\* supervisor can confirm failure for a silent attempt independently.
Report(w, healthy) ==
    /\ online /\ q.running[w] # 0 /\ reports[w] = 0
    /\ \E result \in (IF healthy THEN {2} ELSE {1, 2}) :
         reports' = [reports EXCEPT ![w] = result]

\* Returning a stream slot appends its next independent job at the tail.
\* Ordinary attempts can commit success only while still authorized.
CanCollect(w) ==
    /\ (reports[w] # 0 \/ (Fault = "EarlyFree" /\ w \in revoked))
    /\ (Fault # "Strand" \/ w \notin revoked)
Resolve(w, streams) ==
    /\ LET j == q.running[w]
           single == [q EXCEPT !.running = j]
           updated == Release(single, reports[w] = 2 /\ Fault # "LoseSuccess" /\ j \notin streams /\
                              (w \notin revoked \/ Fault = "Unfence"))
           slots == [q.running EXCEPT ![w] = 0]
       IN q' = CASE Fault = "Late" /\ reports[w] = 2 /\ j \in Retired(q) ->
                       [q EXCEPT !.running = slots, !.done = @ \cup {j}]
                 [] Fault = "Front" /\ j \in Queued(updated) ->
                       [updated EXCEPT !.running = slots, !.line = <<j>> \o q.line]
                 [] Fault = "Discard" /\ reports[w] = 1 /\ j \notin Fenced(q) ->
                       [q EXCEPT !.running = slots, !.known = @ \ {j}]
                 [] OTHER -> [updated EXCEPT !.running = slots]
    /\ reports' = [reports EXCEPT ![w] = 0]

PowerLoss == online /\ online' = FALSE /\ reports' = Idle
ResumeHost ==
    /\ ~online /\ online' = TRUE
    /\ missed' = IF Fault = "Amnesia" THEN missed \cap IdleWorkers ELSE missed

Unique == Cardinality(Active(q)) = Cardinality({w \in Workers : q.running[w] # 0})
Exclusion == \A j, k \in Active(q) : j = k \/ Resource(j) # Resource(k)
Coherent == AccountedFor(q, Active(q)) /\ InDependencyOrder(q, Active(q))
Rewired == [][Redirects(q, q')]_core
History(cancel, replace) ==
    /\ PreservesHistory(q, q')
    /\ (q'.cancelled # q.cancelled => cancel /\ q'.cancelled = {1})
    /\ (Retired(q') # Retired(q) => replace /\ Retired(q') = {1})

\* Check a rejection against the public state, independently of Allowed.
\* Only the four commands above exist, and key 1 is present initially.
Rejectable(cmd) ==
    CASE cmd = "add" -> 2 \in q.known
      [] cmd = "link" -> 2 \notin q.known \/ 2 \in Active(q) \cup q.done
                         \/ q.successor[1] # 0
      [] cmd = "cancel" -> 1 \in q.done \cup Fenced(q)
      [] cmd = "replace" -> 1 \in q.done \/ q.successor[1] # 0
DecisionOK(cmd, reply) ==
    /\ UNCHANGED <<q.running, q.done>>
    /\ reply = IF Rejectable(cmd) THEN "rejected" ELSE "ok"
    /\ (reply = "rejected" => q' = q)
    /\ (reply = "ok" =>
        CASE cmd = "add" -> q'.line = Append(q.line, 2) /\ q'.deps[2] = {}
          [] cmd = "link" -> q'.deps[2] = {1} /\ q'.line = q.line
          [] cmd = "cancel" -> 1 \in q'.cancelled /\ q'.line = Remove(q.line, 1)
          [] cmd = "replace" -> 1 \in Retired(q') /\ Size \in Queued(q'))

\* The authorization check alone cannot detect a lost revocation bit.
SlotSafety == [][\A w \in Workers :
    /\ (~online' /\ q'.running[w] # 0 => w \in revoked')
    \* Only a previously occupied slot can report. The first result stands
    \* until collection or a crash, even when that slot has been revoked.
    /\ (reports'[w] # 0 => online /\ online' /\ q.running[w] # 0 /\ q'.running[w] # 0)
    /\ (reports[w] # 0 /\ online' /\ q'.running[w] # 0 => reports'[w] = reports[w])
    /\ (q.running[w] # 0 =>
        IF q'.running[w] = 0 THEN reports[w] # 0
        ELSE q'.running[w] = q.running[w] /\ (w \in revoked => w \in revoked'))
    ]_core
\* A failed job can reappear at the tail while another worker still
\* holds an old offer for it. Eligibility alone does not preserve FIFO.
GrantOrder == [][\A j \in Active(q') \ Active(q) :
    \E i \in DOMAIN q.line :
        /\ q.line[i] = j
        /\ \A h \in 1..(i-1) :
            ~Eligible(q, q.line[h]) \/ \E k \in Active(q) : Resource(k) = Resource(q.line[h])
    ]_core
Authorized == [][\A j \in q'.done \ q.done :
    /\ j \notin Fenced(q)
    /\ \E w \in Workers \ revoked : q.running[w] = j /\ reports[w] = 2]_core

SlotsDrain == \A w \in Workers : (q.running[w] # 0) ~> (q.running[w] = 0)
WaitersServed == \A j \in Keys :
    (j \in Queued(q) /\ Eligible(q, j)) ~>
        (j \in Active(q) \/ j \in Fenced(q) \/ ~Eligible(q, j))
Settled(streams) ==
    /\ Active(q) \subseteq streams
    /\ \A j \in Current(q) \ (q.done \cup q.cancelled \cup streams) :
           j \in Queued(q) /\ BlockedByCancel(q, j)
=============================================================================
