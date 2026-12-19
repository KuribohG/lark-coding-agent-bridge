------------------------- MODULE SwarmMembership -------------------------
EXTENDS Naturals, Sequences

\* Only two durable histories. IDs 1..Seats form the initial team.
\* hires[i] names the predecessor of fresh incarnation Seats + i.
CONSTANT Seats
VARIABLES events, hires
membership == <<events, hires>>
InitialTeam == 1..Seats
Admitted == 1..(Seats + Len(hires))
Failed == {events[i].agent : i \in DOMAIN events}
Replaced == {hires[i] : i \in DOMAIN hires}
Team == Admitted \ Failed
NeedsStaff == Team = {}
Tickets == Failed \ Replaced
Revision == Len(events) + Len(hires)
FreshID == Seats + Len(hires) + 1

\* The flag describes this commit, even if a replacement joins later.
FailureEvent(w, job) == [agent |-> w, job |-> job, needsStaff |-> Team = {w}]
=============================================================================
