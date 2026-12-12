------------------------- MODULE DerivedLifecycle ---------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxSessions,    \* Number of sessions (1..MaxSessions)
    MaxFilters,     \* Number of distinct filter states per session
    MaxChanges      \* Bound on user session/filter changes for quiescence check

VARIABLES
    session_id,     \* Active session generation (1..MaxSessions)
    filter_id,      \* Active spatial filter state (1..MaxFilters)
    changes,        \* Total session/filter changes performed so far
    key,            \* Derived.key: <<0, 0>> represents None
    inflight,       \* Derived.inflight: <<0, 0>> represents None
    value,          \* Derived.value: <<0, 0>> represents None, else <<s, f>>
    tasks           \* Set of in-flight background tasks: << <<s, f>>, outcome >>

vars == <<session_id, filter_id, changes, key, inflight, value, tasks>>

NONE == <<0, 0>>
Keys == (1..MaxSessions) \X (1..MaxFilters)
Outcomes == {"some", "none"}

CurrentKey == <<session_id, filter_id>>

TypeOK ==
    /\ session_id \in 1..MaxSessions
    /\ filter_id \in 1..MaxFilters
    /\ changes \in 0..MaxChanges
    /\ key \in {NONE} \cup Keys
    /\ inflight \in {NONE} \cup Keys
    /\ value \in {NONE} \cup Keys
    /\ tasks \subseteq (Keys \X Outcomes)

Init ==
    /\ session_id = 1
    /\ filter_id = 1
    /\ changes = 0
    /\ key = NONE
    /\ inflight = NONE
    /\ value = NONE
    /\ tasks = {}

\* User switches to a new session: increments session_generation, resets filter
\* and Derived state. Old background tasks remain in `tasks` and may land later.
SwitchSession ==
    /\ session_id < MaxSessions
    /\ changes < MaxChanges
    /\ session_id' = session_id + 1
    /\ filter_id' = 1
    /\ changes' = changes + 1
    /\ key' = NONE
    /\ inflight' = NONE
    /\ value' = NONE
    /\ UNCHANGED tasks

\* User edits the spatial filter within the active session.
ChangeFilter(f) ==
    /\ f \in 1..MaxFilters
    /\ f # filter_id
    /\ changes < MaxChanges
    /\ filter_id' = f
    /\ changes' = changes + 1
    /\ UNCHANGED <<session_id, key, inflight, value, tasks>>

\* Derived::request(current_key): spawns background work only if neither current
\* nor already inflight. Outcome is nondeterministically "some" or "none".
Request(outcome) ==
    /\ outcome \in Outcomes
    /\ key # CurrentKey
    /\ inflight # CurrentKey
    /\ inflight' = CurrentKey
    /\ tasks' = tasks \cup {<<CurrentKey, outcome>>}
    /\ UNCHANGED <<session_id, filter_id, changes, key, value>>

\* Background task completes and calls Derived::install(k, value).
\* Updates `key` and clears `value` on "none" so empty filters do not respawn.
CompleteTask(t) ==
    /\ t \in tasks
    /\ LET k == t[1]
           outcome == t[2]
       IN /\ tasks' = tasks \ {t}
          /\ IF inflight = k THEN
                 /\ inflight' = NONE
                 /\ key' = k
                 /\ value' = IF outcome = "some" THEN k ELSE NONE
             ELSE
                 UNCHANGED <<inflight, key, value>>
    /\ UNCHANGED <<session_id, filter_id, changes>>

Idle ==
    /\ key = CurrentKey
    /\ inflight = NONE
    /\ tasks = {}
    /\ UNCHANGED vars

Next ==
    \/ SwitchSession
    \/ \E f \in 1..MaxFilters : ChangeFilter(f)
    \/ \E o \in Outcomes : Request(o)
    \/ \E t \in tasks : CompleteTask(t)
    \/ Idle

Fairness ==
    /\ WF_vars(\E o \in Outcomes : Request(o))
    /\ WF_vars(\E t \in tasks : CompleteTask(t))

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety 1: A task from a previous session can never install its value into
\* the active session (enforced by including session_id in spatial_key).
NoCrossSessionPollution ==
    value # NONE => value[1] = session_id

\* Safety 2: Installed key and inflight key always belong to the active session.
KeysMatchSession ==
    /\ (key # NONE => key[1] = session_id)
    /\ (inflight # NONE => inflight[1] = session_id)

\* Safety 3: Any non-empty installed value matches the installed key (a None
\* result clears stale values rather than leaving an old value behind).
ValueMatchesKey ==
    value # NONE => value = key

\* Safety 4: Once a key is installed (even with value = NONE), Request is not
\* re-enabled for that same key — empty filters never respawn forever.
NoRespawnWhenCurrent ==
    key = CurrentKey => ~\E o \in Outcomes : ENABLED Request(o)

\* Liveness: After UI changes settle, the active key is installed (whether Some
\* or None), nothing remains inflight, and all background tasks drain.
Quiescence ==
    <>(key = CurrentKey /\ inflight = NONE /\ tasks = {})

=============================================================================
