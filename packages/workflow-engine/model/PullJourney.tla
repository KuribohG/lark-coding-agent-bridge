---------------------------- MODULE PullJourney ----------------------------
EXTENDS PullQueue

\* Both workers wake. One claims the parent and the other initially could
\* take the child. A link intervenes, so the second pull must return empty.
\* Then both editors compete to replace the parent across a crash.
VARIABLE milestone
trace == <<vars, milestone>>
Observe ==
    /\ Next
    /\ milestone' =
        CASE milestone = 0 /\ awake = Workers /\ 1 \in Active(q')
             /\ q'.deps[2] = {} /\ 2 \in Queued(q') -> 1
          [] milestone = 1 /\ 1 \in Active(q) /\ awake # {} /\ Accepted("link") -> 2
          [] milestone = 2 /\ 1 \in Active(q) /\ q.deps[2] = {1}
             /\ awake # {} /\ awake' = {} /\ missed' = {} /\ online'
             /\ UNCHANGED durable -> 3
          [] milestone = 3 /\ ack = <<1, 0>> /\ box = <<"pending", "pending">>
             /\ q.deps[2] = {1} /\ 1 \in Active(q) /\ Accepted("replace") -> 4
          [] milestone = 4 /\ online /\ ~online' /\ 1 \in Active(q)
             /\ {box[1], box[2]} = {"ok", "pending"} -> 5
          [] milestone = 5 /\ {box'[1], box'[2]} = {"ok", "rejected"}
             /\ q'.deps[2] = {3} /\ 1 \in Active(q') -> 6
          [] milestone = 6 /\ q'.done = {2, 3} /\ ack' = <<2, 1>> -> 7
          [] OTHER -> milestone
Journey == Init /\ milestone = 0 /\ [][Observe]_trace
Unreached == milestone < 7
=============================================================================
