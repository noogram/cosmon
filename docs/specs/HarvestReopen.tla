---------------------------- MODULE HarvestReopen ----------------------------
\* A completed molecule reopened by a whisper (issue #266, point 1).
\*
\* One molecule, one worker, one harvester (a train, `cs done`, or anything
\* that reads `cs peek --phase harvestable`). The molecule's status stays
\* `Completed` while its worker answers a whisper (ADR-038: a whisper is not
\* a transition), so status alone cannot tell the harvester that the branch
\* is about to move.
\*
\* Variables:
\*   completed  status == Completed
\*   head       the tip of feat/<id>, as a commit counter
\*   recorded   the head stamped by the last completion (`cs complete`
\*              stamps it, and a second `cs complete` re-stamps it)
\*   active     the worker pane reads as working
\*   pinned     the head a harvester has pinned, or NoPin
\*
\* NoStaleHarvest: a pinned head is the branch's current head and the head
\* the last completion vouched for. The 2026-12-02 incident breaks it: the
\* train pinned the pre-fix head while the worker was still correcting, and
\* the fix commit landed after the pin.
\*
\* With Guarded = FALSE, Harvestable is status alone (the code before the
\* fix) and TLC finds that trace. With Guarded = TRUE, Harvestable also
\* requires head = recorded and an idle worker, and the invariant holds.
\* Complete stays enabled after a correction, so the guarded model can
\* always harvest again: it does not pass by never harvesting.

EXTENDS Naturals

CONSTANTS
    MaxHead,   \* bound on commits, for a finite state space
    Guarded    \* TRUE: the harvest-queue guard of the fix is on

NoPin == MaxHead + 1

VARIABLES completed, head, recorded, active, pinned

vars == <<completed, head, recorded, active, pinned>>

TypeOK ==
    /\ completed \in BOOLEAN
    /\ head \in 0..MaxHead
    /\ recorded \in 0..MaxHead
    /\ active \in BOOLEAN
    /\ pinned \in 0..MaxHead \cup {NoPin}

Init ==
    /\ completed = FALSE
    /\ head = 0
    /\ recorded = 0
    /\ active = TRUE
    /\ pinned = NoPin

\* What `cs peek --phase harvestable` and `cs status` list.
Harvestable ==
    /\ completed
    /\ Guarded => (head = recorded /\ ~active)

\* The worker commits on feat/<id>.
Commit ==
    /\ active
    /\ head < MaxHead
    /\ head' = head + 1
    /\ UNCHANGED <<completed, recorded, active, pinned>>

\* `cs complete` (worker or operator): stamps the head, the worker stops.
Complete ==
    /\ pinned = NoPin
    /\ completed' = TRUE
    /\ recorded' = head
    /\ active' = FALSE
    /\ UNCHANGED <<head, pinned>>

\* `cs whisper` to a completed molecule: the worker resumes, status unchanged.
Reopen ==
    /\ completed
    /\ ~active
    /\ pinned = NoPin
    /\ active' = TRUE
    /\ UNCHANGED <<completed, head, recorded, pinned>>

\* The worker ends its turn without a second `cs complete`.
Stop ==
    /\ completed
    /\ active
    /\ active' = FALSE
    /\ UNCHANGED <<completed, head, recorded, pinned>>

\* A harvester pins the current head of a molecule it reads as harvestable.
Harvest ==
    /\ pinned = NoPin
    /\ Harvestable
    /\ pinned' = head
    /\ UNCHANGED <<completed, head, recorded, active>>

\* The batch gate fails: the pin is released, the pilot may whisper.
Release ==
    /\ pinned # NoPin
    /\ pinned' = NoPin
    /\ UNCHANGED <<completed, head, recorded, active>>

Next == Commit \/ Complete \/ Reopen \/ Stop \/ Harvest \/ Release

Spec == Init /\ [][Next]_vars

NoStaleHarvest ==
    pinned # NoPin => (pinned = head /\ pinned = recorded)

=============================================================================
