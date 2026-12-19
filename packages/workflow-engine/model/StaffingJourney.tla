------------------------- MODULE StaffingJourney -------------------------
EXTENDS AgentStaffing

\* Follow the same job across two failures, starting with a crash
\* between the first request and its fulfillment.
VARIABLE stage
Observe ==
    /\ SwarmStep
    /\ stage' =
        CASE stage = 0 /\ NeedsStaff /\ Tickets = {1} /\ q.running[1] = 1 /\ ~online' -> 1
          [] stage = 1 /\ hires' = <<1>> /\ ~NeedsStaff'
                      /\ events'[1].needsStaff /\ q'.running[1] = 1 -> 2
          [] stage = 2 /\ Team = {2} /\ Notified /\ Delivered(3) -> 3
          [] stage = 3 /\ q.running[2] = 1 /\ late' # late /\ reports'[2] = 0 -> 4
          [] stage = 4 /\ 2 \in Tickets' \ Tickets /\ q.running[2] = 1 -> 5
          [] stage = 5 /\ q.running[3] = 1 /\ 1 \in q'.done -> 6
          [] OTHER -> stage
Journey == SwarmStart /\ stage = 0 /\ [][Observe]_<<swarm, stage>>
NoJourney == stage < 6
=============================================================================
