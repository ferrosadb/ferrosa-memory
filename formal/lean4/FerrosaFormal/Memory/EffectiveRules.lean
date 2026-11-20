import FerrosaFormal.Foundations.Datalog
import FerrosaFoundations.ApprovalLedger
import FerrosaFoundations.Noninterference

/-!
# MEM-06 — The effective rule set

Every evaluation entry point evaluates one program: the built-in rules, the rules the approval
ledger authorizes, and — for a preview only — the drafts the caller named.  Unapproved rules
never reach a non-preview result.

Sources:

* `specs/expert-system-knowledge-plane.md` §4 (the approval store gates the effective rule set)
  and the threat model (ES-T2, ES-E1);
* `specs/formal-candidates/answers.md` (binding): Q-LIFE-10 (drafts are preview-only and never
  cached), Q-LIFE-08 (approvals pin a version), Q-LIFE-01..03 and F-1 (only people approve);
* F-03 (`FerrosaFormal.Foundations.Datalog`): the evaluator, its loader and its perfect-model
  semantics;
* F-09 (`FerrosaFoundations.ApprovalLedger`) and F-10 (`FerrosaFoundations.Noninterference`),
  imported, not restated.

What is modelled:

* **Registry.**  A list of rule entries, each an id, a version and its rules, beside the
  approval ledger.  An entry is in the authorized term exactly when F-09's `authorized` holds
  for its id and version under the mode.
* **Entry points.**  `EntryPoint` names the evaluation surfaces (derived-fact query, recursive
  explore, promotion, share, tag access, dream and preview).  Every one goes through
  `evaluate`, which runs F-03's `run` on `effective`.
* **Drafts.**  The draft term is the unauthorized entries whose ids the request names, and it
  is present only when the entry point is `preview`.  The cache stores non-preview results
  only.

Not modelled: rule-body parsing (the code parses rule text; a parse failure is a code gap, not a
model case), and which code paths call the effective-rule loader (a code question).
-/

namespace FerrosaFormal.Memory.EffectiveRules

open FerrosaFormal.Foundations.Datalog
open FerrosaFoundations.WorkspacePolicy
open FerrosaFoundations.ApprovalLedger (Ledger Mode Entry append authorized relevant
  other_version_irrelevant authorized_needs_human)

variable {P C : Type}

/-! ## Registry, requests and the effective program -/

/-- A registered rule: an id, the exact version the ledger pins, and its rules. -/
structure RegEntry (P C : Type) where
  id : Nat
  version : Nat
  rules : List (Rule P C)

structure Registry (P C : Type) where
  entries : List (RegEntry P C)
  ledger : Ledger

/-- The evaluation entry points. -/
inductive EntryPoint where
  | queryDerived | recursiveExplore | promotion | share | tagAccess | dream | preview
  deriving DecidableEq, Repr

structure Request where
  ep : EntryPoint
  /-- The draft ids the caller explicitly asked to preview. -/
  drafts : List Nat

def isAuth (m : Mode) (L : Ledger) (e : RegEntry P C) : Bool := authorized L e.id e.version m

/-- The authorized term: the rules of every entry whose exact version F-09 authorizes. -/
def authorizedRules (m : Mode) (R : Registry P C) : List (Rule P C) :=
  (R.entries.filter (isAuth m R.ledger)).flatMap (·.rules)

/-- The draft term: unauthorized entries the request names. -/
def draftRules (m : Mode) (R : Registry P C) (ids : List Nat) : List (Rule P C) :=
  (R.entries.filter fun e => !isAuth m R.ledger e && ids.contains e.id).flatMap (·.rules)

/-- **The effective program**: `builtins ∪ authorized ∪ explicitlyRequestedDrafts`, the last
    only for a preview. -/
def effective (b : List (Rule P C)) (m : Mode) (R : Registry P C) (q : Request) :
    List (Rule P C) :=
  b ++ authorizedRules m R ++ (if q.ep = .preview then draftRules m R q.drafts else [])

variable [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P]

/-- Every entry point evaluates through F-03's loader and evaluator on the effective program. -/
def evaluate (b : List (Rule P C)) (m : Mode) (R : Registry P C) (q : Request) (fuel : Nat)
    (edb : List (GAtom P C)) : Except LoadError (List (GAtom P C) × Truncation.Completeness) :=
  run (effective b m R q) fuel edb

/-! ## Every entry point, one program -/

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
theorem non_preview_effective (b : List (Rule P C)) (m : Mode) (R : Registry P C) {q : Request}
    (hq : q.ep ≠ .preview) : effective b m R q = b ++ authorizedRules m R := by
  simp [effective, hq]

/-- **Every non-preview entry point evaluates the same program**: which surface asked, and any
    draft ids it named, make no difference. -/
theorem entry_points_agree (b : List (Rule P C)) (m : Mode) (R : Registry P C) {q q' : Request}
    (hq : q.ep ≠ .preview) (hq' : q'.ep ≠ .preview) (fuel : Nat) (edb : List (GAtom P C)) :
    evaluate b m R q fuel edb = evaluate b m R q' fuel edb := by
  simp only [evaluate, non_preview_effective b m R hq, non_preview_effective b m R hq']

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
/-- **Drafts are preview-only** (Q-LIFE-10): every effective rule is a built-in, an authorized
    rule, or a rule of a draft the preview request named. -/
theorem drafts_are_preview_only (b : List (Rule P C)) (m : Mode) (R : Registry P C)
    (q : Request) {r : Rule P C} (hr : r ∈ effective b m R q) :
    r ∈ b ∨ r ∈ authorizedRules m R ∨
      (q.ep = .preview ∧ ∃ e ∈ R.entries, isAuth m R.ledger e = false ∧ e.id ∈ q.drafts ∧
        r ∈ e.rules) := by
  simp only [effective, List.mem_append] at hr
  rcases hr with (hb | ha) | hd
  · exact .inl hb
  · exact .inr (.inl ha)
  · by_cases hp : q.ep = .preview
    · simp only [hp, ↓reduceIte, draftRules, List.mem_flatMap, List.mem_filter, Bool.and_eq_true,
        Bool.not_eq_true', List.contains_iff_mem] at hd
      obtain ⟨e, ⟨he, hna, hid⟩, hre⟩ := hd
      exact .inr (.inr ⟨hp, e, he, hna, hid, hre⟩)
    · simp [hp] at hd

/-- **A settled result is the perfect model of the effective program** (F-03). -/
theorem evaluate_settled_is_perfect (b : List (Rule P C)) (m : Mode) (R : Registry P C)
    (q : Request) {fuel : Nat} {edb F : List (GAtom P C)}
    (h : evaluate b m R q fuel edb = .ok (F, .settled)) :
    ∃ s, load (effective b m R q) = .ok s ∧
      toFacts F = perfectModel (effective b m R q) s (toFacts edb) :=
  run_settled_is_perfect h

/-- **A truncated result is sound for the effective program** (F-03). -/
theorem evaluate_is_sound (b : List (Rule P C)) (m : Mode) (R : Registry P C) (q : Request)
    {fuel : Nat} {edb F : List (GAtom P C)} {c : Truncation.Completeness}
    (h : evaluate b m R q fuel edb = .ok (F, c)) :
    ∃ s, load (effective b m R q) = .ok s ∧
      Truncation.Sub (toFacts F) (perfectModel (effective b m R q) s (toFacts edb)) :=
  run_truncated_is_sound h

/-! ## The cache never holds a preview -/

/-- A cached evaluation: the request it answered and its result. -/
def store {α : Type} (c : Option (Request × α)) (q : Request) (res : α) : Option (Request × α) :=
  if q.ep = .preview then c else some (q, res)

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
/-- **Drafts are never cached** (Q-LIFE-10): a store whose entries are all non-preview stays so. -/
theorem store_never_preview {α : Type} {c : Option (Request × α)}
    (hc : ∀ p ∈ c, p.1.ep ≠ .preview) (q : Request) (res : α) :
    ∀ p ∈ store c q res, p.1.ep ≠ .preview := by
  intro p hp
  unfold store at hp
  split at hp
  · exact hc p hp
  · next hq => simp only [Option.mem_def, Option.some.injEq] at hp; subst hp; exact hq

/-! ## Noninterference of unauthorized rules -/

/-- Two registries agree on the authorized term. -/
def AuthAgree (m : Mode) (R₁ R₂ : Registry P C) : Prop := authorizedRules m R₁ = authorizedRules m R₂

/-- **MEM-06 headline**: two registries that agree on their authorized rules give the same
    non-preview output, whatever their drafts, unapproved versions and proposals (F-10). -/
theorem noninterference (b : List (Rule P C)) (m : Mode) {q : Request} (hq : q.ep ≠ .preview)
    (fuel : Nat) (edb : List (GAtom P C)) :
    FerrosaFoundations.Noninterference.NIFun (AuthAgree m) Eq
      (fun R : Registry P C => evaluate b m R q fuel edb) := by
  intro R₁ R₂ h
  simp only [evaluate, non_preview_effective b m _ hq]
  rw [show authorizedRules m R₁ = authorizedRules m R₂ from h]

/-- The same, as an F-10 command over the registry: evaluation writes nothing and its output
    depends only on the authorized term. -/
theorem evaluate_cmd_ni (b : List (Rule P C)) (m : Mode) {q : Request} (hq : q.ep ≠ .preview)
    (fuel : Nat) (edb : List (GAtom P C)) :
    FerrosaFoundations.Noninterference.NI (AuthAgree m)
      (fun R : Registry P C => (R, evaluate b m R q fuel edb)) :=
  fun R₁ R₂ h => ⟨h, noninterference b m hq fuel edb R₁ R₂ h⟩

/-- Proposing a rule: the ledger's single writer records the proposal and the entry is
    registered. -/
def propose (R : Registry P C) (c : AuthCtx) (e : RegEntry P C) : Option (Registry P C) :=
  (append R.ledger c e.id e.version .propose).map fun L => ⟨R.entries ++ [e], L⟩

omit [DecidableEq P] [DecidableEq C] [Enum C] [Inhabited C] [Enum P] in
/-- **An agent's draft is unobservable**: an agent proposing a rule under a fresh id leaves the
    authorized term unchanged, so (by `noninterference`) every non-preview result too.  The
    hypothesis on the level is F-09's `authorized_needs_human` premise. -/
theorem agent_draft_unobservable (m : Mode) (R : Registry P C) (c : AuthCtx) (e : RegEntry P C)
    (hk : c.kind = .agent) (hfe : ∀ x ∈ R.entries, x.id ≠ e.id)
    (hfl : ∀ x ∈ R.ledger, x.artifact ≠ e.id)
    (hl : m.policy.level m.cls ≠ .none ∨ m.policy.noneNeedsHuman = true)
    {R' : Registry P C} (h : propose R c e = some R') : AuthAgree m R R' := by
  simp only [propose] at h
  cases hL : append R.ledger c e.id e.version .propose with
  | none => rw [hL] at h; cases h
  | some L =>
  rw [hL, Option.map_some, Option.some.injEq] at h
  subst h
  obtain ⟨p, rfl, hpc, hpa, hpv, _, _⟩ := FerrosaFoundations.ApprovalLedger.append_only hL
  have hold : ∀ x ∈ R.entries, isAuth m (R.ledger ++ [p]) x = isAuth m R.ledger x := by
    intro x hx
    exact other_version_irrelevant R.ledger p m (.inl (fun h => hfe x hx (h ▸ hpa)))
  have hnew : isAuth m (R.ledger ++ [p]) e = false := by
    cases ha : isAuth m (R.ledger ++ [p]) e
    · rfl
    · obtain ⟨y, hy, hyk, _⟩ := authorized_needs_human _ _ _ m hl ha
      have hrel : relevant (R.ledger ++ [p]) e.id e.version = [p] := by
        simp only [relevant, List.filter_append]
        rw [List.filter_eq_nil_iff.mpr (fun x hx => by simp [hfl x hx])]
        simp [hpa, hpv]
      rw [hrel, List.mem_singleton] at hy
      subst hy
      rw [hpc, hk] at hyk
      cases hyk
  show (R.entries.filter (isAuth m R.ledger)).flatMap (·.rules) =
    ((R.entries ++ [e]).filter (isAuth m (R.ledger ++ [p]))).flatMap (·.rules)
  rw [List.filter_append, List.filter_congr hold]
  simp [hnew]

/-! ## Non-vacuity

F-03's example program: `denied(X) :- deny(X)` is built in; the draft `visible(X) :- node(X),
not denied(X)` is entry 5 version 1, proposed by an agent.
-/

section Example

open Example
open FerrosaFoundations.ApprovalLedger (pA pB agent kmode)

def draft : RegEntry Pr (Fin 3) := ⟨5, 1, [visibleRule]⟩

def proposed : Registry Pr (Fin 3) := ⟨[draft], [⟨5, 1, .proposed, agent, 0⟩]⟩

def approvedReg : Registry Pr (Fin 3) :=
  ⟨[draft], [⟨5, 1, .proposed, agent, 0⟩, ⟨5, 1, .approved, pA, 1⟩, ⟨5, 1, .approved, pB, 2⟩]⟩

/-- A version-2 approval does not authorize version 1. -/
def otherVersion : Registry Pr (Fin 3) :=
  ⟨[draft], [⟨5, 1, .proposed, agent, 0⟩, ⟨5, 2, .approved, pA, 1⟩, ⟨5, 2, .approved, pB, 2⟩]⟩

def bi : List (Rule Pr (Fin 3)) := [deniedRule]

/-- The proposed draft does not reach a derived-fact query, even when the query names it… -/
example : outcome (evaluate bi kmode proposed ⟨.queryDerived, [5]⟩ 20 edb0) ⟨.visible, [0]⟩ =
    some (false, .settled) := by decide +kernel

/-- …but a preview naming it sees it… -/
example : outcome (evaluate bi kmode proposed ⟨.preview, [5]⟩ 20 edb0) ⟨.visible, [0]⟩ =
    some (true, .settled) := by decide +kernel

/-- …a preview not naming it does not… -/
example : outcome (evaluate bi kmode proposed ⟨.preview, []⟩ 20 edb0) ⟨.visible, [0]⟩ =
    some (false, .settled) := by decide +kernel

/-- …two people's approval of its exact version puts it in every entry point… -/
example : outcome (evaluate bi kmode approvedReg ⟨.dream, []⟩ 20 edb0) ⟨.visible, [0]⟩ =
    some (true, .settled) := by decide +kernel

/-- …and approvals of another version do not. -/
example : outcome (evaluate bi kmode otherVersion ⟨.promotion, []⟩ 20 edb0) ⟨.visible, [0]⟩ =
    some (false, .settled) := by decide +kernel

/-- The agent's proposal is a real `propose` step (non-vacuity of `agent_draft_unobservable`). -/
example : (propose (⟨[], []⟩ : Registry Pr (Fin 3)) agent draft).map (·.ledger) =
    some proposed.ledger := by decide +kernel

example : AuthAgree kmode (⟨[], []⟩ : Registry Pr (Fin 3)) proposed := by
  have h : (authorizedRules kmode proposed).isEmpty = true := by decide +kernel
  show authorizedRules kmode ⟨[], []⟩ = authorizedRules kmode proposed
  rw [List.isEmpty_iff.mp h]
  rfl

/-- Non-vacuity of `noninterference`: the registries differ, the authorized terms agree. -/
example : ¬ AuthAgree kmode proposed approvedReg := by
  have h₁ : (authorizedRules kmode proposed).length = 0 := by decide +kernel
  have h₂ : (authorizedRules kmode approvedReg).length = 1 := by decide +kernel
  intro h
  have := congrArg List.length h
  omega

end Example

end FerrosaFormal.Memory.EffectiveRules
