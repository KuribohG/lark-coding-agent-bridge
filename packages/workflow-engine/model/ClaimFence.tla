----------------------------- MODULE ClaimFence ----------------------------
EXTENDS Naturals
CONSTANT Policy

\* Safety projection for one job. Remember a reply from any one grant for
\* arbitrarily long. All other fresh keys are equivalent with respect to it.
Workers == {1, 2}
Keys == {1, 2}
VARIABLES owner, stopping, key, savedOwner, savedKey, retired, done
vars == <<owner, stopping, key, savedOwner, savedKey, retired, done>>

Init ==
    /\ owner = 0 /\ stopping = 0 /\ key = 0
    /\ savedOwner = 0 /\ savedKey = 0 /\ retired = FALSE /\ done = FALSE

Claim ==
    /\ ~done /\ owner = 0
    /\ stopping = 0 \/ Policy = "EarlyReuse"
    /\ owner' \in Workers
    /\ key' \in (IF Policy = "RecycleKey" THEN Keys ELSE Keys \ {savedKey})
    /\ UNCHANGED <<stopping, savedOwner, savedKey, retired, done>>

Remember ==
    /\ owner # 0 /\ savedOwner = 0
    /\ savedOwner' = owner /\ savedKey' = key
    /\ UNCHANGED <<owner, stopping, key, retired, done>>

\* Revoke authority immediately. Keep the resource until the writer stops.
Revoke ==
    /\ owner # 0 /\ stopping = 0
    /\ stopping' = owner /\ owner' = 0 /\ key' = 0
    /\ retired' = (savedOwner # 0)
    /\ UNCHANGED <<savedOwner, savedKey, done>>

Stopped ==
    /\ stopping # 0 /\ stopping' = 0
    /\ UNCHANGED <<owner, key, savedOwner, savedKey, retired, done>>

\* Only the watched reply matters. Rejected replies are stuttering steps.
\* The decision cannot inspect the history variable retired.
ApplyReply ==
    /\ owner # 0 /\ owner = savedOwner /\ key = savedKey
    /\ done' = TRUE /\ owner' = 0 /\ key' = 0
    /\ UNCHANGED <<stopping, savedOwner, savedKey, retired>>

Next == Claim \/ Remember \/ Revoke \/ Stopped \/ ApplyReply \/ (done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars
NoOverlap == stopping = 0 \/ owner = 0
NoStaleCommit == ~(done /\ retired)
=============================================================================
