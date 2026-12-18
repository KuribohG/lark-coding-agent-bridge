---------------------------- MODULE WriterJourney ---------------------------
EXTENDS WriterQueue

\* Both editors are waiting to replace the same running parent. The first
\* decision survives a crash. Its reader can be slow while the loser gets
\* an independent rejection and the revoked worker drains.
VARIABLE milestone
trace == <<vars, milestone>>
Observe ==
    /\ Next
    /\ milestone' =
        CASE milestone = 0 /\ ack = <<1, 0>> /\ box = <<"pending", "pending">>
             /\ q.deps[2] = {1} /\ 1 \in Active(q) /\ Accepted("replace") -> 1
          [] milestone = 1 /\ online /\ ~online' /\ 1 \in Active(q)
             /\ {box[1], box[2]} = {"ok", "pending"} -> 2
          [] milestone = 2 /\ {box'[1], box'[2]} = {"ok", "rejected"}
             /\ q'.deps[2] = {3} /\ 1 \in Active(q') -> 3
          [] milestone = 3 /\ q'.done = {2, 3} /\ ack' = <<2, 1>> -> 4
          [] OTHER -> milestone
Journey == Init /\ milestone = 0 /\ [][Observe]_trace
Unreached == milestone < 4
=============================================================================
