import FerrosaFormal.Memory.TruncationRefuses

/-!
# F-03 / MEM-08 — The stratified-negation perfect model

Sources:
* `specs/implemented/feat-datalog-stratified-negation.md`: §2 (range-restriction safety, a
  load-time rejection naming the variable), §5 (an unstratifiable rule set is a typed error, not
  an empty answer), and the soundness argument ("a negated atom may only reference a lower
  stratum, so during any one stratum's semi-naive fixpoint the negated relation is constant");
  aggregation shares the settling edge with negation (Implementation Notes, "Stratification");
* `specs/formal-candidates/answers.md`: Q-CONTRA-02 (the engine has stratified negation),
  Q-DLOG-01 / Q-CONTRA-08 (truncation refuses decisions; a partial answer is labelled),
  Q-DLOG-04 (MEM-08 is stated over a semantics parameter: WFS may come later), P-1 (no result
  caps: the only bound is the round budget);
* `Memory/TruncationRefuses.lean` (X-12), whose stratified-fixpoint core is the declarative side
  of this model.

The model is a finite Datalog core:

* predicates `P` and constants `C`, both finite (`Enum`), so the Herbrand base is finite;
* rules with positive literals, negated literals and aggregate literals.  An aggregate reads a
  whole relation and is not monotone, so it is stratified exactly like negation;
* `load` decides safety (range restriction and safe negation) and stratifiability, and names the
  first unsafe rule and its unbound variables;
* `evalOp` is the operational evaluator: stratum by stratum, one naive round and then
  semi-naive rounds, from one shared round budget, `settled` or `truncated`.

Headline theorems:

* `stratifiable_iff` — a stratification exists iff there is no recursion through negation or
  aggregation;
* `load_ok_iff` — `load` accepts exactly the safe, stratifiable programs; `run_rejects_unsafe`
  names an unbound variable, `run_rejects_unstratifiable` refuses recursion through negation;
* `semi_naive_step` — under the semi-naive invariant a semi-naive round adds exactly what a
  naive round adds;
* `evalOp_refines` — **X-12 connection**: the operational evaluator is an instance of the
  evaluator X-12 abstracts over.  On the compiled strata it returns the same facts, the same
  remaining budget and the same completeness as `Truncation.evaluate`;
* `run_settled_is_perfect` (Settled = the stratum-by-stratum least fixpoint),
  `run_truncated_is_sound` (Truncated ⊆ the model), `run_settles` (a budget of
  `nStrata * (|head instances| + 1)` always settles: termination from finiteness);
* `perfect_is_model` — the perfect model satisfies every rule, negation and aggregation read
  against the final model: the negated relation really was settled;
* `settled_is_the_semantics` — MEM-08 over the semantics parameter (Q-DLOG-04).
-/
namespace FerrosaFormal.Foundations.Datalog

open FerrosaFormal.Memory

theorem iteT {α : Type} {c : Prop} {_ : Decidable c} {a b : α} (h : c) : (if c then a else b) = a := by
  simp [h]

theorem iteF {α : Type} {c : Prop} {_ : Decidable c} {a b : α} (h : ¬ c) : (if c then a else b) = b := by
  simp [h]

/-! ## Finite universes -/

/-- A finite type, given by a list of every element. -/
class Enum (α : Type) where
  all : List α
  complete : ∀ x, x ∈ all

/-- Point update of a function. -/
def upd {K V : Type} [DecidableEq K] (g : K → V) (k : K) (v : V) : K → V :=
  fun x => if x = k then v else g x

/-- Every function from the keys `ks` to `vals` (default `d` elsewhere), as a list. -/
def funs {K V : Type} [DecidableEq K] (d : V) (vals : List V) : List K → List (K → V)
  | [] => [fun _ => d]
  | k :: ks => (funs d vals ks).flatMap fun g => vals.map (upd g k)

/-- Every function into `vals` is matched, on the keys, by one in the list. -/
theorem funs_complete {K V : Type} [DecidableEq K] (d : V) (vals : List V) (σ : K → V) :
    ∀ ks : List K, (∀ k ∈ ks, σ k ∈ vals) → ∃ g ∈ funs d vals ks, ∀ k ∈ ks, g k = σ k
  | [], _ => ⟨fun _ => d, by simp [funs], by simp⟩
  | k :: ks, h => by
      obtain ⟨g, hg, hag⟩ := funs_complete d vals σ ks (fun k' hk' => h k' (List.mem_cons_of_mem _ hk'))
      refine ⟨upd g k (σ k), ?_, ?_⟩
      · simp only [funs, List.mem_flatMap, List.mem_map]
        exact ⟨g, hg, σ k, h k (by simp), rfl⟩
      · intro k' hk'
        unfold upd
        by_cases hkk : k' = k
        · simp [hkk]
        · rw [iteF hkk]
          exact hag k' ((List.mem_cons.mp hk').resolve_left hkk)

/-- Every listed function takes its values in `vals`, or is the default. -/
theorem funs_vals {K V : Type} [DecidableEq K] (d : V) (vals : List V) :
    ∀ (ks : List K) (g : K → V), g ∈ funs d vals ks → ∀ x, g x ∈ vals ∨ g x = d
  | [], g, hg, x => by simp [funs] at hg; subst hg; exact .inr rfl
  | k :: ks, g, hg, x => by
      simp only [funs, List.mem_flatMap, List.mem_map] at hg
      obtain ⟨g', hg', v, hv, rfl⟩ := hg
      unfold upd
      by_cases hx : x = k
      · rw [iteT hx]; exact .inl hv
      · rw [iteF hx]; exact funs_vals d vals ks g' hg' x

theorem length_filter_mono {α : Type} (p q : α → Bool) :
    ∀ l : List α, (∀ x ∈ l, p x = true → q x = true) → (l.filter p).length ≤ (l.filter q).length
  | [], _ => by simp
  | a :: l, h => by
      have ih := length_filter_mono p q l (fun x hx => h x (List.mem_cons_of_mem _ hx))
      have ha := h a (by simp)
      simp only [List.filter_cons]
      cases hpa : p a <;> cases hqa : q a <;> simp_all <;> omega

theorem length_filter_lt {α : Type} (p q : α → Bool) :
    ∀ l : List α, (∀ x ∈ l, p x = true → q x = true) →
      ∀ x ∈ l, q x = true → p x = false → (l.filter p).length < (l.filter q).length
  | [], _, _, hx, _, _ => by simp at hx
  | a :: l, h, x, hx, hq, hp => by
      have hmono := length_filter_mono p q l (fun y hy => h y (List.mem_cons_of_mem _ hy))
      have ha := h a (by simp)
      simp only [List.filter_cons]
      rcases List.mem_cons.mp hx with rfl | hxl
      · simp [hq, hp]; omega
      · have ih := length_filter_lt p q l (fun y hy => h y (List.mem_cons_of_mem _ hy)) x hxl hq hp
        cases hpa : p a <;> cases hqa : q a <;> simp_all <;> omega

/-! ## Syntax -/

inductive Term (C : Type) where
  | var (v : Nat)
  | const (c : C)

structure Atom (P C : Type) where
  pred : P
  args : List (Term C)

/-- A ground atom: an element of the Herbrand base. -/
structure GAtom (P C : Type) where
  pred : P
  args : List C
  deriving DecidableEq

/-- A body literal.  `agg p groupBy out f` reads the whole relation `p` — as settled by the
    lower strata — and tests it under the group-by values, binding `out`.  It is any function of
    the relation, so it is not monotone; it is stratified exactly like negation. -/
inductive Lit (P C : Type) where
  | pos (a : Atom P C)
  | neg (a : Atom P C)
  | agg (p : P) (groupBy out : List Nat) (f : (List C → Bool) → List C → List C → Bool)

structure Rule (P C : Type) where
  head : Atom P C
  body : List (Lit P C)

variable {P C : Type}

def Term.vars : Term C → List Nat
  | .var v => [v]
  | .const _ => []

def Atom.vars (a : Atom P C) : List Nat := a.args.flatMap Term.vars

def Lit.vars : Lit P C → List Nat
  | .pos a => a.vars
  | .neg a => a.vars
  | .agg _ g o _ => g ++ o

def Rule.vars (r : Rule P C) : List Nat := r.head.vars ++ r.body.flatMap Lit.vars

/-! ## Safety: range restriction and safe negation (§2) -/

/-- Variables a literal binds positively. -/
def Lit.posVars : Lit P C → List Nat
  | .pos a => a.vars
  | _ => []

/-- Variables an aggregate binds as its output. -/
def Lit.aggOut : Lit P C → List Nat
  | .agg _ _ o _ => o
  | _ => []

/-- Variables a literal reads and so needs bound by a positive literal: a negated atom's, an
    aggregate's group-by. -/
def Lit.needs : Lit P C → List Nat
  | .neg a => a.vars
  | .agg _ g _ _ => g
  | _ => []

def Rule.posVars (r : Rule P C) : List Nat := r.body.flatMap Lit.posVars

/-- The unbound variables of a rule: a negated or grouped variable no positive literal binds,
    or a head variable nothing binds. -/
def Rule.unsafeVars (r : Rule P C) : List Nat :=
  (r.body.flatMap Lit.needs).filter (fun v => v ∉ r.posVars) ++
    r.head.vars.filter (fun v => v ∉ r.posVars ++ r.body.flatMap Lit.aggOut)

def SafeRule (r : Rule P C) : Prop := r.unsafeVars = []

instance (r : Rule P C) : Decidable (SafeRule r) := by unfold SafeRule; infer_instance

/-- **Safety is range restriction plus safe negation**, as §2 states it. -/
theorem safe_iff (r : Rule P C) :
    SafeRule r ↔
      (∀ l ∈ r.body, ∀ v ∈ l.needs, v ∈ r.posVars) ∧
      (∀ v ∈ r.head.vars, v ∈ r.posVars ∨ v ∈ r.body.flatMap Lit.aggOut) := by
  simp only [SafeRule, Rule.unsafeVars, List.append_eq_nil_iff, List.filter_eq_nil_iff,
    List.mem_flatMap, List.mem_append, decide_eq_true_eq, Classical.not_not]
  constructor
  · rintro ⟨h1, h2⟩
    exact ⟨fun l hl v hv => h1 v ⟨l, hl, hv⟩, fun v hv => h2 v hv⟩
  · rintro ⟨h1, h2⟩
    exact ⟨fun v ⟨l, hl, hv⟩ => h1 l hl v hv, fun v hv => h2 v hv⟩

/-! ## Declarative semantics (over X-12's `Facts`) -/

def Term.inst (σ : Nat → C) : Term C → C
  | .var v => σ v
  | .const c => c

def Atom.ground (σ : Nat → C) (a : Atom P C) : GAtom P C := ⟨a.pred, a.args.map (Term.inst σ)⟩

theorem Atom.ground_congr {σ σ' : Nat → C} {a : Atom P C} (h : ∀ v ∈ a.vars, σ v = σ' v) :
    a.ground σ = a.ground σ' := by
  unfold Atom.ground
  congr 1
  apply List.map_congr_left
  intro t ht
  cases t with
  | var v => exact h v (List.mem_flatMap.mpr ⟨.var v, ht, by simp [Term.vars]⟩)
  | const c => rfl

abbrev Fs (P C : Type) := Truncation.Facts (GAtom P C)

/-- The relation `p` of an interpretation, as an aggregate reads it. -/
noncomputable def relP (L : Fs P C) (p : P) : List C → Bool :=
  fun args => @decide (L ⟨p, args⟩) (Classical.propDecidable _)

/-- A literal under `σ`: positive literals read the facts so far `I`; negated and aggregate
    literals read the settled lower strata `L`. -/
def LitP (σ : Nat → C) (L I : Fs P C) : Lit P C → Prop
  | .pos a => I (a.ground σ)
  | .neg a => ¬ L (a.ground σ)
  | .agg p g o f => f (relP L p) (g.map σ) (o.map σ) = true

def FiresP (r : Rule P C) (σ : Nat → C) (L I : Fs P C) : Prop := ∀ l ∈ r.body, LitP σ L I l

/-- What a list of rules derives in one round. -/
def rulesP (rs : List (Rule P C)) (L I : Fs P C) : Fs P C :=
  fun x => ∃ r ∈ rs, ∃ σ, FiresP r σ L I ∧ r.head.ground σ = x

theorem litP_mono {σ : Nat → C} {L A B : Fs P C} (h : Truncation.Sub A B) :
    ∀ l, LitP σ L A l → LitP σ L B l
  | .pos _, hl => h _ hl
  | .neg _, hl => hl
  | .agg .., hl => hl

/-- A stratum of rules, as X-12 abstracts it: monotone in the facts of its own stratum. -/
def stratumOf (rs : List (Rule P C)) : Truncation.Stratum (GAtom P C) where
  rules := rulesP rs
  mono := by
    rintro L A B hAB x ⟨r, hr, σ, hf, hx⟩
    exact ⟨r, hr, σ, fun l hl => litP_mono hAB l (hf l hl), hx⟩

theorem litP_congr {σ σ' : Nat → C} {L I : Fs P C} :
    ∀ l : Lit P C, (∀ v ∈ l.vars, σ v = σ' v) → (LitP σ L I l ↔ LitP σ' L I l)
  | .pos a, h => by simp only [LitP, Atom.ground_congr (a := a) h]
  | .neg a, h => by simp only [LitP, Atom.ground_congr (a := a) h]
  | .agg p g o f, h => by
      have hg : g.map σ = g.map σ' :=
        List.map_congr_left (fun v hv => h v (List.mem_append_left _ hv))
      have ho : o.map σ = o.map σ' :=
        List.map_congr_left (fun v hv => h v (List.mem_append_right _ hv))
      simp only [LitP, hg, ho]

/-! ## The operational evaluator -/

variable [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C]

def toFacts (l : List (GAtom P C)) : Fs P C := fun g => g ∈ l

def relB (L : List (GAtom P C)) (p : P) : List C → Bool :=
  fun args => decide (GAtom.mk p args ∈ L)

def litB (σ : Nat → C) (L I : List (GAtom P C)) : Lit P C → Bool
  | .pos a => decide (a.ground σ ∈ I)
  | .neg a => !decide (a.ground σ ∈ L)
  | .agg p g o f => f (relB L p) (g.map σ) (o.map σ)

def firesB (r : Rule P C) (σ : Nat → C) (L I : List (GAtom P C)) : Bool := r.body.all (litB σ L I)

/-- A positive literal that matches a fact of the last round's delta. -/
def touchB (σ : Nat → C) (Δ : List (GAtom P C)) : Lit P C → Bool
  | .pos a => decide (a.ground σ ∈ Δ)
  | _ => false

/-- Every substitution of a rule's variables, over the finite constants. -/
def sigmas (r : Rule P C) : List (Nat → C) := funs default Enum.all r.vars

/-- One naive round: every rule, every substitution, read against `I`. -/
def derive (rs : List (Rule P C)) (L I : List (GAtom P C)) : List (GAtom P C) :=
  rs.flatMap fun r => (sigmas r).filterMap fun σ =>
    if firesB r σ L I then some (r.head.ground σ) else none

/-- One semi-naive round: only firings that use at least one fact of the last delta `Δ`. -/
def deriveSN (rs : List (Rule P C)) (L I Δ : List (GAtom P C)) : List (GAtom P C) :=
  rs.flatMap fun r => (sigmas r).filterMap fun σ =>
    if firesB r σ L I && r.body.any (touchB σ Δ) then some (r.head.ground σ) else none

omit [Enum C] [Inhabited C] in
theorem relB_eq (L : List (GAtom P C)) (p : P) : relB L p = relP (toFacts L) p :=
  funext fun _ => decide_eq_decide.mpr Iff.rfl

omit [Enum C] [Inhabited C] in
theorem litB_iff (σ : Nat → C) (L I : List (GAtom P C)) :
    ∀ l, litB σ L I l = true ↔ LitP σ (toFacts L) (toFacts I) l
  | .pos _ => by simp [litB, LitP, toFacts]
  | .neg _ => by simp [litB, LitP, toFacts]
  | .agg p g o f => by simp only [litB, LitP, relB_eq]

omit [Enum C] [Inhabited C] in
theorem firesB_iff (r : Rule P C) (σ : Nat → C) (L I : List (GAtom P C)) :
    firesB r σ L I = true ↔ FiresP r σ (toFacts L) (toFacts I) := by
  simp only [firesB, List.all_eq_true, FiresP, litB_iff]

omit [DecidableEq P] [DecidableEq C] in
theorem mem_sigmas_agree (r : Rule P C) (σ : Nat → C) :
    ∃ g ∈ sigmas r, ∀ v ∈ r.vars, g v = σ v :=
  funs_complete default Enum.all σ r.vars (fun _ _ => Enum.complete _)

/-- **The operational round is the declarative round.** -/
theorem mem_derive (rs : List (Rule P C)) (L I : List (GAtom P C)) (x : GAtom P C) :
    x ∈ derive rs L I ↔ rulesP rs (toFacts L) (toFacts I) x := by
  simp only [derive, List.mem_flatMap, List.mem_filterMap]
  constructor
  · rintro ⟨r, hr, σ, _, hσ⟩
    by_cases hf : firesB r σ L I = true
    · rw [iteT hf] at hσ
      exact ⟨r, hr, σ, (firesB_iff r σ L I).mp hf, Option.some.inj hσ⟩
    · rw [iteF hf] at hσ; cases hσ
  · rintro ⟨r, hr, σ, hf, rfl⟩
    obtain ⟨g, hg, hag⟩ := mem_sigmas_agree r σ
    have hfg : FiresP r g (toFacts L) (toFacts I) := fun l hl =>
      (litP_congr l (fun v hv => hag v (List.mem_append_right _
        (List.mem_flatMap.mpr ⟨l, hl, hv⟩)))).mpr (hf l hl)
    refine ⟨r, hr, g, hg, ?_⟩
    rw [iteT ((firesB_iff r g L I).mpr hfg)]
    exact congrArg some (Atom.ground_congr (fun v hv => hag v (List.mem_append_left _ hv)))

theorem deriveSN_sub {rs : List (Rule P C)} {L I Δ : List (GAtom P C)} {x : GAtom P C}
    (h : x ∈ deriveSN rs L I Δ) : x ∈ derive rs L I := by
  simp only [deriveSN, derive, List.mem_flatMap, List.mem_filterMap] at h ⊢
  obtain ⟨r, hr, σ, hσ, hx⟩ := h
  refine ⟨r, hr, σ, hσ, ?_⟩
  by_cases hf : firesB r σ L I = true
  · rw [iteT hf]
    by_cases ht : r.body.any (touchB σ Δ) = true
    · rw [iteT (by simp [hf, ht])] at hx; exact hx
    · rw [iteF (by simp [ht])] at hx; cases hx
  · rw [iteF (by simp [hf])] at hx; cases hx

omit [Enum C] [Inhabited C] in
/-- A body that fires on `I = Ip ∪ Δ` either fires on `Ip` already, or touches `Δ`. -/
theorem all_split (σ : Nat → C) (L I Ip Δ : List (GAtom P C))
    (hI : ∀ g ∈ I, g ∈ Ip ∨ g ∈ Δ) :
    ∀ ls : List (Lit P C), ls.all (litB σ L I) = true →
      ls.all (litB σ L Ip) = true ∨ ls.any (touchB σ Δ) = true
  | [], _ => .inl rfl
  | l :: ls, h => by
      simp only [List.all_cons, Bool.and_eq_true, List.any_cons, Bool.or_eq_true] at h ⊢
      rcases all_split σ L I Ip Δ hI ls h.2 with h2 | h2
      · cases l with
        | pos a =>
            simp only [litB, decide_eq_true_eq] at h
            rcases hI _ h.1 with h1 | h1
            · exact .inl ⟨by simp [litB, h1], h2⟩
            · exact .inr (.inl (by simp [touchB, h1]))
        | neg a => exact .inl ⟨h.1, h2⟩
        | agg p g o f => exact .inl ⟨h.1, h2⟩
      · exact .inr (.inr h2)

/-- **Semi-naive completeness.**  If the facts before the last round `Ip` already had their
    naive consequences in `I`, every new naive consequence of `I` uses a fact of the delta. -/
theorem seminaive_complete {rs : List (Rule P C)} {L Ip I Δ : List (GAtom P C)}
    (hI : ∀ g ∈ I, g ∈ Ip ∨ g ∈ Δ) (hT : ∀ g ∈ derive rs L Ip, g ∈ I)
    {x : GAtom P C} (hx : x ∈ derive rs L I) (hn : x ∉ I) : x ∈ deriveSN rs L I Δ := by
  simp only [derive, deriveSN, List.mem_flatMap, List.mem_filterMap] at hx ⊢
  obtain ⟨r, hr, σ, hσ, hfx⟩ := hx
  by_cases hf : firesB r σ L I = true
  · rw [iteT hf] at hfx
    refine ⟨r, hr, σ, hσ, ?_⟩
    rcases all_split σ L I Ip Δ hI r.body hf with h | h
    · exfalso
      apply hn
      rw [← Option.some.inj hfx]
      apply hT
      simp only [derive, List.mem_flatMap, List.mem_filterMap]
      exact ⟨r, hr, σ, hσ, by rw [iteT (show firesB r σ L Ip = true from h)]⟩
    · rw [iteT (show (firesB r σ L I && r.body.any (touchB σ Δ)) = true by rw [hf, h]; rfl)]
      exact hfx
  · rw [iteF hf] at hfx; cases hfx

/-- New facts of a semi-naive round, and of the first (naive) round. -/
def newSN (rs : List (Rule P C)) (L I Δ : List (GAtom P C)) : List (GAtom P C) :=
  (deriveSN rs L I Δ).filter (fun g => g ∉ I)

def newNaive (rs : List (Rule P C)) (L : List (GAtom P C)) : List (GAtom P C) :=
  (derive rs L L).filter (fun g => g ∉ L)

/-- **Semi-naive = naive, one round.**  Under the invariant, a semi-naive round adds exactly what
    a naive round adds. -/
theorem semi_naive_step {rs : List (Rule P C)} {L Ip I Δ : List (GAtom P C)}
    (hI : ∀ g ∈ I, g ∈ Ip ∨ g ∈ Δ) (hT : ∀ g ∈ derive rs L Ip, g ∈ I) (x : GAtom P C) :
    x ∈ I ++ newSN rs L I Δ ↔ x ∈ I ++ derive rs L I := by
  simp only [List.mem_append, newSN, List.mem_filter, decide_eq_true_eq]
  constructor
  · rintro (h | ⟨h, _⟩)
    · exact .inl h
    · exact .inr (deriveSN_sub h)
  · rintro (h | h)
    · exact .inl h
    · by_cases hxi : x ∈ I
      · exact .inl hxi
      · exact .inr ⟨seminaive_complete hI hT h hxi, hxi⟩

/-- Semi-naive rounds of one stratum on `n` rounds of budget. -/
def runSN (rs : List (Rule P C)) (L : List (GAtom P C)) :
    Nat → List (GAtom P C) → List (GAtom P C) → List (GAtom P C) × Nat × Bool
  | 0, I, _ => (I, 0, false)
  | n + 1, I, Δ =>
      if (newSN rs L I Δ).isEmpty then (I, n, true)
      else runSN rs L n (I ++ newSN rs L I Δ) (newSN rs L I Δ)

/-- One stratum: a naive first round from the lower strata `L`, then semi-naive rounds.  As in
    the engine and in X-12, a round that adds nothing is how settling is observed, and costs a
    round. -/
def runStratumOp (rs : List (Rule P C)) (L : List (GAtom P C)) :
    Nat → List (GAtom P C) × Nat × Bool
  | 0 => (L, 0, false)
  | n + 1 =>
      if (newNaive rs L).isEmpty then (L, n, true)
      else runSN rs L n (L ++ newNaive rs L) (newNaive rs L)

/-- Every stratum in order, from one shared budget; the first that does not settle stops the
    evaluation `truncated`. -/
def evalOp : List (List (Rule P C)) → Nat → List (GAtom P C) →
    List (GAtom P C) × Truncation.Completeness
  | [], _, L => (L, .settled)
  | rs :: rss, fuel, L =>
      match runStratumOp rs L fuel with
      | (C', rest, true) => evalOp rss rest C'
      | (C', _, false) => (C', .truncated)

/-! ## X-12 connection: the operational evaluator refines `Truncation.evaluate` -/

theorem isEmpty_iff_forall {α : Type} : ∀ l : List α, l.isEmpty = true ↔ ∀ x, x ∉ l
  | [] => by simp
  | x :: _ => ⟨fun h => by simp at h, fun h => absurd (by simp) (h x)⟩

theorem runSN_refines (rs : List (Rule P C)) (L : List (GAtom P C)) :
    ∀ (n : Nat) (Ip I Δ : List (GAtom P C)), (∀ g ∈ L, g ∈ Ip) → (∀ g ∈ Ip, g ∈ I) →
      (∀ g ∈ I, g ∈ Ip ∨ g ∈ Δ) → (∀ g ∈ derive rs L Ip, g ∈ I) →
      Truncation.runStratum (toFacts L) (stratumOf rs) n (toFacts I) =
        (toFacts (runSN rs L n I Δ).1, (runSN rs L n I Δ).2.1, (runSN rs L n I Δ).2.2)
  | 0, _, _, _, _, _, _, _ => rfl
  | n + 1, Ip, I, Δ, hL, hpI, hI, hT => by
      have hround : Truncation.round (toFacts L) (stratumOf rs) (toFacts I) =
          toFacts (I ++ newSN rs L I Δ) := by
        funext x
        apply propext
        show (x ∈ I ∨ x ∈ L ∨ rulesP rs (toFacts L) (toFacts I) x) ↔ x ∈ I ++ newSN rs L I Δ
        rw [← mem_derive, semi_naive_step hI hT, List.mem_append]
        constructor
        · rintro (h | h | h)
          · exact .inl h
          · exact .inl (hpI _ (hL _ h))
          · exact .inr h
        · rintro (h | h)
          · exact .inl h
          · exact .inr (.inr h)
      have hiff : (newSN rs L I Δ).isEmpty = true ↔
          Truncation.Sub (Truncation.round (toFacts L) (stratumOf rs) (toFacts I)) (toFacts I) := by
        rw [hround, isEmpty_iff_forall]
        constructor
        · intro he x hx
          rcases List.mem_append.mp hx with h | h
          · exact h
          · exact absurd h (he x)
        · intro hs x hx
          have hxI := hs x (List.mem_append_right _ hx)
          simp only [newSN, List.mem_filter, decide_eq_true_eq] at hx
          exact hx.2 hxI
      unfold runSN Truncation.runStratum
      by_cases he : (newSN rs L I Δ).isEmpty = true
      · rw [iteT (hiff.mp he), iteT he]
      · rw [iteF (fun h => he (hiff.mpr h)), iteF he, hround]
        refine runSN_refines rs L n I _ _ (fun g hg => hpI _ (hL _ hg))
          (fun g hg => List.mem_append_left _ hg) (fun g hg => List.mem_append.mp hg) ?_
        intro g hg
        exact (semi_naive_step hI hT g).mpr (List.mem_append_right _ hg)

theorem runStratumOp_refines (rs : List (Rule P C)) (L : List (GAtom P C)) :
    ∀ fuel : Nat, Truncation.runStratum (toFacts L) (stratumOf rs) fuel (toFacts L) =
      (toFacts (runStratumOp rs L fuel).1, (runStratumOp rs L fuel).2.1,
        (runStratumOp rs L fuel).2.2)
  | 0 => rfl
  | n + 1 => by
      have hmem : ∀ x, x ∈ L ++ newNaive rs L ↔ x ∈ L ∨ x ∈ derive rs L L := by
        intro x
        simp only [List.mem_append, newNaive, List.mem_filter, decide_eq_true_eq]
        constructor
        · rintro (h | ⟨h, _⟩)
          · exact .inl h
          · exact .inr h
        · rintro (h | h)
          · exact .inl h
          · by_cases hxl : x ∈ L
            · exact .inl hxl
            · exact .inr ⟨h, hxl⟩
      have hround : Truncation.round (toFacts L) (stratumOf rs) (toFacts L) =
          toFacts (L ++ newNaive rs L) := by
        funext x
        apply propext
        show (x ∈ L ∨ x ∈ L ∨ rulesP rs (toFacts L) (toFacts L) x) ↔ x ∈ L ++ newNaive rs L
        rw [← mem_derive, hmem x]
        constructor
        · rintro (h | h | h)
          · exact .inl h
          · exact .inl h
          · exact .inr h
        · rintro (h | h)
          · exact .inl h
          · exact .inr (.inr h)
      have hiff : (newNaive rs L).isEmpty = true ↔
          Truncation.Sub (Truncation.round (toFacts L) (stratumOf rs) (toFacts L)) (toFacts L) := by
        rw [hround, isEmpty_iff_forall]
        constructor
        · intro he x hx
          rcases List.mem_append.mp hx with h | h
          · exact h
          · exact absurd h (he x)
        · intro hs x hx
          have hxL := hs x (List.mem_append_right _ hx)
          simp only [newNaive, List.mem_filter, decide_eq_true_eq] at hx
          exact hx.2 hxL
      unfold Truncation.runStratum
      simp only [runStratumOp]
      by_cases he : (newNaive rs L).isEmpty = true
      · rw [iteT (hiff.mp he), iteT he]
      · rw [iteF (fun h => he (hiff.mpr h)), iteF he, hround]
        refine runSN_refines rs L n L _ _ (fun _ h => h) (fun g hg => List.mem_append_left _ hg)
          (fun g hg => List.mem_append.mp hg) ?_
        intro g hg
        exact (hmem g).mpr (.inr hg)

/-- **X-12 connection.**  The F-03 evaluator is an instance of the evaluator X-12 abstracts
    over: on the compiled strata it returns the same facts, the same remaining budget and the same
    completeness as `Truncation.evaluate`.  Every X-12 theorem (`settled_is_perfect`,
    `truncated_refuses`, `allow_iff`, `truncated_is_a_sound_prefix`, `budget_suffices`) therefore
    applies to it unchanged. -/
theorem evalOp_refines :
    ∀ (rss : List (List (Rule P C))) (fuel : Nat) (L : List (GAtom P C)),
      Truncation.evaluate (rss.map stratumOf) fuel (toFacts L) =
        (toFacts (evalOp rss fuel L).1, (evalOp rss fuel L).2)
  | [], _, _ => rfl
  | rs :: rss, fuel, L => by
      have h := runStratumOp_refines rs L fuel
      simp only [List.map_cons, Truncation.evaluate, evalOp, h]
      rcases runStratumOp rs L fuel with ⟨C', rest, _ | _⟩
      · rfl
      · exact evalOp_refines rss rest C'

/-- A settled operational result is X-12's perfect model of the compiled strata. -/
theorem evalOp_settled_is_perfect (rss : List (List (Rule P C))) (fuel : Nat)
    (L F : List (GAtom P C)) (h : evalOp rss fuel L = (F, .settled)) :
    toFacts F = Truncation.perfect (rss.map stratumOf) (toFacts L) := by
  have hr := evalOp_refines rss fuel L
  rw [h] at hr
  exact Truncation.settled_is_perfect _ fuel _ _ hr

/-- A truncated (or any) operational result is contained in the perfect model. -/
theorem evalOp_sound (rss : List (List (Rule P C))) (fuel : Nat) (L : List (GAtom P C)) :
    Truncation.Sub (toFacts (evalOp rss fuel L).1) (Truncation.perfect (rss.map stratumOf) (toFacts L)) := by
  have hp := Truncation.truncated_is_a_sound_prefix (rss.map stratumOf) fuel (toFacts L)
  rw [evalOp_refines] at hp
  exact hp

/-! ## Termination: a finite Herbrand base bounds every stratum -/

/-- Every head instance any rule can derive. -/
def headCands (rules : List (Rule P C)) : List (GAtom P C) :=
  rules.flatMap fun r => (sigmas r).map fun σ => r.head.ground σ

theorem derive_cands {rules rs : List (Rule P C)} (hrs : ∀ r ∈ rs, r ∈ rules)
    {L I : List (GAtom P C)} {x : GAtom P C} (h : x ∈ derive rs L I) : x ∈ headCands rules := by
  simp only [derive, List.mem_flatMap, List.mem_filterMap] at h
  obtain ⟨r, hr, σ, hσ, hx⟩ := h
  simp only [headCands, List.mem_flatMap, List.mem_map]
  refine ⟨r, hrs r hr, σ, hσ, ?_⟩
  by_cases hf : firesB r σ L I = true
  · rw [iteT hf] at hx; exact Option.some.inj hx
  · rw [iteF hf] at hx; cases hx

/-- Head instances not yet derived. -/
def measure (rules : List (Rule P C)) (I : List (GAtom P C)) : Nat :=
  ((headCands rules).filter fun g => g ∉ I).length

theorem measure_le (rules : List (Rule P C)) (I : List (GAtom P C)) :
    measure rules I ≤ (headCands rules).length :=
  List.length_filter_le _ _

theorem measure_drop {rules : List (Rule P C)} {I new : List (GAtom P C)}
    (hne : new.isEmpty = false) (hc : ∀ x ∈ new, x ∈ headCands rules) (hn : ∀ x ∈ new, x ∉ I) :
    measure rules (I ++ new) < measure rules I := by
  cases new with
  | nil => simp at hne
  | cons x xs =>
      apply length_filter_lt _ _ _ _ x (hc x (by simp))
      · simpa using hn x (by simp)
      · simp
      · intro y _ hy
        simp only [decide_eq_true_eq, List.mem_append, not_or] at hy ⊢
        exact hy.1

theorem runSN_settles {rules rs : List (Rule P C)} (hrs : ∀ r ∈ rs, r ∈ rules) (L : List (GAtom P C)) :
    ∀ (n : Nat) (I Δ : List (GAtom P C)), measure rules I + 1 ≤ n →
      (runSN rs L n I Δ).2.2 = true ∧ n - (measure rules I + 1) ≤ (runSN rs L n I Δ).2.1
  | 0, _, _, h => by omega
  | m + 1, I, Δ, h => by
      unfold runSN
      by_cases he : (newSN rs L I Δ).isEmpty = true
      · rw [iteT he]; exact ⟨rfl, by simp only; omega⟩
      · rw [iteF he]
        have hdrop : measure rules (I ++ newSN rs L I Δ) < measure rules I :=
          measure_drop (by simpa using he)
            (fun x hx => derive_cands hrs (deriveSN_sub (List.mem_filter.mp hx).1))
            (fun x hx => by simpa using (List.mem_filter.mp hx).2)
        have ih := runSN_settles hrs L m (I ++ newSN rs L I Δ) (newSN rs L I Δ) (by omega)
        exact ⟨ih.1, by omega⟩

theorem runStratumOp_settles {rules rs : List (Rule P C)} (hrs : ∀ r ∈ rs, r ∈ rules)
    (L : List (GAtom P C)) (n : Nat) (h : (headCands rules).length + 1 ≤ n) :
    (runStratumOp rs L n).2.2 = true ∧ n - ((headCands rules).length + 1) ≤ (runStratumOp rs L n).2.1 := by
  have hm := measure_le rules L
  match n, h with
  | m + 1, h =>
    simp only [runStratumOp]
    by_cases he : (newNaive rs L).isEmpty = true
    · rw [iteT he]; exact ⟨rfl, by simp only; omega⟩
    · rw [iteF he]
      have hdrop : measure rules (L ++ newNaive rs L) < measure rules L :=
        measure_drop (by simpa using he)
          (fun x hx => derive_cands hrs (List.mem_filter.mp hx).1)
          (fun x hx => by simpa using (List.mem_filter.mp hx).2)
      have ih := runSN_settles hrs L m (L ++ newNaive rs L) (newNaive rs L) (by omega)
      exact ⟨ih.1, by omega⟩

theorem evalOp_settles {rules : List (Rule P C)} :
    ∀ (rss : List (List (Rule P C))), (∀ rs ∈ rss, ∀ r ∈ rs, r ∈ rules) →
      ∀ (fuel : Nat) (L : List (GAtom P C)),
        rss.length * ((headCands rules).length + 1) ≤ fuel → (evalOp rss fuel L).2 = .settled
  | [], _, _, _, _ => rfl
  | rs :: rss, hall, fuel, L, h => by
      have hrs : ∀ r ∈ rs, r ∈ rules := hall rs (by simp)
      have hk : rss.length * ((headCands rules).length + 1) + ((headCands rules).length + 1) ≤ fuel := by
        simpa [Nat.succ_mul] using h
      have hst := runStratumOp_settles hrs L fuel (by omega)
      simp only [evalOp]
      rcases hrun : runStratumOp rs L fuel with ⟨C', rest, b⟩
      rw [hrun] at hst
      obtain ⟨hb, hrest⟩ := hst
      simp only at hb hrest
      subst hb
      exact evalOp_settles rss (fun rs' h' => hall rs' (List.mem_cons_of_mem _ h')) rest C' (by omega)

/-! ## Stratification (§5): exists iff no recursion through negation or aggregation -/

/-- Predicates a rule reads positively. -/
def posPreds (r : Rule P C) : List P :=
  r.body.filterMap fun | .pos a => some a.pred | _ => none

/-- Predicates a rule reads through a settling edge: negation or aggregation. -/
def negPreds (r : Rule P C) : List P :=
  r.body.filterMap fun | .neg a => some a.pred | .agg p _ _ _ => some p | _ => none

/-- A stratification: positive edges never go down, settling edges go strictly up. -/
def StratOK (rules : List (Rule P C)) (s : P → Nat) : Prop :=
  ∀ r ∈ rules, (∀ q ∈ posPreds r, s q ≤ s r.head.pred) ∧ (∀ q ∈ negPreds r, s q < s r.head.pred)

instance (rules : List (Rule P C)) (s : P → Nat) : Decidable (StratOK rules s) := by
  unfold StratOK; infer_instance

/-- `q → p`: a rule with head `p` reads `q`. -/
def Dep (rules : List (Rule P C)) (q p : P) : Prop :=
  ∃ r ∈ rules, r.head.pred = p ∧ (q ∈ posPreds r ∨ q ∈ negPreds r)

/-- `q ⇒ p`: a rule with head `p` reads `q` through negation or aggregation. -/
def DepNeg (rules : List (Rule P C)) (q p : P) : Prop :=
  ∃ r ∈ rules, r.head.pred = p ∧ q ∈ negPreds r

inductive DepStar (rules : List (Rule P C)) : P → P → Prop where
  | refl (p : P) : DepStar rules p p
  | step {q p x : P} : Dep rules q p → DepStar rules p x → DepStar rules q x

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] in
theorem DepStar.tail {rules : List (Rule P C)} {q p x : P} (h : DepStar rules q p)
    (he : Dep rules p x) : DepStar rules q x := by
  induction h with
  | refl => exact .step he (.refl _)
  | step hd _ ih => exact .step hd (ih he)

/-- `q` lies below `p` through at least one settling edge. -/
def NegBelow (rules : List (Rule P C)) (q p : P) : Prop :=
  ∃ a b, DepStar rules q a ∧ DepNeg rules a b ∧ DepStar rules b p

/-- Recursion through negation or aggregation: a cycle containing a settling edge. -/
def RecursionThroughNegation (rules : List (Rule P C)) : Prop := ∃ p, NegBelow rules p p

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] in
theorem StratOK.star {rules : List (Rule P C)} {s : P → Nat} (h : StratOK rules s)
    {q x : P} (hd : DepStar rules q x) : s q ≤ s x := by
  induction hd with
  | refl => exact Nat.le_refl _
  | step hqp _ ih =>
      obtain ⟨r, hr, rfl, hq | hq⟩ := hqp
      · exact Nat.le_trans ((h r hr).1 _ hq) ih
      · exact Nat.le_trans (Nat.le_of_lt ((h r hr).2 _ hq)) ih

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] in
theorem StratOK.below {rules : List (Rule P C)} {s : P → Nat} (h : StratOK rules s)
    {q p : P} (hn : NegBelow rules q p) : s q < s p := by
  obtain ⟨a, b, h1, ⟨r, hr, rfl, hq⟩, h3⟩ := hn
  exact Nat.lt_of_le_of_lt (h.star h1) (Nat.lt_of_lt_of_le ((h r hr).2 _ hq) (h.star h3))

/-- The canonical stratum of `p`: how many predicates lie below it through a settling edge. -/
noncomputable def canon [Enum P] (rules : List (Rule P C)) (p : P) : Nat :=
  ((Enum.all : List P).filter fun q => @decide (NegBelow rules q p) (Classical.propDecidable _)).length

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] in
theorem canon_le [Enum P] (rules : List (Rule P C)) (p : P) :
    canon rules p ≤ (Enum.all : List P).length :=
  List.length_filter_le _ _

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] in
theorem canon_ok [Enum P] {rules : List (Rule P C)} (h : ¬ RecursionThroughNegation rules) :
    StratOK rules (canon rules) := by
  intro r hr
  constructor
  · intro q hq
    apply length_filter_mono
    intro x _ hx
    simp only [decide_eq_true_eq] at hx ⊢
    obtain ⟨a, b, h1, h2, h3⟩ := hx
    exact ⟨a, b, h1, h2, h3.tail ⟨r, hr, rfl, .inl hq⟩⟩
  · intro q hq
    refine length_filter_lt _ _ _ ?_ q (Enum.complete q) ?_ ?_
    · intro x _ hx
      simp only [decide_eq_true_eq] at hx ⊢
      obtain ⟨a, b, h1, h2, h3⟩ := hx
      exact ⟨a, b, h1, h2, h3.tail ⟨r, hr, rfl, .inr hq⟩⟩
    · simp only [decide_eq_true_eq]
      exact ⟨q, r.head.pred, .refl _, ⟨r, hr, rfl, hq⟩, .refl _⟩
    · simp only [decide_eq_false_iff_not]
      exact fun hq' => h ⟨q, hq'⟩

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] in
/-- **A stratification exists iff there is no recursion through negation or aggregation.** -/
theorem stratifiable_iff [Enum P] (rules : List (Rule P C)) :
    (∃ s, StratOK rules s) ↔ ¬ RecursionThroughNegation rules := by
  constructor
  · rintro ⟨s, hs⟩ ⟨p, hp⟩
    exact Nat.lt_irrefl _ (hs.below hp)
  · intro h
    exact ⟨canon rules, canon_ok h⟩

/-! ## The loader -/

section Load
variable [Enum P]

/-- Number of strata the loader uses: one per possible canonical stratum. -/
def nStrata (P : Type) [Enum P] : Nat := (Enum.all : List P).length + 1

def stratCandidates : List (P → Nat) :=
  funs 0 (List.range (nStrata P)) (Enum.all : List P)

/-- Decided stratification: the first candidate that is a stratification. -/
def findStrat (rules : List (Rule P C)) : Option (P → Nat) :=
  (stratCandidates (P := P)).find? fun s => decide (StratOK rules s)

omit [DecidableEq C] [Enum C] [Inhabited C] in
theorem findStrat_some {rules : List (Rule P C)} {s : P → Nat} (h : findStrat rules = some s) :
    StratOK rules s ∧ ∀ p, s p < nStrata P := by
  have hs := List.find?_some h
  have hm := List.mem_of_find?_eq_some h
  refine ⟨by simpa using hs, fun p => ?_⟩
  rcases funs_vals 0 (List.range (nStrata P)) _ s hm p with hv | hv
  · exact List.mem_range.mp hv
  · rw [hv]; simp [nStrata]

omit [DecidableEq C] [Enum C] [Inhabited C] in
theorem findStrat_none_iff (rules : List (Rule P C)) :
    findStrat rules = none ↔ RecursionThroughNegation rules := by
  constructor
  · intro hnone
    apply Classical.byContradiction
    intro hrec
    have hok := canon_ok hrec
    obtain ⟨g, hg, hag⟩ := funs_complete 0 (List.range (nStrata P)) (canon rules) Enum.all
      (fun p _ => List.mem_range.mpr (Nat.lt_succ_of_le (canon_le rules p)))
    have hgeq : g = canon rules := funext fun p => hag p (Enum.complete p)
    have := List.find?_eq_none.mp hnone g hg
    subst hgeq
    exact this (by simpa using hok)
  · intro hrec
    cases hf : findStrat rules with
    | none => rfl
    | some s => exact absurd hrec ((stratifiable_iff rules).mp ⟨s, (findStrat_some hf).1⟩)

/-- The first unsafe rule, by index, with its unbound variables. -/
def firstUnsafe : List (Rule P C) → Nat → Option (Nat × List Nat)
  | [], _ => none
  | r :: rs, i => if r.unsafeVars.isEmpty then firstUnsafe rs (i + 1) else some (i, r.unsafeVars)

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
theorem firstUnsafe_none_iff :
    ∀ (rules : List (Rule P C)) (i : Nat), firstUnsafe rules i = none ↔ ∀ r ∈ rules, SafeRule r
  | [], _ => by simp [firstUnsafe]
  | r :: rs, i => by
      unfold firstUnsafe
      by_cases h : r.unsafeVars.isEmpty = true
      · rw [iteT h, firstUnsafe_none_iff rs (i + 1)]
        have hs : SafeRule r := by unfold SafeRule; simpa using h
        simp [hs]
      · rw [iteF h]
        have hs : ¬ SafeRule r := by unfold SafeRule; simpa using h
        simp only [reduceCtorEq, false_iff, List.mem_cons, forall_eq_or_imp, not_and]
        exact fun h' => absurd h' hs

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
theorem firstUnsafe_some :
    ∀ (rules : List (Rule P C)) (i j : Nat) (vs : List Nat), firstUnsafe rules i = some (j, vs) →
      vs ≠ [] ∧ ∃ r ∈ rules, r.unsafeVars = vs
  | [], _, _, _, h => by simp [firstUnsafe] at h
  | r :: rs, i, j, vs, h => by
      unfold firstUnsafe at h
      by_cases he : r.unsafeVars.isEmpty = true
      · rw [iteT he] at h
        obtain ⟨hne, r', hr', hv⟩ := firstUnsafe_some rs (i + 1) j vs h
        exact ⟨hne, r', List.mem_cons_of_mem _ hr', hv⟩
      · rw [iteF he] at h
        simp only [Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨_, rfl⟩ := h
        exact ⟨by simpa using he, r, by simp, rfl⟩

inductive LoadError where
  /-- Rule `rule` (by index) has unbound variables `vars` (§2: rejected at load, named). -/
  | unsafeRule (rule : Nat) (vars : List Nat)
  /-- Recursion through negation or aggregation (§5: a typed error, not an empty answer). -/
  | unstratifiable
  deriving DecidableEq, Repr

/-- Load: check safety, then find a stratification. -/
def load (rules : List (Rule P C)) : Except LoadError (P → Nat) :=
  match firstUnsafe rules 0 with
  | some (i, vs) => .error (.unsafeRule i vs)
  | none =>
      match findStrat rules with
      | none => .error .unstratifiable
      | some s => .ok s

/-- The strata of a stratification: stratum `i` holds the rules whose head is at `i`. -/
def strataOf (rules : List (Rule P C)) (s : P → Nat) : List (List (Rule P C)) :=
  (List.range (nStrata P)).map fun i => rules.filter fun r => s r.head.pred = i

/-- Load and evaluate. -/
def run (rules : List (Rule P C)) (fuel : Nat) (edb : List (GAtom P C)) :
    Except LoadError (List (GAtom P C) × Truncation.Completeness) :=
  match load rules with
  | .error e => .error e
  | .ok s => .ok (evalOp (strataOf rules s) fuel edb)

/-- The perfect model of a program under a stratification: X-12's stratum-by-stratum least
    fixpoint of the compiled strata. -/
noncomputable def perfectModel (rules : List (Rule P C)) (s : P → Nat) (edb : Fs P C) : Fs P C :=
  Truncation.perfect ((strataOf rules s).map stratumOf) edb

omit [DecidableEq C] [Enum C] [Inhabited C] in
theorem load_ok {rules : List (Rule P C)} {s : P → Nat} (h : load rules = .ok s) :
    (∀ r ∈ rules, SafeRule r) ∧ StratOK rules s ∧ ∀ p, s p < nStrata P := by
  unfold load at h
  cases hu : firstUnsafe rules 0 with
  | some x => rw [hu] at h; obtain ⟨i, vs⟩ := x; cases h
  | none =>
      rw [hu] at h
      cases hf : findStrat rules with
      | none => rw [hf] at h; cases h
      | some s' =>
          rw [hf] at h
          cases h
          exact ⟨(firstUnsafe_none_iff rules 0).mp hu, findStrat_some hf⟩

omit [DecidableEq C] [Enum C] [Inhabited C] in
/-- **The loader accepts exactly the safe, stratifiable programs.** -/
theorem load_ok_iff (rules : List (Rule P C)) :
    (∃ s, load rules = .ok s) ↔ (∀ r ∈ rules, SafeRule r) ∧ ¬ RecursionThroughNegation rules := by
  constructor
  · rintro ⟨s, h⟩
    obtain ⟨hs, hok, _⟩ := load_ok h
    exact ⟨hs, (stratifiable_iff rules).mp ⟨s, hok⟩⟩
  · rintro ⟨hs, hrec⟩
    have hu := (firstUnsafe_none_iff rules 0).mpr hs
    cases hf : findStrat rules with
    | none => exact absurd ((findStrat_none_iff rules).mp hf) hrec
    | some s => exact ⟨s, by simp [load, hu, hf]⟩

/-- **An unsafe program is rejected at load**, naming a rule and a non-empty list of its unbound
    variables. -/
theorem run_rejects_unsafe {rules : List (Rule P C)} {r : Rule P C} (hr : r ∈ rules)
    (hu : ¬ SafeRule r) (fuel : Nat) (edb : List (GAtom P C)) :
    ∃ i vs, run rules fuel edb = .error (.unsafeRule i vs) ∧ vs ≠ [] ∧ ∃ r' ∈ rules, r'.unsafeVars = vs := by
  cases h : firstUnsafe rules 0 with
  | none => exact absurd ((firstUnsafe_none_iff rules 0).mp h r hr) hu
  | some x =>
      obtain ⟨i, vs⟩ := x
      exact ⟨i, vs, by simp [run, load, h], firstUnsafe_some rules 0 i vs h⟩

/-- **A safe program with recursion through negation or aggregation is rejected.** -/
theorem run_rejects_unstratifiable {rules : List (Rule P C)} (hs : ∀ r ∈ rules, SafeRule r)
    (hrec : RecursionThroughNegation rules) (fuel : Nat) (edb : List (GAtom P C)) :
    run rules fuel edb = .error .unstratifiable := by
  have hu := (firstUnsafe_none_iff rules 0).mpr hs
  have hf := (findStrat_none_iff rules).mpr hrec
  simp [run, load, hu, hf]

theorem run_ok {rules : List (Rule P C)} {fuel : Nat} {edb : List (GAtom P C)}
    {res : List (GAtom P C) × Truncation.Completeness} (h : run rules fuel edb = .ok res) :
    ∃ s, load rules = .ok s ∧ res = evalOp (strataOf rules s) fuel edb := by
  unfold run at h
  cases hl : load rules with
  | error e => rw [hl] at h; cases h
  | ok s => rw [hl] at h; cases h; exact ⟨s, rfl, rfl⟩

/-- **A `settled` result is the perfect model** (the stratum-by-stratum least fixpoint). -/
theorem run_settled_is_perfect {rules : List (Rule P C)} {fuel : Nat} {edb F : List (GAtom P C)}
    (h : run rules fuel edb = .ok (F, .settled)) :
    ∃ s, load rules = .ok s ∧ toFacts F = perfectModel rules s (toFacts edb) := by
  obtain ⟨s, hl, he⟩ := run_ok h
  exact ⟨s, hl, evalOp_settled_is_perfect _ fuel edb F he.symm⟩

/-- **A `truncated` result is a subset of the model** (any result is). -/
theorem run_truncated_is_sound {rules : List (Rule P C)} {fuel : Nat} {edb F : List (GAtom P C)}
    {c : Truncation.Completeness} (h : run rules fuel edb = .ok (F, c)) :
    ∃ s, load rules = .ok s ∧ Truncation.Sub (toFacts F) (perfectModel rules s (toFacts edb)) := by
  obtain ⟨s, hl, he⟩ := run_ok h
  have hs := evalOp_sound (strataOf rules s) fuel edb
  rw [← he] at hs
  exact ⟨s, hl, hs⟩

/-- **Termination.**  A budget of `nStrata * (|head instances| + 1)` rounds settles every safe,
    stratifiable program: the finite Herbrand base bounds every stratum. -/
theorem run_settles {rules : List (Rule P C)} (hs : ∀ r ∈ rules, SafeRule r)
    (hrec : ¬ RecursionThroughNegation rules) (fuel : Nat) (edb : List (GAtom P C))
    (hfuel : nStrata P * ((headCands rules).length + 1) ≤ fuel) :
    ∃ F, run rules fuel edb = .ok (F, .settled) := by
  obtain ⟨s, hl⟩ := (load_ok_iff rules).mpr ⟨hs, hrec⟩
  have hset := evalOp_settles (rules := rules) (strataOf rules s)
    (fun rs hrs r hr => by
      simp only [strataOf, List.mem_map] at hrs
      obtain ⟨i, _, rfl⟩ := hrs
      exact (List.mem_filter.mp hr).1)
    fuel edb (by simpa [strataOf, nStrata] using hfuel)
  refine ⟨(evalOp (strataOf rules s) fuel edb).1, ?_⟩
  simp only [run, hl]
  rw [← hset]

/-! ## The perfect model is a model -/

/-- `M` contains the EDB and satisfies every rule, negation and aggregation read against `M`. -/
def IsModel (rules : List (Rule P C)) (edb M : Fs P C) : Prop :=
  Truncation.Sub edb M ∧ ∀ r ∈ rules, ∀ σ, FiresP r σ M M → M (r.head.ground σ)

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
theorem perfect_append :
    ∀ (a b : List (Truncation.Stratum (GAtom P C))) (L : Fs P C),
      Truncation.perfect (a ++ b) L = Truncation.perfect b (Truncation.perfect a L)
  | [], _, _ => rfl
  | _ :: a, b, _ => perfect_append a b _

section Model
variable (rules : List (Rule P C)) (s : P → Nat) (edb : Fs P C)

/-- Stratum `i` of a stratification. -/
def st (i : Nat) : Truncation.Stratum (GAtom P C) :=
  stratumOf (rules.filter fun r => s r.head.pred = i)

/-- The model after the first `k` strata. -/
noncomputable def pre (k : Nat) : Fs P C :=
  Truncation.perfect ((List.range k).map (st rules s)) edb

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
theorem pre_succ (k : Nat) :
    pre rules s edb (k + 1) = Truncation.stratumModel (pre rules s edb k) (st rules s k) := by
  unfold pre
  rw [List.range_succ, List.map_append, perfect_append]
  rfl

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
theorem stratum_heads (L : Fs P C) (k : Nat) :
    Truncation.Sub (Truncation.stratumModel L (st rules s k)) (fun x => L x ∨ s x.pred = k) := by
  apply Truncation.lfp_le
  rintro x (h | h | ⟨r, hr, σ, _, rfl⟩)
  · exact h
  · exact .inl h
  · right
    have := (List.mem_filter.mp hr).2
    simpa [Atom.ground] using this

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
theorem pre_mono (k : Nat) : ∀ m, Truncation.Sub (pre rules s edb k) (pre rules s edb (k + m))
  | 0 => Truncation.Sub.refl _
  | m + 1 => by
      rw [← Nat.add_assoc, pre_succ]
      exact (pre_mono k m).trans (Truncation.lower_sub_model _ _)

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
/-- A fact of a predicate below stratum `k` is settled by stratum `k`. -/
theorem pre_stays (k : Nat) {x : GAtom P C} (hx : s x.pred < k) :
    ∀ m, pre rules s edb (k + m) x → pre rules s edb k x
  | 0, h => h
  | m + 1, h => by
      rw [← Nat.add_assoc, pre_succ] at h
      rcases stratum_heads rules s _ (k + m) x h with h' | h'
      · exact pre_stays k hx m h'
      · omega

omit [DecidableEq C] [Enum C] [Inhabited C] [DecidableEq P] in
theorem perfectModel_eq : perfectModel rules s edb = pre rules s edb (nStrata P) := by
  unfold perfectModel pre strataOf
  rw [List.map_map]
  rfl

end Model

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] in
/-- **The perfect model is a model.**  Every rule holds in it with its negated and aggregate
    literals read against the final model — the relation each one read during evaluation was
    already settled (the soundness argument of the negation spec). -/
theorem perfect_is_model {rules : List (Rule P C)} {s : P → Nat} (hs : StratOK rules s)
    (hb : ∀ p, s p < nStrata P) (edb : Fs P C) :
    IsModel rules edb (perfectModel rules s edb) := by
  rw [perfectModel_eq]
  refine ⟨Truncation.lower_sub_perfect _ _, ?_⟩
  intro r hr σ hf
  have hi := hb r.head.pred
  obtain ⟨m, hm⟩ : ∃ m, nStrata P = (s r.head.pred + 1) + m := ⟨nStrata P - (s r.head.pred + 1), by omega⟩
  rw [hm] at hf ⊢
  apply pre_mono rules s edb (s r.head.pred + 1) m
  rw [pre_succ]
  apply Truncation.stratumModel_prefix
  refine .inr (.inr ⟨r, List.mem_filter.mpr ⟨hr, by simp⟩, σ, ?_, rfl⟩)
  intro l hl
  have hfl := hf l hl
  cases l with
  | pos a =>
      have hq : s a.pred ≤ s r.head.pred :=
        (hs r hr).1 a.pred (List.mem_filterMap.mpr ⟨.pos a, hl, rfl⟩)
      have := pre_stays rules s edb (s r.head.pred + 1) (x := a.ground σ)
        (by simp only [Atom.ground]; omega) m hfl
      rw [pre_succ] at this
      exact this
  | neg a =>
      intro hin
      apply hfl
      have := pre_mono rules s edb (s r.head.pred) (m + 1) _ hin
      rwa [show s r.head.pred + (m + 1) = s r.head.pred + 1 + m by omega] at this
  | agg p g o f =>
      have hq : s p < s r.head.pred :=
        (hs r hr).2 p (List.mem_filterMap.mpr ⟨.agg p g o f, hl, rfl⟩)
      have hrel : relP (pre rules s edb (s r.head.pred + 1 + m)) p =
          relP (pre rules s edb (s r.head.pred)) p := by
        funext args
        apply decide_eq_decide.mpr
        constructor
        · intro h
          have h' : pre rules s edb (s r.head.pred + (m + 1)) ⟨p, args⟩ := by
            rwa [show s r.head.pred + (m + 1) = s r.head.pred + 1 + m by omega]
          exact pre_stays rules s edb (s r.head.pred) hq (m + 1) h'
        · intro h
          have := pre_mono rules s edb (s r.head.pred) (m + 1) _ h
          rwa [show s r.head.pred + (m + 1) = s r.head.pred + 1 + m by omega] at this
      show f (relP _ p) _ _ = true
      rw [← hrel]
      exact hfl

/-! ## MEM-08 over a semantics parameter (Q-DLOG-04) -/

/-- A declarative semantics for programs.  Q-DLOG-04 leaves room for well-founded semantics
    later, so MEM-08 is stated for any semantics that agrees with the perfect model on the
    programs the loader accepts (WFS does: it is total and two-valued there). -/
structure Semantics (P C : Type) where
  model : List (Rule P C) → Fs P C → Fs P C

def Semantics.ExtendsPerfect (sem : Semantics P C) : Prop :=
  ∀ rules s edb, load rules = .ok s → sem.model rules edb = perfectModel rules s edb

/-- **MEM-08.**  For every semantics extending the perfect model, a settled evaluation is that
    semantics' model. -/
theorem settled_is_the_semantics (sem : Semantics P C) (hsem : sem.ExtendsPerfect)
    {rules : List (Rule P C)} {fuel : Nat} {edb F : List (GAtom P C)}
    (h : run rules fuel edb = .ok (F, .settled)) : toFacts F = sem.model rules (toFacts edb) := by
  obtain ⟨s, hl, hF⟩ := run_settled_is_perfect h
  rw [hF, hsem rules s _ hl]

omit [DecidableEq C] [Enum C] [Inhabited C] in
/-- The perfect model itself is such a semantics (non-vacuity of the hypothesis). -/
theorem perfect_semantics_extends : ∃ sem : Semantics P C, sem.ExtendsPerfect := by
  classical
  refine ⟨⟨fun rules edb => match load rules with
    | .ok s => perfectModel rules s edb
    | .error _ => edb⟩, ?_⟩
  intro rules s edb h
  simp only [h]

end Load

/-! ## Non-vacuity

Predicates: `node`, `deny`, `denied`, `visible`; constants `Fin 3`.  The access program is D11.1's
shape: `denied(X) :- deny(X)` and `visible(X) :- node(X), not denied(X)`.
-/

namespace Example

inductive Pr where
  | node | deny | denied | visible
  deriving DecidableEq, Repr

instance : Enum Pr := ⟨[.node, .deny, .denied, .visible], by intro x; cases x <;> simp⟩
instance : Enum (Fin 3) := ⟨[0, 1, 2], by decide⟩

abbrev G := GAtom Pr (Fin 3)

def a1 (p : Pr) : Atom Pr (Fin 3) := ⟨p, [.var 0]⟩

def deniedRule : Rule Pr (Fin 3) := ⟨a1 .denied, [.pos (a1 .deny)]⟩
def visibleRule : Rule Pr (Fin 3) := ⟨a1 .visible, [.pos (a1 .node), .neg (a1 .denied)]⟩
def accessRules : List (Rule Pr (Fin 3)) := [deniedRule, visibleRule]

def edb0 : List G := [⟨.node, [0]⟩, ⟨.node, [1]⟩, ⟨.deny, [1]⟩]

def outcome (r : Except LoadError (List G × Truncation.Completeness)) (g : G) :
    Option (Bool × Truncation.Completeness) :=
  match r with
  | .ok (F, c) => some (decide (g ∈ F), c)
  | .error _ => none

def loadError (rules : List (Rule Pr (Fin 3))) : Option LoadError :=
  match load rules with
  | .error e => some e
  | .ok _ => none

/-- The access program is safe and stratifiable; it settles; node 0 is visible… -/
example : outcome (run accessRules 20 edb0) ⟨.visible, [0]⟩ = some (true, .settled) := by decide +kernel

/-- …and the denied node 1 is not. -/
example : outcome (run accessRules 20 edb0) ⟨.visible, [1]⟩ = some (false, .settled) := by decide +kernel

/-- A budget of one round truncates it. -/
example : (outcome (run accessRules 1 edb0) ⟨.visible, [0]⟩).map Prod.snd = some .truncated := by
  decide +kernel

/-- §2: `visible(X) :- not denied(X)` is rejected at load, naming variable `0` (unbound in the
    negated literal and in the head). -/
def unsafeRule : Rule Pr (Fin 3) := ⟨a1 .visible, [.neg (a1 .denied)]⟩

example : loadError [unsafeRule] = some (.unsafeRule 0 [0, 0]) := by decide +kernel

/-- …and is rejected for the reason §2 gives: evaluated anyway, it ranges over the universe and
    derives `visible(2)`, though the constant `2` occurs in no fact and no rule. -/
theorem unsafe_rule_ranges_over_the_universe :
    (⟨.visible, [2]⟩ : G) ∈ (evalOp [[unsafeRule]] 5 [⟨.denied, [0]⟩]).1 := by decide +kernel

/-- Recursion through negation is rejected: `visible(X) :- node(X), not visible(X)`. -/
def selfNeg : Rule Pr (Fin 3) := ⟨a1 .visible, [.pos (a1 .node), .neg (a1 .visible)]⟩

example : loadError [selfNeg] = some .unstratifiable := by decide +kernel

/-- Recursion through aggregation is rejected too: `visible(X) :- node(X), count(visible) = 0`. -/
def selfAgg : Rule Pr (Fin 3) :=
  ⟨a1 .visible, [.pos (a1 .node), .agg .visible [] [] (fun rel _ _ => !(rel [0] || rel [1] || rel [2]))]⟩

example : loadError [selfAgg] = some .unstratifiable := by decide +kernel

/-- The hypotheses of `stratifiable_iff` are met both ways. -/
example : RecursionThroughNegation [selfNeg] :=
  ⟨.visible, .visible, .visible, .refl _, ⟨selfNeg, by simp, rfl, by simp [selfNeg, negPreds, a1]⟩, .refl _⟩

example : ¬ RecursionThroughNegation accessRules := by
  intro h
  have : findStrat accessRules = none := (findStrat_none_iff accessRules).mpr h
  revert this
  decide +kernel

end Example

end FerrosaFormal.Foundations.Datalog
