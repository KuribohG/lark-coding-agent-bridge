----------------------------- MODULE LeaseCases ----------------------------
EXTENDS LeaseProtocol
VARIABLE n
trace == <<state, n>>

\* Isolate starvation during worker turnover. Worker 1 stays on the
\* queue. Worker 2 comes and goes. Neither can ever finish either job.
RotationStep ==
    /\ ProtocolStep /\ UNCHANGED n
    /\ online' /\ roster'[1] = 1 /\ requested' = {} /\ ~stable'
    /\ archive' = EmptyReceipt /\ ~saved' /\ lost' = {}
Turnover ==
    /\ Begin /\ n = 0 /\ roster = <<1, 1>> /\ credits = Limit
    /\ [][RotationStep]_trace

\* A reachability check, separate from the universal properties. Follow
\* real transitions and require a complete handoff after a live crash.
JourneyStep ==
    /\ n < 15
    /\ ProtocolStep
    /\ CASE n = 0  -> owner'[1] = 1
         [] n = 1  -> 1 \in live'
         [] n = 2  -> saved'
         [] n = 3  -> ~online' /\ 1 \in live'
         [] n = 4  -> online'
         [] n = 5  -> 1 \in quiet'
         [] n = 6  -> archive'.worker = 1 /\ 1 \in pending'
         [] n = 7  -> wire' = archive
         [] n = 8  -> credits' = 1
         [] n = 9  -> owner'[1] = 2 /\ grant'.progress /\ credits' = 0
         [] n = 10 -> 1 \in lost'
         [] n = 11 -> 1 \in live' /\ credits' = 0
         [] n = 12 -> wire' = EmptyReceipt /\ 1 \in live'
         [] n = 13 -> 1 \in succeeded'
         [] n = 14 -> 1 \in done'
    /\ n' = n + 1
Journey ==
    /\ Begin /\ n = 0 /\ roster = <<1, 1>> /\ credits = 1
    /\ [][JourneyStep]_trace
Unreached == n < 15
=============================================================================
