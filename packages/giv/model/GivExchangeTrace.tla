---------------------------- MODULE GivExchangeTrace -------------------------
EXTENDS GivExchange, Json, TLC, Sequences

\* Runtime supplies only operation boundaries and durable filesystem snapshots.
\* TLA composes the hidden Observe/Fence steps and computes the post-state.
Inputs == JsonDeserialize("traces.json")
VARIABLES sample, cursor, observed

TraceVars == <<vars, sample, cursor, observed>>
trace == Inputs[sample].steps

TraceStart ==
    /\ Init
    /\ sample \in DOMAIN Inputs
    /\ cursor = 1
    /\ observed = FALSE

Hidden(action) ==
    /\ action
    /\ observed' = FALSE
    /\ UNCHANGED <<sample, cursor>>

Commit(action) ==
    /\ action
    /\ cursor' = cursor + 1
    /\ observed' = TRUE
    /\ UNCHANGED sample

FirstReady ==
    IF phase = "running" /\ ~journal /\ plan = "none"
    THEN Hidden(WriteJournal)
    ELSE IF phase = "running" /\ journal /\ plan = "none"
    THEN Hidden(Observe)
    ELSE IF phase = "running" /\ journal /\ plan = "from"
    THEN Commit(Fence)
    ELSE FALSE

NextReady ==
    IF phase = "ready" /\ plan \in {"from", "to", "kept"}
    THEN Hidden(Move)
    ELSE IF phase = "running" /\ journal /\ plan = "none"
    THEN Hidden(Observe)
    ELSE IF phase = "running" /\ plan \in {"to", "kept", "finish"}
    THEN Commit(Fence)
    ELSE FALSE

Replan ==
    IF phase = "running" /\ journal /\ plan = "none"
    THEN Hidden(Observe)
    ELSE IF phase = "running" /\ plan \in {"from", "to", "kept", "finish"}
    THEN Commit(Fence)
    ELSE FALSE

ApplyInput(op) ==
    CASE op = "first_ready" -> FirstReady
      [] op = "next_ready"  -> NextReady
      [] op = "replan"      -> Replan
      [] op = "crash"       -> Commit(Crash)
      [] op = "restart"     -> Commit(Restart)
      [] op = "finish"      -> Commit(Finish)
      [] OTHER              -> Assert(FALSE, "unknown exchange trace op")

TraceNext ==
    IF cursor > Len(trace)
    THEN UNCHANGED TraceVars
    ELSE ApplyInput(trace[cursor].op)

Snapshot ==
    [visible |-> visible,
     durable |-> durable,
     journal |-> journal,
     phase |-> phase,
     plan |-> plan]

TraceMatches ==
    ~observed \/
        Assert(
            Snapshot = trace[cursor - 1].view,
            ToString(<<
                Inputs[sample].name,
                cursor - 1,
                trace[cursor - 1].op,
                Snapshot,
                trace[cursor - 1].view
            >>)
        )

TraceSpec == TraceStart /\ [][TraceNext]_TraceVars

=============================================================================
