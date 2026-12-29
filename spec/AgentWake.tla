------------------------------ MODULE AgentWake -----------------------------
(*
One enabled account, one virtual model. Each observation consumes a sample
of ready capacity, client demand and the effective warm floor. One sample
represents an interval, not a wall-clock duration. Two consecutive eligible
samples mature a timer. The environment can change between any two steps.

Arrival represents any accepted client or operator event after cooldown.
The model starts at the boundary of reliable delivery to the manager. It
checks wake scheduling, not the model's choices or the SSE transport.
*)
EXTENDS Naturals, FiniteSets

CONSTANTS NoPolling, KeepBusyEvents, EdgesOnly, TrackEachSpare
Replicas == 1..3
Reasons == {"request", "operator", "minimum", "surplus", "idle", "sustained"}

VARIABLES ages, pressure, previousReady, deficit, pending, running, owed, unsolicited
vars == <<ages, pressure, previousReady, deficit, pending, running, owed, unsolicited>>

Init ==
    /\ ages = [i \in Replicas |-> 0]
    /\ previousReady = 0
    /\ pressure = 0
    /\ deficit = 0
    /\ pending = {}
    /\ running = FALSE
    /\ owed = {}
    /\ unsolicited = FALSE

Advance(age, needed) == IF ~needed THEN 0 ELSE IF age = 0 THEN 1 ELSE 2
Mature(a) == {i \in 2..3 : a[i] = 2}
Signal(condition, reason) == IF condition THEN {reason} ELSE {}

(* owed is the reference set of unserved edges. Repeated notifications of
   the same kind may share a single briefing, even during a running turn. *)
Notify(events, expected) ==
    /\ pending' = IF running /\ ~KeepBusyEvents THEN pending
                  ELSE pending \cup events
    /\ owed' = owed \cup expected
    /\ UNCHANGED <<running, unsolicited>>

Observe(ready, load, floor, queued) ==
    LET next == [i \in Replicas |->
          Advance(ages[i], ~queued /\ i <= ready /\ i > floor /\ i > load
                            /\ (i > 1 \/ ready = 1))]
        short == IF floor > ready THEN floor - ready ELSE 0
        high == Advance(IF previousReady = ready THEN pressure ELSE 0,
                        ready > 0 /\ ready < 3 /\ ready >= floor
                        /\ load > ready)
        fresh == Mature(next) \ Mature(ages)
        increase == Cardinality(Mature(next)) > Cardinality(Mature(ages))
        edges == Signal(short > deficit, "minimum")
                 \cup Signal(next[1] = 2 /\ ages[1] < 2, "idle")
                 \cup Signal(high = 2 /\ pressure < 2, "sustained")
        expected == edges \cup Signal(fresh # {}, "surplus")
        rising == edges \cup Signal(IF TrackEachSpare THEN fresh # {} ELSE increase, "surplus")
        levels == Signal(short > 0, "minimum")
                  \cup Signal(Mature(next) # {}, "surplus")
                  \cup Signal(next[1] = 2, "idle")
                  \cup Signal(high = 2, "sustained")
    IN /\ ages' = next
       /\ deficit' = short
       /\ pressure' = high
       /\ previousReady' = ready
       /\ Notify(IF EdgesOnly THEN rising ELSE levels, expected)

Arrival(reason) ==
    /\ Notify({reason}, {reason})
    /\ UNCHANGED <<ages, pressure, previousReady, deficit>>

Start ==
    /\ ~running
    /\ ~NoPolling \/ pending # {}
    /\ running' = TRUE
    /\ unsolicited' = (owed = {})
    /\ pending' = {}
    /\ owed' = {}
    /\ UNCHANGED <<ages, pressure, previousReady, deficit>>

Finish ==
    /\ running
    /\ running' = FALSE
    /\ UNCHANGED <<ages, pressure, previousReady, deficit, pending, owed, unsolicited>>

Next ==
    \/ \E r \in 0..3, d \in 0..3, m \in 0..2, q \in BOOLEAN : Observe(r, d, m, q)
    \/ \E reason \in {"request", "operator"} : Arrival(reason)
    \/ Start
    \/ Finish

Spec == Init /\ [][Next]_vars /\ WF_vars(Start) /\ WF_vars(Finish)

TypeOK == /\ ages \in [Replicas -> 0..2]
          /\ previousReady \in 0..3
          /\ pressure \in 0..2 /\ deficit \in 0..2
          /\ pending \subseteq Reasons /\ owed \subseteq Reasons
          /\ running \in BOOLEAN
NoEmptyTurn == ~unsolicited
NoRepeatedWake == pending \subseteq owed
NoLostWake == owed \subseteq pending
DecisionsServed == (owed # {}) ~> (owed = {})
TurnsFinish == running ~> ~running
=============================================================================
