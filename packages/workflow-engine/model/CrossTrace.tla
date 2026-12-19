---------------------------- MODULE CrossTrace ----------------------------
EXTENDS CrossQueue, Json, TLC

\* Inputs name only the operation and the caller. In particular a poll
\* does not specify whether the caller got work or ended an empty turn.
Inputs == JsonDeserialize("traces.json")
VARIABLES sample, cursor
trace == Inputs[sample]
Elements(s) == {s[i] : i \in DOMAIN s}
TraceStart ==
    /\ sample \in DOMAIN Inputs /\ cursor = 1
    /\ trace.capacity \in 1..4 /\ Elements(trace.shared) \in Trees /\ Elements(trace.urgent) \subseteq Streams
    /\ Start(trace.capacity, Elements(trace.shared), Elements(trace.urgent))
Apply(op, w) ==
    CASE op = "wake" -> Wake(w)
      [] op = "poll" -> Poll(w)
      [] op = "ok" -> Complete(w)
      [] op = "hire" -> Hire
      [] op = "stop" -> Stop
      [] OTHER -> Disrupt(op)
TraceNext ==
    IF cursor = Len(trace.steps) THEN UNCHANGED <<state, sample, cursor>>
    ELSE LET event == trace.steps[cursor+1]
         IN /\ UNCHANGED sample /\ cursor' = cursor+1
            /\ Assert(ENABLED Apply(event.op, event.w),
                      ToString(<<trace.name, cursor+1, event.op, event.w, "disabled">>))
            /\ Apply(event.op, event.w)

Names == <<"x","y","p","c","r">>
Ordered(pool) == SelectSeq(Names, LAMBDA w : w \in pool)
Snapshot ==
    [line |-> line, turns |-> Ordered(turns), used |-> Ordered(used),
     held |-> Ordered(held), done |-> Ordered(done), owed |-> owed,
     revoked |-> revoked, failed |-> Failed, hired |-> incident = "hired",
     parent |-> IF incident = "replace" THEN "replacement" ELSE "pair"]
Matches ==
    LET step == trace.steps[cursor]
        actual == step.view
    IN Assert(Snapshot = actual,
        ToString(<<trace.name, cursor, step.op, step.w,
          [k \in {f \in DOMAIN Snapshot : Snapshot[f] # actual[f]} |->
            [model |-> Snapshot[k], runtime |-> actual[k]] ]>>))
=============================================================================
