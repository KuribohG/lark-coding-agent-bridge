--------------------------- MODULE SwarmQueue -----------------------------
EXTENDS RosterPull

\* Keys after the initial batch are fresh versions of parent 1.
\* Configurations can reserve two such keys and allow rank changes.
CONSTANT Uses, Policy, Urgent
Editable == {}
OneStream == {3}
Seed == {1,2} \cup Streams
Versions == Keys \ (Streams \cup {2})
ASSUME Urgent \subseteq Keys /\ Editable \subseteq Keys
ASSUME Refill /\ Membership = "Fair" /\ Streams \in {{3}, {3,4}} /\ Size \notin Streams
ASSUME Policy \in {"Fair", "Churn", "Early", "Blocked", "Stale", "Local", "SkipHead",
                   "Cascade", "Leak", "Switch", "Passive", "EditSpin", "Reset", "Short",
                   "ForgetTurn", "Inherit", "Omit", "Defer", "ReservePeer",
                   "MissPeers", "RevokePeers", "AnySpare", "LocalSpare", "SerialSpare", "FirstFree"}
Both == [j \in Keys |-> CASE j \in Versions -> {1,2} [] j = 3 -> {1} [] OTHER -> {2}]
Split == [j \in Keys |-> IF j \in Versions THEN {1} ELSE {2}]
NoLocks == [j \in Keys |-> {}]
\* Both streams need a shared third resource as well as one side of the parent.
Contended == [j \in Keys |-> IF j \in Streams THEN Both[j] \cup {3} ELSE Both[j]]
VARIABLES owed, high
state == <<system, owed, high>>
\* Fresh keys are allocated consecutively, so the latest version follows
\* from the admitted keys, independently of the child edge.
Parent == IF q.known = Seed THEN 1 ELSE Cardinality(q.known)
BatchWith(team) ==
    /\ q = [Empty EXCEPT !.known = Seed, !.line = [j \in Seed |-> j], !.deps[2] = {1}]
    /\ online = TRUE /\ reports = Idle /\ InitCallsWith(Workers \ team)
    /\ present = team /\ owed = FALSE /\ high = Urgent
Batch == BatchWith(Workers)

\* A cancellation can be repaired. Replacement transfers a queued
\* position and redirects its child, even while the old writer drains.
ChangeParent ==
    /\ online /\ q.known # Keys /\ Parent \notin q.done
    /\ (\/ /\ Parent \notin q.cancelled
           /\ q' = IF Policy = "Cascade" THEN Cancel(Cancel(q, Parent), 2) ELSE Cancel(q, Parent)
        \/ LET next == Replace(q, Parent, Cardinality(q.known) + 1, {})
           IN q' = IF Policy = "Stale" \/ (Policy = "Short" /\ Parent # 1)
                 THEN [next EXCEPT !.deps[2] = {Parent}] ELSE next)
    /\ last' = CASE Policy = "ForgetTurn" -> [j \in Keys |-> 0]
                  [] Policy = "Inherit" /\ q'.known # q.known ->
                       [last EXCEPT ![Parent] = 0, ![q'.successor[Parent]] = last[Parent]]
                  [] OTHER -> [last EXCEPT ![Parent] = 0]
    /\ scan' = TRUE
    /\ UNCHANGED <<ack, box, online, present, awake, missed, reports, owed, high>>

Ready == {j \in Queued(q) : Eligible(q, j)}
First(jobs) == FirstIn(q.line, jobs)
Available == {j \in Ready :
    /\ ~(Policy = "Blocked" /\ j = 2 /\ 1 \in q.cancelled)
    /\ \A k \in Active(q) :
        (Policy = "Early" /\ k \in Fenced(q)) \/ Uses[j] \cap Uses[k] = {}}
\* Fault controls isolate a fresh stream after the ordinary jobs finish.
\* A successful peer can mask starvation of the other consumer.
FreshStream == 2 \in q.done /\ last[3] = 0 /\ 1 \notin missed
Wake ==
    /\ Available # {}
    /\ Signal(IF Policy = "Omit" /\ FreshStream /\ 1 \in IdleWorkers
              THEN awake \cup {1} ELSE IdleWorkers \cap present)
    /\ UNCHANGED <<present, owed, high>>

\* A promotion can change whose turn it is after a peer already polled.
\* On demotion of available work, serve the oldest ready job before
\* allowing another override. Further edits cannot rearm a protected scan.
Reprioritize ==
    /\ online
    /\ \E j \in Editable \cap (Current(q) \ (q.done \cup q.cancelled)) :
        /\ high' = IF j \in high THEN high \ {j} ELSE high \cup {j}
        /\ owed' = (owed \/ (Policy # "Switch" /\ j \in high \cap Available))
        /\ scan' = (scan \/ Policy = "EditSpin" \/
                    (Policy # "Passive" /\ ~owed /\ j \in Available))
    /\ UNCHANGED <<durable, present, online, reports, awake, missed>>

\* Fault controls for ignoring the head or bypassing a peer's turn.
FairChoices(head, pool, jobs) ==
    CASE Policy = "FirstFree" -> {First(pool)} \cap jobs
      [] Policy = "SkipHead" \/ (Policy = "LocalSpare" /\ head \notin pool) ->
           FifoChoice(q.line, Uses, head, jobs, jobs)
      [] Policy \in {"AnySpare", "SerialSpare"} /\ head \notin pool ->
           LET spare == DisjointFrom(Uses, pool, head)
           IN IF Policy = "AnySpare" \/ spare = {} THEN jobs \cap spare
              ELSE jobs \cap {First(spare)}
      [] OTHER -> FifoChoice(q.line, Uses, head, pool, jobs)

\* Only runnable urgent work can override the fair choice. Filter by
\* caller last, so an empty pull cannot steal a peer's turn.
Offers(w) ==
    LET turn == [j \in Available |-> Turn(w, j)]
        jobs == {j \in DOMAIN turn : turn[j] = w}
        pool == {j \in DOMAIN turn : turn[j] \in IdleWorkers}
        priority == IF Policy = "Leak" THEN Streams ELSE high
        fast == (IF Policy = "Local" THEN jobs ELSE pool) \cap priority
    IN IF jobs = {} THEN {}
       ELSE IF ~owed /\ fast # {} THEN jobs \cap {First(fast)}
            ELSE FairChoices(First(Ready), pool, jobs)
WaitForPeer(w) == w = 2 /\ 1 \in awake /\ FreshStream
Pull(w) ==
    /\ ~(Policy = "Defer" /\ WaitForPeer(w))
    /\ RespondTo(w, IF Policy = "ReservePeer" /\ WaitForPeer(w) THEN {} ELSE Offers(w))
    /\ UNCHANGED <<present, high>>
    /\ owed' = IF q.running[w] = q'.running[w] THEN owed
               ELSE (Urgent # {} \/ Editable # {}) /\ q'.running[w] # First(Ready)

\* Fault controls. A late stop corrupts the status of unrelated workers.
BadStop(w) ==
    /\ Policy \in {"MissPeers", "RevokePeers"} /\ q.running[w] \in Fenced(q)
    /\ Report(w, FALSE)
    /\ missed' = missed \cup (IF Policy = "MissPeers" THEN IdleWorkers
                   ELSE {v \in Workers : reports[v] = 2 /\ q.running[v] \notin Fenced(q)})
    /\ UNCHANGED <<durable, awake, online, scan>>

\* The caller supplies the IDs allowed to rejoin. No membership history,
\* qualifications or failure evidence participates in the choice of a job.
MoveFor(allowed) ==
    \/ ChangeParent \/ Reprioritize \/ Wake \/ \E w \in Workers : Pull(w)
    \/ /\ \E w \in Workers : (w \in allowed /\ Join(w)) \/ Leave(w)
       /\ owed' = (owed /\ Policy # "Churn") /\ UNCHANGED high
    \/ /\ UNCHANGED <<present, owed>>
       /\ (Crash \/ Restart \/ \E w \in Workers : Stop(w) \/ Collect(w) \/ BadStop(w))
       /\ high' = IF Policy = "Reset" /\ ~online THEN Urgent ELSE high
=============================================================================
