------------------------- MODULE StaffingJourney -------------------------
EXTENDS AgentStaffing

\* Follow the same job across two failures, starting with a crash
\* between the first request and its fulfillment.
VARIABLE stage
Observe ==
    /\ StaffStep
    /\ stage' =
        CASE stage = 0 /\ tickets = {1} /\ q.running[1] = 1 /\ ~online' -> 1
          [] stage = 1 /\ hires' = <<1>> /\ q'.running[1] = 1 -> 2
          [] stage = 2 /\ Team = {2} /\ Warned /\ Delivered(3) -> 3
          [] stage = 3 /\ q.running[2] = 1 /\ late' # late /\ reports'[2] = 0 -> 4
          [] stage = 4 /\ 2 \in tickets' \ tickets /\ q.running[2] = 1 -> 5
          [] stage = 5 /\ q.running[3] = 1 /\ 1 \in q'.done -> 6
          [] OTHER -> stage
Journey == StaffStart /\ stage = 0 /\ [][Observe]_<<staffState, stage>>
NoJourney == stage < 6
=============================================================================
