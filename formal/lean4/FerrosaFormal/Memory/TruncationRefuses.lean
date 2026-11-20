/-!
# X-12 — An authorization decision refuses a truncated evaluation

Sources:
* `specs/knowledge-assist/adr-011-tag-based-subgraph-authorization.md` D11.6 (a truncated
  authorization evaluation refuses; safety must not rest on how a rule is written);
* `specs/formal-candidates/answers.md` Q-DLOG-01 / Q-CONTRA-08 / Q-IFLOW-06 (truncation
  refuses every decision; a non-decision query may return partial results only when labelled
  incomplete; shares refuse), Q-CONTRA-02 (the engine has stratified negation), P-1 (no result
  caps are assumed: the only bound here is the evaluator's round budget).

The program is a list of strata.  A stratum's rules read the settled lower strata
*arbitrarily* — negation included, so no monotonicity is assumed there — and read the facts
accumulated in its own stratum positively (`Stratum.mono`).  That is all stratification
guarantees, and it is all the theorems use: they hold for every rule shape, not for the shape
`denied`/`visible` happens to have (D11.6).

* `perfect` — the perfect model: each stratum's least fixpoint over the one below it.
* `evaluate` — the evaluator: rounds per stratum from one shared budget, a round that adds
  nothing is how it learns a stratum settled, and budget exhaustion stops it with
  `Completeness.truncated` (the engine's `evaluate_checked`).

Headline theorems:

* `settled_is_perfect` — a `settled` result *is* the perfect model (Theorem 1);
* `truncated_refuses` — a non-`settled` result makes *every* decision `refuse` (Theorem 2);
* `allow_iff` — on a settled result a decision allows exactly when its query holds in the
  perfect model, for every query, monotone or not;
* `truncated_is_a_sound_prefix` — a truncated result never contains a fact the perfect model
  lacks, so a *labelled* partial answer is honest (Q-DLOG-01);
* `budget_suffices` — a budget of `Σ (kᵢ + 1)` settles a program whose strata reach their
  fixpoints in `kᵢ` rounds: the `+ 1` per stratum is the round that observes settling (the
  reason `sharing.rs`'s `rules.len() + 2` was too tight);
* `truncated_denied_widens` — the counterexample: a `denied` closure cut off after one round,
  read by the D11.1 rule `grant ∧ ¬ denied`, allows a node the perfect model denies.  The
  monotone prefix property does not protect a query that negates, so the guard is necessary as
  well as present.
-/
namespace FerrosaFormal.Memory.Truncation

open Classical

universe u

/-! ## Facts and least fixpoints -/

/-- A set of ground facts. -/
abbrev Facts (α : Type u) := α → Prop

variable {α : Type u}

/-- Inclusion of fact sets. -/
def Sub (A B : Facts α) : Prop := ∀ x, A x → B x

theorem Sub.refl (A : Facts α) : Sub A A := fun _ h => h

theorem Sub.trans {A B C : Facts α} (h1 : Sub A B) (h2 : Sub B C) : Sub A C :=
  fun x hx => h2 x (h1 x hx)

theorem Sub.antisymm {A B : Facts α} (h1 : Sub A B) (h2 : Sub B A) : A = B :=
  funext fun x => propext ⟨h1 x, h2 x⟩

/-- Least fixpoint (Knaster–Tarski): the meet of every pre-fixpoint. -/
def lfp (h : Facts α → Facts α) : Facts α := fun x => ∀ S, Sub (h S) S → S x

def Mono (h : Facts α → Facts α) : Prop := ∀ A B, Sub A B → Sub (h A) (h B)

theorem lfp_le {h : Facts α → Facts α} {S : Facts α} (hS : Sub (h S) S) : Sub (lfp h) S :=
  fun _ hx => hx S hS

theorem lfp_prefix {h : Facts α → Facts α} (hm : Mono h) : Sub (h (lfp h)) (lfp h) :=
  fun x hx _ hS => hS x (hm _ _ (lfp_le hS) x hx)

/-! ## Strata and the perfect model -/

/-- One stratum.  `rules lower cur` is what one round derives from the settled lower strata
    `lower` (read any way, negation included) and the facts accumulated so far `cur` (read
    positively). -/
structure Stratum (α : Type u) where
  rules : Facts α → Facts α → Facts α
  mono : ∀ L A B, Sub A B → Sub (rules L A) (rules L B)

/-- One round: keep what is there, keep the lower strata, add what the rules derive. -/
def round (L : Facts α) (s : Stratum α) (C : Facts α) : Facts α :=
  fun x => C x ∨ L x ∨ s.rules L C x

theorem round_mono (L : Facts α) (s : Stratum α) : Mono (round L s) := by
  intro A B hAB x hx
  rcases hx with h | h | h
  · exact .inl (hAB x h)
  · exact .inr (.inl h)
  · exact .inr (.inr (s.mono L A B hAB x h))

theorem sub_round (L : Facts α) (s : Stratum α) (C : Facts α) : Sub C (round L s C) :=
  fun _ h => .inl h

/-- The stratum's model over `L`: the least fixpoint of its round. -/
def stratumModel (L : Facts α) (s : Stratum α) : Facts α := lfp (round L s)

theorem stratumModel_prefix (L : Facts α) (s : Stratum α) :
    Sub (round L s (stratumModel L s)) (stratumModel L s) :=
  lfp_prefix (round_mono L s)

theorem lower_sub_model (L : Facts α) (s : Stratum α) : Sub L (stratumModel L s) :=
  fun x hx => stratumModel_prefix L s x (.inr (.inl hx))

/-- The perfect model: stratum by stratum, each over the one below. -/
def perfect : List (Stratum α) → Facts α → Facts α
  | [], L => L
  | s :: ss, L => perfect ss (stratumModel L s)

theorem lower_sub_perfect : ∀ (ss : List (Stratum α)) (L : Facts α), Sub L (perfect ss L)
  | [], _ => Sub.refl _
  | s :: ss, L => (lower_sub_model L s).trans (lower_sub_perfect ss _)

/-! ## The evaluator -/

inductive Completeness where
  | settled
  | truncated
  deriving DecidableEq, Repr

/-- Run one stratum from `C` on `fuel` rounds.  Returns the facts, the fuel left, and whether
    the stratum was *seen* to settle.  Observing that a round added nothing costs a round. -/
noncomputable def runStratum (L : Facts α) (s : Stratum α) : Nat → Facts α → Facts α × Nat × Bool
  | 0, C => (C, 0, false)
  | fuel + 1, C =>
      if Sub (round L s C) C then (C, fuel, true) else runStratum L s fuel (round L s C)

/-- Evaluate every stratum from one shared budget, stopping at the first that does not settle
    (D11.6: "breaks out of the stratum loop on budget exhaustion"). -/
noncomputable def evaluate : List (Stratum α) → Nat → Facts α → Facts α × Completeness
  | [], _, L => (L, .settled)
  | s :: ss, fuel, L =>
      match runStratum L s fuel L with
      | (C, rest, true) => evaluate ss rest C
      | (C, _, false) => (C, .truncated)

/-! ## Theorem 1: a settled result is the perfect model -/

/-- Rounds never leave the stratum model; a stratum seen to settle has reached it. -/
theorem runStratum_spec (L : Facts α) (s : Stratum α) :
    ∀ (fuel : Nat) (C : Facts α), Sub C (stratumModel L s) →
      Sub (runStratum L s fuel C).1 (stratumModel L s) ∧
      ((runStratum L s fuel C).2.2 = true → (runStratum L s fuel C).1 = stratumModel L s)
  | 0, C, hC => ⟨hC, fun h => by simp [runStratum] at h⟩
  | fuel + 1, C, hC => by
      unfold runStratum
      by_cases hfix : Sub (round L s C) C
      · simp only [hfix, ↓reduceIte]
        exact ⟨hC, fun _ => Sub.antisymm hC (lfp_le hfix)⟩
      · simp only [hfix, ↓reduceIte]
        exact runStratum_spec L s fuel _
          ((round_mono L s _ _ hC).trans (stratumModel_prefix L s))

/-- **Theorem 1.**  A `settled` evaluation equals the perfect model. -/
theorem settled_is_perfect :
    ∀ (ss : List (Stratum α)) (fuel : Nat) (L : Facts α) (F : Facts α),
      evaluate ss fuel L = (F, .settled) → F = perfect ss L
  | [], _, L, F, h => by simp [evaluate] at h; simp [perfect, h]
  | s :: ss, fuel, L, F, h => by
      have hspec := runStratum_spec L s fuel L (lower_sub_model L s)
      unfold evaluate at h
      revert hspec h
      rcases runStratum L s fuel L with ⟨C, rest, _ | _⟩
      · intro _ h; simp at h
      · intro hspec h
        have hC : C = stratumModel L s := hspec.2 rfl
        subst hC
        exact settled_is_perfect ss rest _ F h

/-- **A truncated result is a sound prefix.**  Whatever the evaluator returns, settled or not,
    contains no fact outside the perfect model.  This is what makes a labelled partial answer
    honest — and it is *not* enough for a decision, see `truncated_denied_widens`. -/
theorem truncated_is_a_sound_prefix :
    ∀ (ss : List (Stratum α)) (fuel : Nat) (L : Facts α),
      Sub (evaluate ss fuel L).1 (perfect ss L)
  | [], _, L => by simp [evaluate, perfect]; exact Sub.refl _
  | s :: ss, fuel, L => by
      have hspec := runStratum_spec L s fuel L (lower_sub_model L s)
      unfold evaluate
      revert hspec
      rcases runStratum L s fuel L with ⟨C, rest, _ | _⟩
      · intro hspec
        exact hspec.1.trans (lower_sub_perfect ss _)
      · intro hspec
        have hC : C = stratumModel L s := hspec.2 rfl
        subst hC
        exact truncated_is_a_sound_prefix ss rest _

/-! ## Theorem 2: decisions refuse anything not settled -/

inductive Decision where
  | allow
  | refuse
  deriving DecidableEq, Repr

/-- A decision over an evaluation (tag access, a share, a capability check).  `q` is any
    question about the facts — positive or negative.  Only a settled result is consulted. -/
noncomputable def authorize (q : Facts α → Prop) (r : Facts α × Completeness) : Decision :=
  match r.2 with
  | .settled => if q r.1 then .allow else .refuse
  | .truncated => .refuse

/-- **Theorem 2.**  A result that is not `settled` makes every decision refuse. -/
theorem truncated_refuses (q : Facts α → Prop) (r : Facts α × Completeness)
    (h : r.2 ≠ .settled) : authorize q r = .refuse := by
  unfold authorize
  cases hc : r.2 with
  | settled => exact absurd hc h
  | truncated => rfl

/-- On the evaluator, a decision allows exactly when the evaluation settled and the question
    holds in the perfect model. -/
theorem allow_iff (q : Facts α → Prop) (ss : List (Stratum α)) (fuel : Nat) (L : Facts α) :
    authorize q (evaluate ss fuel L) = .allow ↔
      (evaluate ss fuel L).2 = .settled ∧ q (perfect ss L) := by
  rcases hr : evaluate ss fuel L with ⟨F, _ | _⟩
  · have hF := settled_is_perfect ss fuel L F hr
    subst hF
    by_cases hq : q (perfect ss L) <;> simp [authorize, hq]
  · simp [authorize]

/-- Soundness for every query: an allowed decision is one the perfect model supports. -/
theorem allow_sound (q : Facts α → Prop) (ss : List (Stratum α)) (fuel : Nat) (L : Facts α)
    (h : authorize q (evaluate ss fuel L) = .allow) : q (perfect ss L) :=
  ((allow_iff q ss fuel L).mp h).2

/-! ## Non-decision queries: partial only when labelled (Q-DLOG-01) -/

inductive Answer (α : Type u) where
  | complete (F : Facts α)
  | incomplete (F : Facts α)

def answer (r : Facts α × Completeness) : Answer α :=
  match r.2 with
  | .settled => .complete r.1
  | .truncated => .incomplete r.1

/-- An answer labelled complete is the perfect model. -/
theorem complete_answer_is_perfect (ss : List (Stratum α)) (fuel : Nat) (L F : Facts α)
    (h : answer (evaluate ss fuel L) = .complete F) : F = perfect ss L := by
  rcases hr : evaluate ss fuel L with ⟨F', _ | _⟩ <;> rw [hr] at h <;> simp [answer] at h
  subst h
  exact settled_is_perfect ss fuel L _ hr

/-- An answer labelled incomplete is a prefix of the perfect model. -/
theorem incomplete_answer_is_prefix (ss : List (Stratum α)) (fuel : Nat) (L F : Facts α)
    (h : answer (evaluate ss fuel L) = .incomplete F) : Sub F (perfect ss L) := by
  have hp := truncated_is_a_sound_prefix ss fuel L
  rcases hr : evaluate ss fuel L with ⟨F', _ | _⟩ <;> rw [hr] at h hp <;> simp [answer] at h
  subst h
  exact hp

/-! ## The budget bound -/

/-- `n` rounds from `C`. -/
def iter (f : Facts α → Facts α) : Nat → Facts α → Facts α
  | 0, C => C
  | n + 1, C => iter f n (f C)

/-- After `k` rounds from `C` the stratum has stopped growing. -/
def SettlesWithin (L : Facts α) (s : Stratum α) (k : Nat) (C : Facts α) : Prop :=
  Sub (round L s (iter (round L s) k C)) (iter (round L s) k C)

/-- `k + 1` rounds settle a stratum that stops growing after `k`, leaving the rest. -/
theorem runStratum_settles (L : Facts α) (s : Stratum α) :
    ∀ (k extra : Nat) (C : Facts α), SettlesWithin L s k C →
      (runStratum L s (k + 1 + extra) C).2.2 = true ∧ extra ≤ (runStratum L s (k + 1 + extra) C).2.1
  | 0, extra, C, h => by
      have h' : Sub (round L s C) C := h
      rw [show 0 + 1 + extra = extra + 1 by omega]
      simp [runStratum, h']
  | k + 1, extra, C, h => by
      rw [show k + 1 + 1 + extra = (k + 1 + extra) + 1 by omega]
      unfold runStratum
      by_cases hfix : Sub (round L s C) C
      · simp [hfix]
      · simp only [hfix, ↓reduceIte]
        exact runStratum_settles L s k extra (round L s C) h

/-- A budget that is enough: each stratum, from the model below it, stops growing after some
    `k` rounds, and `k + 1` of the remaining budget is spent on it. -/
def Enough : List (Stratum α) → Facts α → Nat → Prop
  | [], _, _ => True
  | s :: ss, L, fuel =>
      ∃ k, SettlesWithin L s k L ∧ k + 1 ≤ fuel ∧ Enough ss (stratumModel L s) (fuel - (k + 1))

theorem Enough.mono : ∀ (ss : List (Stratum α)) (L : Facts α) (f f' : Nat),
    Enough ss L f → f ≤ f' → Enough ss L f'
  | [], _, _, _, _, _ => trivial
  | _ :: ss, _, f, f', ⟨k, hk, hle, hrest⟩, hff =>
      ⟨k, hk, by omega, Enough.mono ss _ _ _ hrest (by omega)⟩

/-- **The budget suffices.**  With an `Enough` budget the evaluation settles, so the decision is
    taken on the perfect model and the refusal guard costs a legitimate grant nothing. -/
theorem budget_suffices : ∀ (ss : List (Stratum α)) (L : Facts α) (fuel : Nat),
    Enough ss L fuel → (evaluate ss fuel L).2 = .settled
  | [], _, _, _ => rfl
  | s :: ss, L, fuel, ⟨k, hk, hle, hrest⟩ => by
      obtain ⟨extra, rfl⟩ : ∃ extra, fuel = k + 1 + extra := ⟨fuel - (k + 1), by omega⟩
      have hset := runStratum_settles L s k extra L hk
      have hspec := runStratum_spec L s (k + 1 + extra) L (lower_sub_model L s)
      unfold evaluate
      revert hset hspec
      rcases runStratum L s (k + 1 + extra) L with ⟨C, rest, _ | _⟩
      · intro hset; simp at hset
      · intro hset hspec
        have hC : C = stratumModel L s := hspec.2 rfl
        subst hC
        exact budget_suffices ss _ rest
          (Enough.mono ss _ _ _ hrest (by simp at hset; omega))

/-! ## The counterexample: the guard is necessary -/

/-- Ground atoms of a small access program: a grant on node `n`, a deny at the root of a
    containment chain, and `denied n` for nodes down the chain. -/
inductive Atom where
  | grant (n : Nat)
  | denyRoot
  | denied (n : Nat)
  deriving DecidableEq, Repr

/-- `denied` as a recursive closure: the root is denied, and the denial propagates down a
    three-node chain `0 → 1 → 2`, one node per round (D11.5: "denies inherit too"). -/
def denyChain : Stratum Atom where
  rules L C x := (x = .denied 0 ∧ L .denyRoot) ∨ ∃ n, n < 2 ∧ x = .denied (n + 1) ∧ C (.denied n)
  mono := by
    intro L A B hAB x hx
    rcases hx with h | ⟨n, hn, hx, hc⟩
    · exact .inl h
    · exact .inr ⟨n, hn, hx, hAB _ hc⟩

/-- The EDB: node 2 is granted and the root is denied. -/
def edb : Facts Atom := fun x => x = .grant 2 ∨ x = .denyRoot

/-- D11.1's `visible(X) :- grant(X), not denied(X)`, read over the returned facts. -/
def visibleQ (n : Nat) (F : Facts Atom) : Prop := F (.grant n) ∧ ¬ F (.denied n)

theorem denyChain_not_settled_at_edb : ¬ Sub (round edb denyChain edb) edb := by
  intro h
  have := h (.denied 0) (.inr (.inr (.inl ⟨rfl, .inr rfl⟩)))
  simp [edb] at this

/-- With a one-round budget the deny closure is cut off after one round. -/
theorem truncated_run : evaluate [denyChain] 1 edb = (round edb denyChain edb, .truncated) := by
  simp only [evaluate, runStratum, denyChain_not_settled_at_edb, ↓reduceIte]

/-- The perfect model denies node 2. -/
theorem perfect_denies_two : perfect [denyChain] edb (.denied 2) := by
  show stratumModel edb denyChain (.denied 2)
  have pre := stratumModel_prefix edb denyChain
  have d0 : stratumModel edb denyChain (.denied 0) := pre _ (.inr (.inr (.inl ⟨rfl, .inr rfl⟩)))
  have d1 : stratumModel edb denyChain (.denied 1) := pre _ (.inr (.inr (.inr ⟨0, by decide, rfl, d0⟩)))
  exact pre _ (.inr (.inr (.inr ⟨1, by decide, rfl, d1⟩)))

/-- **The counterexample.**  Read without the guard, the truncated facts say node 2 is
    visible; the perfect model says it is denied.  A truncated `denied` prefix widens
    `visible`. -/
theorem truncated_denied_widens :
    visibleQ 2 (evaluate [denyChain] 1 edb).1 ∧ ¬ visibleQ 2 (perfect [denyChain] edb) := by
  rw [truncated_run]
  refine ⟨⟨.inr (.inl (.inl rfl)), ?_⟩, fun ⟨_, h⟩ => h perfect_denies_two⟩
  intro h
  rcases h with h | h | ⟨⟨h, _⟩ | ⟨n, hn, hx, hc⟩⟩
  · simp [edb] at h
  · simp [edb] at h
  · cases h
  · cases hx
    simp [edb] at hc

/-- The guard bites: the same evaluation is refused. -/
theorem guarded_decision_refuses : authorize (visibleQ 2) (evaluate [denyChain] 1 edb) = .refuse :=
  truncated_refuses _ _ (by rw [truncated_run]; decide)

/-- Non-vacuity of Theorem 1 and 2: with no deny at the root, the stratum settles in its first
    round and the grant on node 2 is allowed. -/
def edbNoDeny : Facts Atom := fun x => x = .grant 2

theorem settles_without_deny : Sub (round edbNoDeny denyChain edbNoDeny) edbNoDeny := by
  intro x hx
  rcases hx with h | h | ⟨⟨_, h⟩ | ⟨_, _, _, h⟩⟩
  · exact h
  · exact h
  · simp [edbNoDeny] at h
  · simp [edbNoDeny] at h

theorem settled_allows :
    authorize (visibleQ 2) (evaluate [denyChain] 1 edbNoDeny) = .allow := by
  have hsettled : evaluate [denyChain] 1 edbNoDeny = (edbNoDeny, .settled) := by
    simp only [evaluate, runStratum, settles_without_deny, ↓reduceIte]
  have hq : visibleQ 2 edbNoDeny := ⟨rfl, by simp [edbNoDeny]⟩
  rw [hsettled]
  simp [authorize, hq]

end FerrosaFormal.Memory.Truncation
