----------------------------- MODULE SwarmTrace -----------------------------
EXTENDS Swarm, Json, TLC

\* Each trace starts from the same two seats. The driver selects only the
\* external input. In particular neither the grant nor the post-state of a
\* pull is taken from the runtime. A disabled input is a TLC deadlock.
Inputs == JsonDeserialize("traces.json")
VARIABLES sample, cursor, visible
trace == Inputs[sample].steps
TraceStart ==
    /\ SwarmStart /\ sample \in DOMAIN Inputs
    /\ cursor = 1 /\ visible = TRUE

\* Match public operations at their commit boundaries. Preserve the hidden
\* transitions of Swarm (wake, evidence, stop report, host loss).
Work(action) == action /\ WorkerBehavior /\ KeepHistory /\ UNCHANGED <<lost, late>>
HostAction(action) == Work(action) /\ UNCHANGED <<present, owed, high>>
Hidden(action) == action /\ UNCHANGED cursor /\ visible' = FALSE
Commit(action) == action /\ cursor' = cursor + 1 /\ visible' = TRUE
Poll(w) ==
    IF w \in awake THEN Commit(Work(Pull(w) /\ w \notin missed'))
    ELSE \* An unsignalled extra poll can only be an empty observation.
         /\ w \in present \cap IdleWorkers /\ Offers(w) = {}
         /\ Commit(UNCHANGED swarm)
ApplyInput(op, w) ==
    CASE op = "pull" -> Poll(w)
      [] op \in {"ok", "back"} ->
           IF reports[w] = 0
           THEN Hidden(HostAction(Stop(w) /\ reports'[w] = (IF op = "ok" THEN 2 ELSE 1)))
           ELSE Commit(HostAction(Collect(w)))
      [] op = "fail" -> IF w \in lost THEN Commit(Confirm(w)) ELSE Hidden(LoseAgent(w))
      [] op = "hire" -> Commit(Admit(w) /\ UNCHANGED <<lost, late>>)
      [] op = "restart" -> IF online THEN Hidden(HostAction(Crash)) ELSE Commit(HostAction(Restart))
      [] op = "edit" -> Commit(Work(Reprioritize))
      [] op \in {"cancel", "replace"} ->
           Commit(Work(ChangeParent /\ (q'.known # q.known) = (op = "replace")))
      [] op = "late" -> Commit(Replay(w))
\* The runtime pumps between operations. A worker signalled before a
\* cancellation may still poll after the last eligible job disappears.
TraceNext ==
    IF cursor = Len(trace) THEN UNCHANGED <<swarm, sample, cursor, visible>>
    ELSE /\ UNCHANGED sample
         /\ IF online /\ scan /\ Available # {} /\ (IdleWorkers \cap present) \ awake # {}
             THEN Hidden(Work(Wake))
             ELSE LET input == trace[cursor + 1] IN ApplyInput(input.op, input.w)

Flags(set) == [w \in Workers |-> w \in set]
Snapshot ==
    [line |-> q.line, running |-> q.running, last |-> last,
     done |-> [j \in Keys |-> j \in q.done], fenced |-> [j \in Keys |-> j \in Fenced(q)],
     parent |-> Parent, child |-> CHOOSE j \in q.deps[2] : TRUE,
     urgent |-> 3 \in high, owed |-> owed, frozen |-> Flags(revoked),
     team |-> Flags(Team), responsive |-> Flags(Team \ missed), tickets |-> Flags(Tickets), needsStaff |-> NeedsStaff,
     failures |-> [w \in Workers |-> IF w \in Failed
        THEN LET e == events[CHOOSE i \in DOMAIN events : events[i].agent = w]
             IN <<e.job, e.needsStaff>> ELSE <<>>]]
Matches ==
    ~visible \/ LET actual == trace[cursor].view
                 IN Assert(Snapshot = actual,
                    ToString(<<Inputs[sample].name, cursor, trace[cursor].op,
                      [k \in {f \in DOMAIN Snapshot : Snapshot[f] # actual[f]} |->
                        [model |-> Snapshot[k], runtime |-> actual[k]] ]>>))
=============================================================================
