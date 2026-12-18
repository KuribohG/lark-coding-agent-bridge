---------------------------- MODULE GraphJournal ----------------------------
EXTENDS QueueGraph
CONSTANT Fault
ASSUME /\ Size = 3
       /\ Fault \in {"Normal", "EarlyMarker", "NoReceipt", "Promote", "Rollback",
                      "ReplayWrite", "EarlyReply", "Latest", "WaitForAck"}

\* A serial producer resends any acknowledged operation or its next request.
\* Each request has an immutable identity and payload. Operation 5 redirects
\* a waiting child while its original parent is still running.
Apply(s, i) ==
    CASE i = 1  -> Insert(s, 1, {})
      [] i = 2  -> Insert(s, 2, {})
      [] i = 3  -> Edit(s, 2, {1})
      [] i = 4  -> Claim(s, 1)
      [] i = 5  -> Replace(s, 1, 3, {})
      [] i = 6  -> Release(s, TRUE)
      [] i = 7  -> Claim(s, 3)
      [] i = 8  -> Release(s, TRUE)
      [] i = 9  -> Claim(s, 2)
      [] i = 10 -> Release(s, TRUE)

\* Independently tabulated committed images, including the writer slot.
\* An old writer's late success must leave both jobs pending.
Image(keys, line, writer, done, successor, parent) ==
    [known |-> keys, line |-> line, running |-> writer, done |-> done,
     cancelled |-> {}, successor |-> <<successor, 0, 0>>, deps |-> <<{}, parent, {}>>]
Prefix == <<
    Image({},    <<>>,    0, {},     0, {}),
    Image({1},   <<1>>,   0, {},     0, {}),
    Image({1,2}, <<1,2>>, 0, {},     0, {}),
    Image({1,2}, <<1,2>>, 0, {},     0, {1}),
    Image({1,2}, <<2>>,   1, {},     0, {1}),
    Image(Keys,  <<2,3>>, 1, {},     3, {3}),
    Image(Keys,  <<2,3>>, 0, {},     3, {3}),
    Image(Keys,  <<2>>,   3, {},     3, {3}),
    Image(Keys,  <<2>>,   0, {3},    3, {3}),
    Image(Keys,  <<>>,    2, {3},    3, {3}),
    Image(Keys,  <<>>,    0, {2,3},  3, {3}) >>
Count == Len(Prefix) - 1
Parts == {"queue", "edges", "receipt"}

VARIABLES graph, head, receipts, parts, ack, phase, op, reply
committed == <<graph, head, receipts>>
vars == <<committed, parts, ack, phase, op, reply>>
Init ==
    /\ graph = EmptyGraph /\ head = 0 /\ receipts = <<>> /\ parts = {}
    /\ ack = 0 /\ phase = "idle" /\ op = 0 /\ reply = EmptyGraph

Request(i) ==
    /\ phase = "idle" /\ i \in 1..Count
    /\ op' = i /\ phase' = "writing"
    /\ UNCHANGED <<committed, parts, ack, reply>>
Send == Request(ack + 1)
Duplicate == \E i \in 1..ack : Request(i)

\* Staging belongs to generation head+1. A set bit denotes a complete,
\* validated component. A torn or unwritten component retains the old
\* value. Every write order is possible. No staged value is public.
Draft ==
    LET target == Apply(graph, head + 1)
        body == IF "queue" \in parts THEN target ELSE graph
    IN [body EXCEPT !.deps = IF "edges" \in parts THEN target.deps ELSE graph.deps]
Write ==
    /\ phase = "writing" /\ op = head + 1
    /\ \E p \in Parts \ parts : parts' = parts \cup {p}
    /\ UNCHANGED <<committed, ack, phase, op, reply>>

\* The only atomic storage primitive is switching the durable generation
\* marker. A crash may occur immediately before or after this transition.
Publish ==
    /\ phase = "writing" /\ op = head + 1
    /\ \/ parts = Parts
       \/ Fault = "EarlyMarker" /\ parts = {"queue", "receipt"}
       \/ Fault = "NoReceipt" /\ parts = {"queue", "edges"}
    /\ graph' = Draft /\ head' = op
    /\ receipts' = IF "receipt" \in parts
                   THEN Append(receipts, Apply(graph, op)) ELSE receipts
    /\ phase' = "reply" /\ parts' = {} /\ reply' = graph'
    /\ UNCHANGED <<op, ack>>
Lookup ==
    /\ phase = "writing" /\ op <= head /\ op \in DOMAIN receipts
    /\ Fault # "WaitForAck" \/ op <= ack
    /\ phase' = "reply"
    /\ reply' = IF Fault = "Latest" THEN graph ELSE receipts[op]
    /\ graph' = IF Fault = "ReplayWrite" THEN receipts[op] ELSE graph
    /\ UNCHANGED <<head, receipts, parts, op, ack>>
Premature ==
    /\ Fault = "EarlyReply" /\ phase = "writing" /\ op = head + 1
    /\ phase' = "reply" /\ reply' = Apply(graph, op) /\ parts' = {}
    /\ UNCHANGED <<committed, op, ack>>
Process == Write \/ Publish \/ Lookup \/ Premature

Clear == op' = 0 /\ reply' = EmptyGraph
Deliver(i) ==
    /\ phase = "reply" /\ op = i
    /\ ack' = IF op = ack + 1 THEN op ELSE ack
    /\ phase' = "idle" /\ Clear /\ UNCHANGED <<committed, parts>>
Lose ==
    /\ phase = "reply" /\ phase' = "idle" /\ Clear
    /\ UNCHANGED <<committed, parts, ack>>
Crash ==
    /\ phase # "down" /\ phase' = "down" /\ Clear
    /\ parts' \in SUBSET parts
    /\ UNCHANGED <<committed, ack>>
Restart ==
    /\ phase = "down" /\ phase' = "idle" /\ parts' = {}
    /\ graph' = IF Fault = "Promote" /\ parts # {} THEN Draft ELSE graph
    /\ head' = IF Fault = "Rollback" /\ head > 0 THEN head - 1 ELSE head
    /\ UNCHANGED <<receipts, ack, op, reply>>
Next == Send \/ Duplicate \/ Process \/ Lose \/ Crash \/ Restart
        \/ \E i \in 1..Count : Deliver(i)
Spec == Init /\ [][Next]_vars

WholeImage == graph = Prefix[head + 1]
Receipted ==
    /\ Len(receipts) = head
    /\ \A i \in 1..head : receipts[i] = Prefix[i + 1]
Durable == [][(phase = "down" \/ phase' = "down") => UNCHANGED committed]_vars
ReadOnlyRetry == [][phase = "writing" /\ op <= head => UNCHANGED committed]_vars
NoEarlyAck == ack <= head /\ (phase = "reply" => op <= head)
OriginalReply == phase = "reply" => reply = Prefix[op + 1]
Acknowledged ==
    (<>[](phase # "down") /\ SF_vars(Send) /\ WF_vars(Process) /\
        (\A i \in 1..Count : SF_vars(Deliver(i)))) => <>(ack = Count)
=============================================================================
