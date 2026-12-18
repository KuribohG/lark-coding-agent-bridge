--------------------------- MODULE JournalJourney ---------------------------
EXTENDS GraphJournal

\* Reachability only. Follow the real protocol through two crashes on
\* opposite sides of publication, a re-read and an old duplicate at the end.
VARIABLE milestone
trace == <<vars, milestone>>
Observe ==
    /\ Next
    /\ milestone' =
        CASE milestone = 0 /\ op = 5 /\ phase' = "down" /\ parts' = {"queue"} -> 1
          [] milestone = 1 /\ op = 5 /\ head = 5 /\ ack = 4 /\ phase' = "down" -> 2
          [] milestone = 2 /\ op = 5 /\ phase = "writing" /\ phase' = "reply" -> 3
          [] milestone = 3 /\ ack = Count /\ op = 5 /\ phase' = "reply" -> 4
          [] OTHER -> milestone
Journey == Init /\ milestone = 0 /\ [][Observe]_trace
Unreached == milestone < 4
=============================================================================
