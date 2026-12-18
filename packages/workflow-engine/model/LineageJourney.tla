------------------------ MODULE LineageJourney ------------------------
EXTENDS LineageQueue

\* Witness a cancelled middle claim draining after both replacements.
\* Stable forces its late report to be a success. Only keys 1, 5 and 3 finish.
VARIABLE drained
Observe ==
    /\ Step
    /\ drained' = (drained \/ (stable /\ q.running = 2 /\ q'.running = 0 /\
           2 \in q.cancelled /\ q.successor[2] = 4 /\ q.successor[4] = 5))
Journey == Start /\ drained = FALSE /\ [][Observe]_<<vars, drained>>
Unreached == ~(drained /\ q.done = {1,3,5})
=============================================================================
