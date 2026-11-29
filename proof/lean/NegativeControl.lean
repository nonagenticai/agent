/-! # NegativeControl — the non-vacuity check

`lean4-prover` must REFUSE this file. A `valid: true` answer here means the check
accepts anything, and the whole proof run fails. `decide` cannot close `2 = 3`.
-/

theorem agent_negative_control : (2 : Nat) = 3 := by decide
