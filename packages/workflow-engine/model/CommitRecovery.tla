-------------------------- MODULE CommitRecovery ---------------------------
EXTENDS Naturals, Sequences

\* One serial client. Its command number is also its retry identity.
\* The crashable command processor loses the in-flight exchange. Worker
\* termination and reassignment are separate service-level transitions.
CONSTANT Mode
ASSUME Mode \in {"Atomic", "ForgetReceipt", "BudgetFirst", "ApplyTwice", "Latest"}
Commands == <<"claim", "save", "return", "claim", "finish">>
Count == Len(Commands)
VARIABLES db, receipts, acknowledged, phase, op, reply
vars == <<db, receipts, acknowledged, phase, op, reply>>

\* A separate oracle for the effects of each committed prefix. The second
\* claim consumes the last credit and must return the saved checkpoint.
State(worker, progress, credit, finished) ==
    [worker |-> worker, progress |-> progress, credit |-> credit, finished |-> finished]
Expected == <<State(0, 0, 2, FALSE), State(1, 0, 1, FALSE), State(1, 1, 1, FALSE),
              State(0, 1, 1, FALSE), State(2, 1, 0, FALSE), State(0, 1, 0, TRUE)>>

Apply(i) ==
    CASE Commands[i] = "claim"  -> [db EXCEPT !.worker = IF i = 1 THEN 1 ELSE 2,
                                               !.credit = @ - 1]
      [] Commands[i] = "save"   -> [db EXCEPT !.progress = @ + 1]
      [] Commands[i] = "return" -> [db EXCEPT !.worker = 0]
      [] Commands[i] = "finish" -> [db EXCEPT !.worker = 0, !.finished = TRUE]

Init ==
    /\ db = Expected[1] /\ receipts = <<>> /\ acknowledged = 0
    /\ phase = "idle" /\ op = 0 /\ reply = Expected[1]

Request(i) ==
    /\ phase = "idle" /\ i \in 1..Count
    /\ phase' = "request" /\ op' = i
    /\ UNCHANGED <<db, receipts, acknowledged, reply>>
Send == Request(acknowledged + 1)
Duplicate == \E i \in 1..acknowledged : Request(i)

\* Look up a committed identity before enforcing the cost of a new claim.
\* An old duplicate gets the original response even after later commits.
Commit ==
    /\ phase = "request"
    /\ LET replay == op <= Len(receipts)
           affordable == Commands[op] # "claim" \/ db.credit > 0
       IN /\ affordable \/ (replay /\ Mode # "BudgetFirst")
          /\ IF replay
             THEN /\ db' = IF Mode = "ApplyTwice" /\ Commands[op] = "save"
                           THEN Apply(op) ELSE db
                  /\ UNCHANGED receipts
                  /\ reply' = IF Mode = "Latest" THEN db ELSE receipts[op]
             ELSE /\ db' = Apply(op)
                  /\ receipts' = Append(receipts, db')
                  /\ reply' = db'
    /\ phase' = "reply" /\ UNCHANGED <<acknowledged, op>>

Clear == op' = 0 /\ reply' = Expected[1]
Deliver(i) ==
    /\ phase = "reply" /\ op = i
    /\ acknowledged' = IF i = acknowledged + 1 THEN i ELSE acknowledged
    /\ phase' = "idle" /\ Clear /\ UNCHANGED <<db, receipts>>

LoseReply ==
    /\ phase = "reply" /\ phase' = "idle" /\ Clear
    /\ UNCHANGED <<db, receipts, acknowledged>>

Crash ==
    /\ phase # "down" /\ phase' = "down" /\ Clear
    /\ receipts' = IF Mode = "ForgetReceipt" /\ acknowledged < Len(receipts)
                   THEN SubSeq(receipts, 1, acknowledged) ELSE receipts
    /\ UNCHANGED <<db, acknowledged>>

Restart ==
    /\ phase = "down" /\ phase' = "idle"
    /\ UNCHANGED <<db, receipts, acknowledged, op, reply>>

Next == Send \/ Duplicate \/ Commit \/ (\E i \in 1..Count : Deliver(i))
             \/ LoseReply \/ Crash \/ Restart
Spec == Init /\ [][Next]_vars

JobsHere == {1}
Pair == {1, 2}
None == [j \in JobsHere |-> {}]
Both == [j \in JobsHere |-> Pair]
Waiting == IF db.worker = 0 /\ ~db.finished THEN JobsHere ELSE {}
Completed == IF db.finished THEN JobsHere ELSE {}
C == INSTANCE QueueContract WITH
     Jobs <- JobsHere, Workers <- Pair, Streams <- {}, Uses <- None, Requires <- None,
     Eligible <- Both, CanFinish <- Both, pending <- Waiting,
     owner <- [j \in JobsHere |-> db.worker], done <- Completed, requested <- {}
LegalHistory == C!LegalHistory

Consistent ==
    /\ Len(receipts) \in acknowledged..(acknowledged + 1)
    /\ Len(receipts) <= Count
    /\ db = Expected[Len(receipts) + 1]
    /\ \A i \in DOMAIN receipts : receipts[i] = Expected[i + 1]
    /\ phase \in {"request", "reply"} => op \in 1..Count /\ op <= acknowledged + 1
OriginalReply == phase = "reply" => op \in DOMAIN receipts /\ reply = Expected[op + 1]
Durable == [][phase' = "down" => UNCHANGED <<db, receipts>>]_vars

\* Crashes may continue forever for safety checks. For progress, assume an
\* eventual uptime suffix. Old duplicates must not crowd out new requests
\* or count as delivery of another command's repeatedly offered response.
Recovered ==
    ((<>[](phase # "down")) /\ SF_vars(Send) /\ WF_vars(Commit)
        /\ (\A i \in 1..Count : SF_vars(Deliver(i))))
        => <>(acknowledged = Count)
=============================================================================
