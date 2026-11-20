/-!
# MEM-10 — The Kleene verdict lattice

Sources:
* `specs/implemented/feat-datalog-null-three-valued.md`: the design table (`Unknown` from a null
  propagates by Kleene; `Undefined` from an error poisons), checklist items 1–3 (null is a value
  that arithmetic and functions propagate; comparing to null is `Unknown`; `is_null` answers
  true or false and never `Unknown`), and the Implementation Notes truth tables (`Undefined` is
  tested first in both connectives; `!` keeps `Unknown`, `Undefined` and `Unbound`; `Unknown`
  and `Undefined` do not pass, `Unbound` passes);
* `specs/formal-candidates/answers.md` Q-DLOG-05: an unbound filter variable is rejected at load
  in every rule set.

A verdict is one of five values.  The connectives are a precedence order: `&&` returns its
higher-precedence argument under `Undefined > False > Unknown > Unbound > True`, `||` under
`Undefined > True > Unknown > Unbound > False`.  On `{True, False, Unknown}` these are exactly
Kleene's strong tables; `Undefined` sits above everything in both, which is poisoning.

The spec's table says only that `Unbound` "passes" beside `&&` and `||`; where it meets `Unknown`
it does not say.  The model keeps `Unbound` sticky (it is what `!` does) and lets `Unknown`
outrank it, so a filter that is inconclusive because of a null does not pass on account of an
unrelated unbound branch.  Under Q-DLOG-05 no loaded filter is ever `Unbound`
(`loaded_filter_never_unbound`), so this choice is unobservable for every rule set the loader
accepts.

Headline theorems:

* `kleene_*` — commutativity, associativity, idempotence, absorption, distributivity, De Morgan
  and double negation on `{True, False, Unknown}`, with `True` / `False` the units, and no
  excluded middle (`unknown_or_not_unknown`);
* `undefined_absorbs_*` — `Undefined` absorbs both connectives and `!`;
* `isNull_never_unknown`, `isNull_two_valued` — `is_null` is two-valued;
* `filterPasses_iff` — `filterPasses v ↔ v = True ∨ v = Unbound`;
* `loaded_filter_never_unbound`, `loaded_passes_iff_true` — under Q-DLOG-05, a filter passes
  exactly when it is `True`;
* `collapsing_unbound_breaks_not` — **finding**: if `&&` turns `Unbound` into `True` (as the
  engine's `All` does), then `X` and `X && true` stop being interchangeable under `!`.
-/
namespace FerrosaFormal.Memory.Kleene

inductive Verdict where
  | vtrue
  | vfalse
  | unknown
  | undefined
  | unbound
  deriving DecidableEq, Repr

open Verdict

/-- `&&`: `Undefined` first (poison), then a decisive `False`, then `Unknown`, then `Unbound`. -/
def vand : Verdict → Verdict → Verdict
  | undefined, _ => undefined
  | _, undefined => undefined
  | vfalse, _ => vfalse
  | _, vfalse => vfalse
  | unknown, _ => unknown
  | _, unknown => unknown
  | unbound, _ => unbound
  | _, unbound => unbound
  | vtrue, vtrue => vtrue

/-- `||`: `Undefined` first (poison), then a decisive `True`, then `Unknown`, then `Unbound`. -/
def vor : Verdict → Verdict → Verdict
  | undefined, _ => undefined
  | _, undefined => undefined
  | vtrue, _ => vtrue
  | _, vtrue => vtrue
  | unknown, _ => unknown
  | _, unknown => unknown
  | unbound, _ => unbound
  | _, unbound => unbound
  | vfalse, vfalse => vfalse

/-- `!`: swaps `True` and `False`, keeps the three no-answers. -/
def vnot : Verdict → Verdict
  | vtrue => vfalse
  | vfalse => vtrue
  | v => v

/-- Whether the binding survives the filter. -/
def filterPasses : Verdict → Bool
  | vtrue => Bool.true
  | unbound => Bool.true
  | _ => Bool.false

/-- The three Kleene values. -/
def K3 (v : Verdict) : Prop := v = vtrue ∨ v = vfalse ∨ v = unknown

/-! ## Kleene's laws on `{True, False, Unknown}` -/

theorem kleene_closed_and {a b : Verdict} (ha : K3 a) (hb : K3 b) : K3 (vand a b) := by
  rcases ha with rfl | rfl | rfl <;> rcases hb with rfl | rfl | rfl <;> simp [vand, K3]

theorem kleene_closed_or {a b : Verdict} (ha : K3 a) (hb : K3 b) : K3 (vor a b) := by
  rcases ha with rfl | rfl | rfl <;> rcases hb with rfl | rfl | rfl <;> simp [vor, K3]

theorem kleene_closed_not {a : Verdict} (ha : K3 a) : K3 (vnot a) := by
  rcases ha with rfl | rfl | rfl <;> simp [vnot, K3]

/-- The commutative, associative and idempotent laws hold on all five values. -/
theorem and_comm (a b : Verdict) : vand a b = vand b a := by
  cases a <;> cases b <;> rfl

theorem or_comm (a b : Verdict) : vor a b = vor b a := by
  cases a <;> cases b <;> rfl

theorem and_assoc (a b c : Verdict) : vand (vand a b) c = vand a (vand b c) := by
  cases a <;> cases b <;> cases c <;> rfl

theorem or_assoc (a b c : Verdict) : vor (vor a b) c = vor a (vor b c) := by
  cases a <;> cases b <;> cases c <;> rfl

theorem and_idem (a : Verdict) : vand a a = a := by cases a <;> rfl

theorem or_idem (a : Verdict) : vor a a = a := by cases a <;> rfl

/-- De Morgan and double negation hold on all five values. -/
theorem de_morgan_and (a b : Verdict) : vnot (vand a b) = vor (vnot a) (vnot b) := by
  cases a <;> cases b <;> rfl

theorem de_morgan_or (a b : Verdict) : vnot (vor a b) = vand (vnot a) (vnot b) := by
  cases a <;> cases b <;> rfl

theorem not_not (a : Verdict) : vnot (vnot a) = a := by cases a <;> rfl

/-- `True` and `False` are the units of `&&` and `||`; `False` and `True` annihilate them. -/
theorem kleene_units (a : Verdict) :
    vand vtrue a = a ∧ vor vfalse a = a ∧ vand vfalse a = (if a = undefined then undefined else vfalse) ∧
      vor vtrue a = (if a = undefined then undefined else vtrue) := by
  cases a <;> simp [vand, vor]

theorem kleene_absorb {a b : Verdict} (ha : K3 a) (hb : K3 b) :
    vand a (vor a b) = a ∧ vor a (vand a b) = a := by
  rcases ha with rfl | rfl | rfl <;> rcases hb with rfl | rfl | rfl <;> simp [vand, vor]

theorem kleene_distrib {a b c : Verdict} (ha : K3 a) (hb : K3 b) (hc : K3 c) :
    vand a (vor b c) = vor (vand a b) (vand a c) ∧ vor a (vand b c) = vand (vor a b) (vor a c) := by
  rcases ha with rfl | rfl | rfl <;> rcases hb with rfl | rfl | rfl <;>
    rcases hc with rfl | rfl | rfl <;> simp [vand, vor]

/-- Kleene, not classical: `Unknown || !Unknown` is `Unknown`. -/
theorem unknown_or_not_unknown : vor unknown (vnot unknown) = unknown := rfl

/-- The two discriminating tests of the spec: a null beside a true branch settles… -/
theorem true_or_unknown_is_true : vor vtrue unknown = vtrue ∧ vand vfalse unknown = vfalse := ⟨rfl, rfl⟩

/-- …and `false && unknown` is observable as `False` only through `!`. -/
theorem false_and_unknown_negates_to_true : vnot (vand vfalse unknown) = vtrue := rfl

/-! ## `Undefined` absorbs: errors stay loud -/

theorem undefined_absorbs_and (a : Verdict) : vand undefined a = undefined ∧ vand a undefined = undefined := by
  cases a <;> exact ⟨rfl, rfl⟩

theorem undefined_absorbs_or (a : Verdict) : vor undefined a = undefined ∧ vor a undefined = undefined := by
  cases a <;> exact ⟨rfl, rfl⟩

theorem undefined_absorbs_not : vnot undefined = undefined := rfl

/-- An error beside a true branch still refuses (`an_error_still_poisons_even_beside_a_true_branch`). -/
theorem error_poisons_beside_true : filterPasses (vor vtrue undefined) = Bool.false := rfl

/-- `!` cannot turn an error into a pass, nor a null into a pass. -/
theorem not_never_rescues (v : Verdict) (h : v = undefined ∨ v = unknown) : filterPasses (vnot v) = Bool.false := by
  rcases h with rfl | rfl <;> rfl

/-! ## Passing -/

/-- **`filterPasses v ↔ v = True ∨ v = Unbound`.** -/
theorem filterPasses_iff (v : Verdict) : filterPasses v = Bool.true ↔ v = vtrue ∨ v = unbound := by
  cases v <;> simp [filterPasses]

/-- `WHERE x = NULL` returns no rows: `Unknown` does not pass. -/
theorem unknown_fails : filterPasses unknown = Bool.false := rfl

/-! ## Values, expressions and filters -/

section Filters

variable {α : Type}

/-- What an expression evaluates to. -/
inductive Eval (α : Type) where
  | value (a : α)
  | null
  | undefined
  | unbound

/-- Expressions: constants, `null`, variables, and a binary operation that may fail
    (`none` is an error such as a zero divisor). -/
inductive Expr (α : Type) where
  | const (a : α)
  | null
  | var (x : Nat)
  | op (f : α → α → Option α) (l r : Expr α)

/-- Filters: a comparison, `is_null`, and the connectives. -/
inductive Filter (α : Type) where
  | cmp (rel : α → α → Bool) (l r : Expr α)
  | isNull (e : Expr α)
  | and (f g : Filter α)
  | or (f g : Filter α)
  | not (f : Filter α)

def Expr.vars : Expr α → List Nat
  | .const _ => []
  | .null => []
  | .var x => [x]
  | .op _ l r => l.vars ++ r.vars

def Filter.vars : Filter α → List Nat
  | .cmp _ l r => l.vars ++ r.vars
  | .isNull e => e.vars
  | .and f g => f.vars ++ g.vars
  | .or f g => f.vars ++ g.vars
  | .not f => f.vars

/-- Item 1: an error outranks a null, and a null outranks "not yet bound" (`null + 1` is null). -/
def evalE (b : Nat → Option α) : Expr α → Eval α
  | .const a => .value a
  | .null => .null
  | .var x => match b x with
    | some a => .value a
    | none => .unbound
  | .op f l r =>
      match evalE b l, evalE b r with
      | .undefined, _ => .undefined
      | _, .undefined => .undefined
      | .null, _ => .null
      | _, .null => .null
      | .value x, .value y => match f x y with
        | some v => .value v
        | none => .undefined
      | _, _ => .unbound

/-- Item 2: comparing to null is `Unknown`; an error outranks it. Item 3: `is_null`. -/
def evalF (b : Nat → Option α) : Filter α → Verdict
  | .cmp rel l r =>
      match evalE b l, evalE b r with
      | .value x, .value y => if rel x y then vtrue else vfalse
      | .undefined, _ => undefined
      | _, .undefined => undefined
      | .null, _ => unknown
      | _, .null => unknown
      | _, _ => unbound
  | .isNull e =>
      match evalE b e with
      | .null => vtrue
      | .value _ => vfalse
      | .undefined => undefined
      | .unbound => unbound
  | .and f g => vand (evalF b f) (evalF b g)
  | .or f g => vor (evalF b f) (evalF b g)
  | .not f => vnot (evalF b f)

/-- **`is_null` is never `Unknown`.** -/
theorem isNull_never_unknown (b : Nat → Option α) (e : Expr α) : evalF b (.isNull e) ≠ unknown := by
  simp only [evalF]
  cases evalE b e <;> simp

/-- **`is_null` is two-valued** on a defined, bound expression. -/
theorem isNull_two_valued (b : Nat → Option α) (e : Expr α)
    (h : evalE b e ≠ .undefined) (hb : evalE b e ≠ .unbound) :
    evalF b (.isNull e) = vtrue ∨ evalF b (.isNull e) = vfalse := by
  simp only [evalF]
  cases hv : evalE b e <;> simp_all

/-- A comparison to null is `Unknown`, never true and never false. -/
theorem cmp_null_unknown (b : Nat → Option α) (rel : α → α → Bool) (a : α) :
    evalF b (.cmp rel (.const a) .null) = unknown := rfl

/-- Null propagates through an operation instead of being an error. -/
theorem null_propagates (b : Nat → Option α) (f : α → α → Option α) (a : α) :
    evalE b (.op f .null (.const a)) = .null := rfl

theorem evalE_bound (b : Nat → Option α) :
    ∀ e : Expr α, (∀ x ∈ e.vars, (b x).isSome = Bool.true) →
      evalE b e = .unbound → False
  | .const _, _, h => by simp [evalE] at h
  | .null, _, h => by simp [evalE] at h
  | .var x, hv, h => by
      have := hv x (by simp [Expr.vars])
      simp only [evalE] at h
      cases hb : b x with
      | none => simp [hb] at this
      | some a => simp [hb] at h
  | .op f l r, hv, h => by
      have hl := evalE_bound b l (fun x hx => hv x (List.mem_append_left _ hx))
      have hr := evalE_bound b r (fun x hx => hv x (List.mem_append_right _ hx))
      simp only [evalE] at h
      cases hel : evalE b l <;> cases her : evalE b r <;> simp_all <;> split at h <;> simp_all

theorem vand_ne_unbound {a b : Verdict} (ha : a ≠ unbound) (hb : b ≠ unbound) : vand a b ≠ unbound := by
  cases a <;> cases b <;> simp_all [vand]

theorem vor_ne_unbound {a b : Verdict} (ha : a ≠ unbound) (hb : b ≠ unbound) : vor a b ≠ unbound := by
  cases a <;> cases b <;> simp_all [vor]

/-- **Q-DLOG-05: a loaded filter is never `Unbound`.**  The loader rejects a filter that names a
    variable the body does not bind, so under every binding the evaluator meets, every variable
    is bound and no verdict is `Unbound`. -/
theorem loaded_filter_never_unbound (b : Nat → Option α) :
    ∀ f : Filter α, (∀ x ∈ f.vars, (b x).isSome = Bool.true) → evalF b f ≠ unbound
  | .cmp rel l r, hv => by
      have hl := evalE_bound b l (fun x hx => hv x (List.mem_append_left _ hx))
      have hr := evalE_bound b r (fun x hx => hv x (List.mem_append_right _ hx))
      simp only [evalF]
      cases hel : evalE b l <;> cases her : evalE b r <;> simp_all <;> split <;> simp
  | .isNull e, hv => by
      have he := evalE_bound b e hv
      simp only [evalF]
      cases hee : evalE b e <;> simp_all
  | .and f g, hv => vand_ne_unbound
      (loaded_filter_never_unbound b f (fun x hx => hv x (List.mem_append_left _ hx)))
      (loaded_filter_never_unbound b g (fun x hx => hv x (List.mem_append_right _ hx)))
  | .or f g, hv => vor_ne_unbound
      (loaded_filter_never_unbound b f (fun x hx => hv x (List.mem_append_left _ hx)))
      (loaded_filter_never_unbound b g (fun x hx => hv x (List.mem_append_right _ hx)))
  | .not f, hv => by
      have := loaded_filter_never_unbound b f hv
      simp only [evalF]
      cases h : evalF b f <;> simp_all [vnot]

/-- **For a loaded filter, passing is being `True`.** The legacy `Unbound` pass is unreachable. -/
theorem loaded_passes_iff_true (b : Nat → Option α) (f : Filter α)
    (hv : ∀ x ∈ f.vars, (b x).isSome = Bool.true) :
    filterPasses (evalF b f) = Bool.true ↔ evalF b f = vtrue := by
  rw [filterPasses_iff]
  have := loaded_filter_never_unbound b f hv
  constructor
  · rintro (h | h)
    · exact h
    · exact absurd h this
  · exact .inl

end Filters

/-! ## Finding: collapsing `Unbound` into `True` is not compositional -/

/-- **Finding.**  Any `&&` that turns `Unbound && True` into `True` makes `X` and `X && true`
    disagree under `!`: `!X` passes (`!` keeps `Unbound`, which passes), `!(X && true)` does not.
    The engine's `All` does this; the spec table is consistent only with a sticky `Unbound`, and
    Q-DLOG-05 makes the question moot only once unbound filter variables are rejected at load. -/
theorem collapsing_unbound_breaks_not (and' : Verdict → Verdict → Verdict)
    (hcollapse : and' unbound vtrue = vtrue) :
    filterPasses (vnot unbound) = Bool.true ∧ filterPasses (vnot (and' unbound vtrue)) = Bool.false := by
  rw [hcollapse]
  exact ⟨rfl, rfl⟩

/-- The sticky `&&` of this model keeps them interchangeable. -/
example : vnot (vand unbound vtrue) = vnot unbound := rfl

/-! ## Non-vacuity -/

example : K3 vtrue ∧ K3 vfalse ∧ K3 unknown := ⟨.inl rfl, .inr (.inl rfl), .inr (.inr rfl)⟩
example : filterPasses (evalF (fun _ => (none : Option Nat)) (.cmp (· < ·) (.var 0) (.const 5))) = Bool.true := rfl
example : filterPasses (evalF (fun _ => some (3 : Nat)) (.cmp (· < ·) (.var 0) (.const 5))) = Bool.true := rfl
example : filterPasses (evalF (fun _ => some (7 : Nat)) (.cmp (· < ·) (.var 0) (.const 5))) = Bool.false := rfl
example : evalF (fun _ => (none : Option Nat)) (.isNull .null) = vtrue := rfl
example : evalF (fun _ => some (1 : Nat)) (.isNull (.var 0)) = vfalse := rfl
/-- A zero divisor beside a true branch refuses; a null beside a true branch passes. -/
example : filterPasses (evalF (fun _ => some (1 : Nat))
    (.or (.cmp (· < ·) (.const 0) (.const 1)) (.cmp (· < ·) (.op (fun _ _ => none) (.var 0) (.const 0)) (.const 1)))) = Bool.false := rfl
example : filterPasses (evalF (fun _ => some (1 : Nat))
    (.or (.cmp (· < ·) (.const 0) (.const 1)) (.cmp (· < ·) .null (.const 1)))) = Bool.true := rfl

end FerrosaFormal.Memory.Kleene
