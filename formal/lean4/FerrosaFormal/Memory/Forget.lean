import FerrosaFoundations.AtomicPublish

/-!
# MEM-01 — forget leaves no dangling reference; MEM-02 — forget converges

Sources:
* `ferrosa-memory/specs/todo/feat-forget-memory.md`: URS-FORGET-009 (every edge in both
  directions, every edge type, every temporal link, dispositioned **atomically** with the item),
  "Referential integrity", "Atomicity strategy" (prefer Accord, journal backstop, derived and
  materialised data invalidated too) and T-FORGET-011 and T-FORGET-012;
* `specs/formal-candidates/answers.md` (binding):
  - Q-RET-01 — retract soft-marks **every** edge family, the legacy `CO_OCCURS`, `MENTIONED_IN`
    and `SUPERSEDES` included, and `restore ∘ retract = id` holds exactly (MEM-04, in
    `Retention.lean`);
  - Q-RET-02 / -03 — every store is cleared synchronously, in the same unit as the item, so MEM-01
    is an invariant at every step;
  - Q-RET-04 / -05 — the forget is one Accord transaction where possible; where the keys span
    Accord domains the journal is the fallback, it always rolls forward, and the journal row is
    the commitment point.

## The store

Items are `live m` (`m` is the memory-ladder state), `retracted prior until`, or `deleted`.
Every row that names an item is a `Ref`: an edge of any type and either direction, a temporal
link, or a derived row (materialised edge, derived cache, warmth, PageRank, promoted predicate).
The family type `F` is a **parameter**, so every theorem holds for every family, including
families added later.  A ref lists the items it names (`ends`) and the retracted items that
soft-mark it (`marks`); it is live iff no item marks it.

## MEM-01 headline theorems

* `retract_no_live_reference`, `hard_no_reference` — after a confirmed forget no live ref names
  the item, and the invariant `Inv` (every non-live endpoint marks its ref; only retracted items
  mark) is preserved; `Inv.noDangling` turns `Inv` into "no live ref names a non-live item".
* `retract_every_step`, `hard_every_step` — the safety property holds after every step of the
  unit, not only at its end (Q-RET-02), because refs are dispositioned before the item.
* `item_first_dangles` — necessity: dispositioning the item first exposes a live ref to a
  retracted item between the two steps.
* `legacy_family_left_live_dangles` — the GAP-01 shape: a retract that marks only typed edges
  leaves a live legacy edge naming the retracted item.

## MEM-02 headline theorems (section `Journal`, generic over the store and the unit)

* `accord_pre_or_post` — the Accord path: one transaction, so the outcome is the pre- or the
  post-state (Accord's atomicity is the premise; there is no Accord model to import yet).
* `forget_converges` — the journal path on F-05: after a crash at any step of the forget, under
  any adversary, followed by any number of crashed sweeps and one completed sweep, the store is
  the pre- or the post-forget state, and the journal is gone.
* `committed_rolls_forward` — once the journal is durable (the publication's directory fsync has
  returned) the outcome is always the post-state: the journal row is the commitment point.
* `sweep_idempotent`, `sweep_decodes` — a second sweep changes nothing; a reachable journal always
  decodes, so the undecodable branch (GAP-02's shape) is unreachable.
* `forget_journal_converges` — the instance for the forget unit of this file.
* `sweep_on_volatile_journal_diverges` — necessity of the sweep's first step: a sweep that acts on
  a journal entry that is not yet durable can leave a state that is neither pre nor post.

## The code as fixed (`fix/newuser-forget-durability`)

* `fixed_recovery_rolls_forward` — from every crash point of the retract unit, recovery from the
  journal (which records each target's prior state before the first write) lands exactly on the
  post-state, derived rows included, even where the retraction row already exists.
* `fixed_legacy_journal_never_records_unavailable` — a journal without prior states either
  finishes with the true prior state or refuses and stays pending; never `Unavailable`.
* `fixed_roll_idempotent`, `fixed_roll_never_duplicates`, `fixed_undecodable_stays_pending`.
* Pre-fix counterexamples: `prefix_recovery_records_unavailable_as_prior`,
  `prefix_guarded_recovery_leaves_derived_live`, `prefix_undecodable_marked_done`.
-/

namespace FerrosaFormal.Memory.Forget

abbrev Item := Nat

/-- Item lifecycle. -/
inductive St where
  | live (m : Nat)
  | retracted (prior : Nat) (restorableUntil : Nat)
  | deleted
  deriving DecidableEq, Repr

def St.isLive : St → Bool
  | .live _ => true
  | _ => false

def St.isRetracted : St → Bool
  | .retracted _ _ => true
  | _ => false

/-- A row that names items: an edge, a temporal link or a derived row, of family `fam`. -/
structure Ref (F : Type) where
  fam : F
  ends : List Item
  marks : List Item
  deriving DecidableEq, Repr

def Ref.live {F : Type} (r : Ref F) : Bool := r.marks.isEmpty

structure Store (F : Type) where
  st : Item → St
  refs : List (Ref F)

variable {F : Type}

def setSt (x : Item) (v : St) (s : Store F) : Store F :=
  { s with st := fun y => if y = x then v else s.st y }

/-- Soft-mark a ref that names `x` (once). -/
def markRef (x : Item) (r : Ref F) : Ref F :=
  if x ∈ r.ends ∧ x ∉ r.marks then { r with marks := x :: r.marks } else r

def markRefs (x : Item) (s : Store F) : Store F := { s with refs := s.refs.map (markRef x) }

def unmarkRef (x : Item) (r : Ref F) : Ref F := { r with marks := r.marks.filter fun y => decide (y ≠ x) }

def unmarkRefs (x : Item) (s : Store F) : Store F := { s with refs := s.refs.map (unmarkRef x) }

/-- Hard-delete every ref that names `x`. -/
def dropRefs (x : Item) (s : Store F) : Store F :=
  { s with refs := s.refs.filter fun r => decide (x ∉ r.ends) }

/-- Run a list of store updates in order. -/
def runL {D : Type} (d : D) (l : List (D → D)) : D := l.foldl (fun d f => f d) d

@[simp] theorem runL_nil {D : Type} (d : D) : runL d [] = d := rfl
@[simp] theorem runL_cons {D : Type} (d : D) (f : D → D) (l : List (D → D)) :
    runL d (f :: l) = runL (f d) l := rfl

/-- The retract unit: refs first, then the item. -/
def retractSteps (x m u : Nat) : List (Store F → Store F) := [markRefs x, setSt x (.retracted m u)]

/-- The hard unit: refs first, then the item. -/
def hardSteps (x : Item) : List (Store F → Store F) := [dropRefs x, setSt x .deleted]

/-- Retract a live item (refused, i.e. a no-op, on any other state). -/
def retract (x u : Nat) (s : Store F) : Store F :=
  match s.st x with
  | .live m => runL s (retractSteps x m u)
  | _ => s

def hard (x : Item) (s : Store F) : Store F := runL s (hardSteps x)

/-- Restore a retracted item while its window is open: the item first, then its refs. -/
def restore (x now : Nat) (s : Store F) : Store F :=
  match s.st x with
  | .retracted p u => if now < u then unmarkRefs x (setSt x (.live p) s) else s
  | _ => s

/-! ## The invariant -/

/-- Every non-live endpoint marks its ref, and only retracted endpoints mark. -/
structure Inv (s : Store F) : Prop where
  marked : ∀ r ∈ s.refs, ∀ e ∈ r.ends, (s.st e).isLive = false → e ∈ r.marks
  byRetracted : ∀ r ∈ s.refs, ∀ y ∈ r.marks, y ∈ r.ends ∧ (s.st y).isRetracted = true

/-- **MEM-01's safety property**: no live ref names a non-live item. -/
def NoDangling (s : Store F) : Prop :=
  ∀ r ∈ s.refs, r.live = true → ∀ e ∈ r.ends, (s.st e).isLive = true

theorem live_iff {r : Ref F} : r.live = true ↔ r.marks = [] := by
  simp [Ref.live, List.isEmpty_iff]

theorem Inv.noDangling {s : Store F} (h : Inv s) : NoDangling s := by
  intro r hr hl e he
  cases hx : (s.st e).isLive
  · have hm := h.marked r hr e he hx
    rw [live_iff.mp hl] at hm
    exact absurd hm List.not_mem_nil
  · rfl

/-- A deleted item is named by no ref at all. -/
theorem Inv.no_deleted {s : Store F} (h : Inv s) : ∀ r ∈ s.refs, ∀ e ∈ r.ends, s.st e ≠ .deleted := by
  intro r hr e he hd
  have hm := h.marked r hr e he (by rw [hd]; rfl)
  have := (h.byRetracted r hr e hm).2
  rw [hd] at this
  cases this

theorem setSt_st (x : Item) (v : St) (s : Store F) (y : Item) :
    (setSt x v s).st y = if y = x then v else s.st y := rfl

theorem markRef_ends (x : Item) (r : Ref F) : (markRef x r).ends = r.ends := by
  unfold markRef; split <;> rfl

theorem mem_markRef_marks (x y : Item) (r : Ref F) :
    y ∈ (markRef x r).marks ↔ y ∈ r.marks ∨ (y = x ∧ x ∈ r.ends) := by
  unfold markRef
  by_cases h : x ∈ r.ends ∧ x ∉ r.marks
  · rw [ite_eq_left h]
    simp only [List.mem_cons]
    constructor
    · rintro (rfl | hy)
      · exact Or.inr ⟨rfl, h.1⟩
      · exact Or.inl hy
    · rintro (hy | ⟨rfl, _⟩)
      · exact Or.inr hy
      · exact Or.inl rfl
  · rw [ite_eq_right h]
    constructor
    · exact Or.inl
    · rintro (hy | ⟨rfl, he⟩)
      · exact hy
      · exact Classical.byContradiction fun hn => h ⟨he, hn⟩

theorem markRef_of_not {x : Item} {r : Ref F} (h : ¬ (x ∈ r.ends ∧ x ∉ r.marks)) :
    markRef x r = r := by
  unfold markRef; exact ite_eq_right h

theorem markRef_idem (x : Item) (r : Ref F) : markRef x (markRef x r) = markRef x r := by
  by_cases h : x ∈ r.ends ∧ x ∉ r.marks
  · apply markRef_of_not
    rintro ⟨-, hn⟩
    exact hn ((mem_markRef_marks x x r).mpr (Or.inr ⟨rfl, h.1⟩))
  · rw [markRef_of_not h, markRef_of_not h]

/-- A live ref after marking was live before. -/
theorem live_of_markRef {x : Item} {r : Ref F} (h : (markRef x r).live = true) : r.live = true := by
  rw [live_iff] at h ⊢
  cases hm : r.marks with
  | nil => rfl
  | cons y ys =>
    have : y ∈ (markRef x r).marks := (mem_markRef_marks x y r).mpr (Or.inl (by rw [hm]; exact List.mem_cons_self ..))
    rw [h] at this
    exact absurd this List.not_mem_nil

/-! ## MEM-01: preservation -/

/-- **Retract preserves the invariant, and afterwards no live ref names the item.** -/
theorem retract_no_live_reference {s : Store F} {x m : Nat} (hs : Inv s) (hx : s.st x = .live m)
    (u : Nat) :
    Inv (retract x u s) ∧ ∀ r ∈ (retract x u s).refs, x ∈ r.ends → r.live = false := by
  have hret : retract x u s = setSt x (.retracted m u) (markRefs x s) := by
    simp [retract, hx, retractSteps]
  have hinv : Inv (retract x u s) := by
    rw [hret]
    refine ⟨?_, ?_⟩
    · intro r' hr' e he hl
      simp only [setSt, markRefs, List.mem_map] at hr' hl
      obtain ⟨r, hr, rfl⟩ := hr'
      rw [markRef_ends] at he
      rw [mem_markRef_marks]
      by_cases hex : e = x
      · subst hex; exact Or.inr ⟨rfl, he⟩
      · rw [ite_eq_right hex] at hl
        exact Or.inl (hs.marked r hr e he hl)
    · intro r' hr' y hy
      simp only [setSt, markRefs, List.mem_map] at hr' ⊢
      obtain ⟨r, hr, rfl⟩ := hr'
      rw [markRef_ends]
      rcases (mem_markRef_marks x y r).mp hy with hy | ⟨rfl, he⟩
      · obtain ⟨he, hrt⟩ := hs.byRetracted r hr y hy
        refine ⟨he, ?_⟩
        by_cases hyx : y = x
        · rw [ite_eq_left hyx]; rfl
        · rw [ite_eq_right hyx]; exact hrt
      · exact ⟨he, by rw [ite_eq_left rfl]; rfl⟩
  refine ⟨hinv, fun r hr he => ?_⟩
  have hm := hinv.marked r hr x he (by rw [hret, setSt_st, ite_eq_left rfl]; rfl)
  cases hr2 : r.live
  · rfl
  · rw [live_iff.mp hr2] at hm; exact absurd hm List.not_mem_nil

/-- **Hard delete preserves the invariant, and afterwards no ref names the item.** -/
theorem hard_no_reference {s : Store F} (hs : Inv s) (x : Item) :
    Inv (hard x s) ∧ ∀ r ∈ (hard x s).refs, x ∉ r.ends := by
  have hh : hard x s = setSt x .deleted (dropRefs x s) := rfl
  have hfr : ∀ r ∈ (hard x s).refs, r ∈ s.refs ∧ x ∉ r.ends := by
    intro r hr
    rw [hh] at hr
    simp only [setSt, dropRefs, List.mem_filter, decide_eq_true_eq] at hr
    exact hr
  refine ⟨⟨?_, ?_⟩, fun r hr => (hfr r hr).2⟩
  · intro r hr e he hl
    obtain ⟨hr0, hxr⟩ := hfr r hr
    have hex : e ≠ x := fun h => hxr (h ▸ he)
    rw [hh, setSt_st, ite_eq_right hex] at hl
    exact hs.marked r hr0 e he hl
  · intro r hr y hy
    obtain ⟨hr0, hxr⟩ := hfr r hr
    obtain ⟨he, hrt⟩ := hs.byRetracted r hr0 y hy
    have hyx : y ≠ x := fun h => hxr (h ▸ he)
    refine ⟨he, ?_⟩
    rw [hh, setSt_st, ite_eq_right hyx]
    exact hrt

/-- **Restore preserves the invariant.** -/
theorem restore_inv {s : Store F} (hs : Inv s) (x now : Nat) : Inv (restore x now s) := by
  unfold restore
  split
  · rename_i p u hx
    split
    · refine ⟨?_, ?_⟩
      · intro r' hr' e he hl
        simp only [unmarkRefs, setSt, List.mem_map] at hr' hl
        obtain ⟨r, hr, rfl⟩ := hr'
        by_cases hex : e = x
        · rw [ite_eq_left hex] at hl; cases hl
        · rw [ite_eq_right hex] at hl
          simp only [unmarkRef, List.mem_filter, decide_eq_true_eq]
          exact ⟨hs.marked r hr e he hl, hex⟩
      · intro r' hr' y hy
        simp only [unmarkRefs, setSt, List.mem_map] at hr' ⊢
        obtain ⟨r, hr, rfl⟩ := hr'
        simp only [unmarkRef, List.mem_filter, decide_eq_true_eq] at hy
        obtain ⟨he, hrt⟩ := hs.byRetracted r hr y hy.1
        exact ⟨he, by rw [ite_eq_right hy.2]; exact hrt⟩
    · exact hs
  · exact hs

/-! ## MEM-01 at every step (Q-RET-02) -/

theorem markRefs_noDangling {s : Store F} (h : NoDangling s) (x : Item) :
    NoDangling (markRefs x s) := by
  intro r' hr' hl e he
  simp only [markRefs, List.mem_map] at hr'
  obtain ⟨r, hr, rfl⟩ := hr'
  rw [markRef_ends] at he
  exact h r hr (live_of_markRef hl) e he

theorem dropRefs_noDangling {s : Store F} (h : NoDangling s) (x : Item) :
    NoDangling (dropRefs x s) := by
  intro r hr hl e he
  simp only [dropRefs, List.mem_filter] at hr
  exact h r hr.1 hl e he

/-- **Every intermediate state of the retract unit has no dangling reference.** -/
theorem retract_every_step {s : Store F} {x m : Nat} (hs : Inv s) (hx : s.st x = .live m) (u k : Nat) :
    NoDangling (runL s ((retractSteps x m u).take k)) := by
  match k with
  | 0 => exact hs.noDangling
  | 1 => exact markRefs_noDangling hs.noDangling x
  | k + 2 =>
    have hfull : runL s ((retractSteps x m u).take (k + 2)) = retract x u s := by
      simp [retract, hx, retractSteps]
    rw [hfull]
    exact (retract_no_live_reference hs hx u).1.noDangling

/-- **Every intermediate state of the hard unit has no dangling reference.** -/
theorem hard_every_step {s : Store F} (hs : Inv s) (x k : Nat) :
    NoDangling (runL s ((hardSteps x).take k)) := by
  match k with
  | 0 => exact hs.noDangling
  | 1 => exact dropRefs_noDangling hs.noDangling x
  | k + 2 =>
    have hfull : runL s ((hardSteps x).take (k + 2)) = hard x s := by
      simp [hard, hardSteps]
    rw [hfull]
    exact (hard_no_reference hs x).1.noDangling

/-! ## Counterexamples -/

/-- Concrete edge families for the examples. -/
inductive Fam where
  | typed
  | coOccurs
  | mentionedIn
  | foldedInto
  | supersedes
  | temporal
  | derived
  deriving DecidableEq, Repr

/-- Item 0 and item 1 are live; a typed edge and a legacy `CO_OCCURS` edge join them, and a
    derived row names item 0. -/
def ex0 : Store Fam where
  st _ := .live 3
  refs := [⟨.typed, [0, 1], []⟩, ⟨.coOccurs, [1, 0], []⟩, ⟨.derived, [0], []⟩]

theorem ex0_inv : Inv ex0 := by
  refine ⟨?_, ?_⟩
  · intro r _ e _ hl; simp [ex0, St.isLive] at hl
  · intro r hr y hy; simp [ex0] at hr; rcases hr with rfl | rfl | rfl <;> simp at hy

/-- Non-vacuity for MEM-01: retracting item 0 leaves every ref naming it marked, and the
    hypotheses of `retract_no_live_reference` hold. -/
example : (retract 0 10 ex0).refs.all (fun r => !(0 ∈ r.ends) || !r.live) = true := by decide
example : Inv (retract 0 10 ex0) := (retract_no_live_reference ex0_inv rfl 10).1
example : (hard 0 ex0).refs = [] := by decide

/-- **Necessity of the order**: dispositioning the item before its refs exposes, between the two
    steps, a live ref that names a retracted item. -/
theorem item_first_dangles :
    ¬ NoDangling (runL ex0 [setSt 0 (.retracted 3 10)]) := by
  intro h
  have := h ⟨.typed, [0, 1], []⟩ (by decide) rfl 0 (by decide)
  simp [runL, setSt, St.isLive] at this

/-- The GAP-01 shape: a retract that soft-marks only the typed family. -/
def retractTypedOnly (x u : Nat) (s : Store Fam) : Store Fam :=
  match s.st x with
  | .live m => setSt x (.retracted m u)
      { s with refs := s.refs.map fun r => if r.fam = .typed then markRef x r else r }
  | _ => s

/-- **GAP-01 as a failed theorem**: the legacy `CO_OCCURS` edge stays live and names the
    retracted item, so the result is not `NoDangling`. -/
theorem legacy_family_left_live_dangles : ¬ NoDangling (retractTypedOnly 0 10 ex0) := by
  intro h
  have := h ⟨.coOccurs, [1, 0], []⟩ (by decide) rfl 0 (by decide)
  simp [retractTypedOnly, ex0, setSt, St.isLive] at this

/-! ## MEM-02: the forget converges

### The Accord path (Q-RET-04: "one Accord transaction where possible") -/

/-- Accord's atomicity, taken as the premise: a transaction commits all of its writes or none. -/
def accordOutcome {D : Type} (committed : Bool) (pre : D) (unit : List (D → D)) : D :=
  if committed then runL pre unit else pre

/-- **The Accord path ends in the pre- or the post-state**, and leaves the sweep nothing to do. -/
theorem accord_pre_or_post {D : Type} (c : Bool) (pre : D) (unit : List (D → D)) :
    accordOutcome c pre unit = pre ∨ accordOutcome c pre unit = runL pre unit := by
  unfold accordOutcome; cases c <;> simp

/-! ### Redo after a partial run -/

/-- Running the whole unit after any prefix of it equals running it once.  This is what lets a
    sweep roll a journal forward without knowing how far the forget got. -/
def Absorbing {D : Type} (l : List (D → D)) : Prop :=
  ∀ (m : Nat) (d : D), runL (runL d (l.take m)) l = runL d l

/-- Two idempotent, commuting writes form an absorbing unit. -/
theorem absorbing_pair {D : Type} (f g : D → D) (hf : ∀ d, f (f d) = f d)
    (hg : ∀ d, g (g d) = g d) (hc : ∀ d, f (g d) = g (f d)) : Absorbing [f, g] := by
  intro m d
  match m with
  | 0 => rfl
  | 1 => simp [hf]
  | m + 2 => simp [hc, hf, hg]

theorem markRefs_idem (x : Item) (s : Store F) : markRefs x (markRefs x s) = markRefs x s := by
  simp [markRefs, List.map_map, Function.comp_def, markRef_idem]

theorem dropRefs_idem (x : Item) (s : Store F) : dropRefs x (dropRefs x s) = dropRefs x s := by
  simp [dropRefs, List.filter_filter]

theorem setSt_idem (x : Item) (v : St) (s : Store F) : setSt x v (setSt x v s) = setSt x v s := by
  cases s
  simp only [setSt, Store.mk.injEq, and_true]
  funext y
  by_cases h : y = x <;> simp [h]

theorem retractSteps_absorbing (x m u : Nat) : Absorbing (retractSteps (F := F) x m u) :=
  absorbing_pair _ _ (markRefs_idem x) (setSt_idem x _) (fun _ => rfl)

theorem hardSteps_absorbing (x : Item) : Absorbing (hardSteps (F := F) x) :=
  absorbing_pair _ _ (dropRefs_idem x) (setSt_idem x _) (fun _ => rfl)

/-! ### The journal path on F-05 -/

section Journal

open FerrosaFoundations.Crash FerrosaFoundations.AtomicPublish

variable {D R : Type}

/-- A step of the combined system: a filesystem operation on the journal, or a store write.  A
    store write is durable once it returns (an acknowledged Ferrosa write); the journal is what a
    crash can lose, under F-05's POSIX minimum. -/
inductive Step (D : Type) where
  | io (o : Op)
  | db (f : D → D)

structure Sys (D : Type) where
  fs : FS
  db : D

def stepS : Sys D → Step D → Sys D
  | s, .io o => { s with fs := exec s.fs o }
  | s, .db f => { s with db := f s.db }

def runS (s : Sys D) (l : List (Step D)) : Sys D := l.foldl stepS s

def crashS (a : Adversary) (s : Sys D) : Sys D := { s with fs := crash a s.fs }

/-- Crash after the first `k` steps. -/
def crashAtS (l : List (Step D)) (k : Nat) (a : Adversary) (s : Sys D) : Sys D :=
  crashS a (runS s (l.take k))

@[simp] theorem runS_nil (s : Sys D) : runS s [] = s := rfl

theorem runS_append (s : Sys D) (a b : List (Step D)) : runS s (a ++ b) = runS (runS s a) b := by
  simp [runS, List.foldl_append]

theorem runS_io (s : Sys D) (ops : List Op) : runS s (ops.map Step.io) = ⟨run s.fs ops, s.db⟩ := by
  induction ops generalizing s with
  | nil => rfl
  | cons o ops ih => exact ih { s with fs := exec s.fs o }

theorem runS_db (s : Sys D) (l : List (D → D)) : runS s (l.map Step.db) = ⟨s.fs, runL s.db l⟩ := by
  induction l generalizing s with
  | nil => rfl
  | cons f l ih => exact ih { s with db := f s.db }

/-- The journal's encoding.  The journal names the unit's record: the targets, the mode, and
    everything the redo needs (the prior state and the restore deadline). -/
structure Codec (R : Type) where
  enc : R → Bytes
  dec : Bytes → Option R
  dec_enc : ∀ r, dec (enc r) = some r

/-- A journal configuration: where the journal lives, its encoding, and the unit a record
    denotes. -/
structure Cfg (D R : Type) where
  jtmp : Path
  jpath : Path
  codec : Codec R
  unit : R → List (D → D)

/-- Marking the journal done: remove it, durably. -/
def endOps (c : Cfg D R) : List Op := [.unlink c.jpath, .fsyncDir c.jpath.dir]

/-- The forget on the journal path: publish the journal (X-08), run the unit, mark it done. -/
def forgetSteps (c : Cfg D R) (n : Nat) (r : R) : List (Step D) :=
  (publishOps n c.jtmp c.jpath (c.codec.enc r)).map Step.io ++
    ((c.unit r).map Step.db ++ (endOps c).map Step.io)

/-- The sweep's plan, decided from what it reads.  A journal it sees is first made durable (the
    directory fsync), then rolled forward and marked done.  An undecodable journal is refused
    (`none`): left in place and reported, never marked done with nothing applied (GAP-02). -/
def sweepPlan (c : Cfg D R) (s : Sys D) : Option (List (Step D)) :=
  match observe s.fs c.jpath with
  | .file b =>
    match c.codec.dec b with
    | some r => some ([Op.fsyncDir c.jpath.dir, .unlink c.jtmp].map Step.io ++
        ((c.unit r).map Step.db ++ (endOps c).map Step.io))
    | none => none
  | _ => some [Step.io (.unlink c.jtmp)]

/-- One completed sweep.  (`sweep_decodes` shows the refusal branch is unreachable.) -/
def sweep (c : Cfg D R) (s : Sys D) : Sys D := runS s ((sweepPlan c s).getD [])

/-- Sweeps that each crash after some prefix of their own plan. -/
def sweeps (c : Cfg D R) : List (Nat × Adversary) → Sys D → Sys D
  | [], s => s
  | (k, a) :: rest, s => sweeps c rest (crashAtS ((sweepPlan c s).getD []) k a s)

/-- What the forget needs of the starting state. -/
structure Hyp (c : Cfg D R) (fs0 : FS) (r : R) : Prop where
  premise : Premise fs0 c.jtmp c.jpath
  /-- No journal is pending at the journal path. -/
  fresh : fs0.ns c.jpath = none
  absorbing : Absorbing (c.unit r)

/-- The reachable states.  `cm` records whether the journal has been made durable. -/
structure JInv (c : Cfg D R) (fs0 : FS) (r : R) (pre : D) (cm : Bool) (s : Sys D) : Prop where
  view : DstView fs0 (c.codec.enc r) c.jpath s.fs
  redo : runL s.db (c.unit r) = runL pre (c.unit r)
  settled : s.fs.ns c.jpath = none ∨ s.fs.dns c.jpath = none →
    s.db = pre ∨ s.db = runL pre (c.unit r)
  unlinked : s.fs.ns c.jpath = none → s.fs.dns c.jpath = some (.file fs0.next) →
    s.db = runL pre (c.unit r)
  cmt : cm = true → s.fs.dns c.jpath = some (.file fs0.next) ∨ s.db = runL pre (c.unit r)

/-! #### The journal's view under each step -/

theorem view_crash {fs0 : FS} {new : Bytes} {dst : Path} {s : FS}
    (h : DstView fs0 new dst s) (a : Adversary) : DstView fs0 new dst (crash a s) := by
  have key : (crash a s).ns dst = s.ns dst ∨ (crash a s).ns dst = s.dns dst := by
    by_cases hk : a.keep dst = true <;> simp [crash, hk]
  have hnd : (crash a s).dns dst = (crash a s).ns dst := rfl
  have hnew : (crash a s).ns dst = some (.file fs0.next) →
      (crash a s).data fs0.next = new ∧ (crash a s).ddata fs0.next = new := by
    intro he
    have hb : s.data fs0.next = new ∧ s.ddata fs0.next = new := by
      rcases key with k | k <;> rw [k] at he
      · exact h.new_ns he
      · exact h.new_dns he
    simp [crash, hb.1, hb.2]
  have hcases : (crash a s).ns dst = fs0.ns dst ∨ (crash a s).ns dst = some (.file fs0.next) := by
    rcases key with k | k <;> rw [k]
    · exact h.ns_cases
    · exact h.dns_cases
  exact ⟨hcases, by rw [hnd]; exact hcases, hnew, by rw [hnd]; exact hnew⟩

theorem view_unlink_dst {fs0 : FS} {new : Bytes} {dst : Path} {s : FS}
    (h : DstView fs0 new dst s) (hf : fs0.ns dst = none) :
    DstView fs0 new dst (exec s (.unlink dst)) := by
  refine ⟨?_, h.dns_cases, ?_, h.new_dns⟩
  · left; simp [exec, hf]
  · intro he; simp [exec] at he

theorem view_unlink_other {fs0 : FS} {new : Bytes} {dst p : Path} {s : FS}
    (h : DstView fs0 new dst s) (hp : dst ≠ p) : DstView fs0 new dst (exec s (.unlink p)) := by
  refine ⟨?_, h.dns_cases, ?_, h.new_dns⟩
  · simpa [exec, hp] using h.ns_cases
  · intro he; simp [exec, hp] at he; exact h.new_ns he

theorem view_fsyncDir {fs0 : FS} {new : Bytes} {dst : Path} {s : FS}
    (h : DstView fs0 new dst s) : DstView fs0 new dst (exec s (.fsyncDir dst.dir)) := by
  refine ⟨h.ns_cases, ?_, h.new_ns, ?_⟩
  · simpa [exec] using h.ns_cases
  · intro he; simp [exec] at he; exact h.new_ns he

/-! #### The invariant under each step -/

variable {c : Cfg D R} {fs0 : FS} {r : R} {pre : D} {cm : Bool}

theorem jinv_crash {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s) (a : Adversary) :
    JInv c fs0 r pre cm (crashS a s) := by
  have hnd : (crashS a s).fs.dns c.jpath = (crashS a s).fs.ns c.jpath := rfl
  have key : (crashS a s).fs.ns c.jpath = s.fs.ns c.jpath ∧ a.keep c.jpath = true ∨
      (crashS a s).fs.ns c.jpath = s.fs.dns c.jpath ∧ a.keep c.jpath = false := by
    cases hk : a.keep c.jpath <;> simp [crashS, crash, hk]
  refine ⟨view_crash hs.view a, hs.redo, ?_, ?_, ?_⟩
  · intro hn
    rw [hnd, or_self] at hn
    rcases key with ⟨k, -⟩ | ⟨k, -⟩ <;> rw [k] at hn
    · exact hs.settled (Or.inl hn)
    · exact hs.settled (Or.inr hn)
  · intro hn hd
    rw [hnd, hn] at hd
    cases hd
  · intro hc
    rcases hs.cmt hc with hd | hp
    · rcases key with ⟨k, -⟩ | ⟨k, -⟩
      · rw [hnd, k]
        rcases hs.view.ns_cases with hn | hn
        · rw [H.fresh] at hn; exact Or.inr (hs.unlinked hn hd)
        · exact Or.inl hn
      · rw [hnd, k]; exact Or.inl hd
    · exact Or.inr hp

theorem jinv_fsyncDir {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s) :
    JInv c fs0 r pre cm { s with fs := exec s.fs (.fsyncDir c.jpath.dir) } := by
  have hd : (exec s.fs (.fsyncDir c.jpath.dir)).dns c.jpath = s.fs.ns c.jpath := by simp [exec]
  have hn : (exec s.fs (.fsyncDir c.jpath.dir)).ns c.jpath = s.fs.ns c.jpath := rfl
  refine ⟨view_fsyncDir hs.view, hs.redo, ?_, ?_, ?_⟩
  · intro h; rw [hd, hn, or_self] at h; exact hs.settled (Or.inl h)
  · intro h1 h2
    have h1' : s.fs.ns c.jpath = none := h1
    have h2' : s.fs.ns c.jpath = some (.file fs0.next) := by rw [← hd]; exact h2
    rw [h1'] at h2'; cases h2'
  · intro hc
    rw [hd]
    rcases hs.cmt hc with h | h
    · rcases hs.view.ns_cases with h' | h'
      · rw [H.fresh] at h'; exact Or.inr (hs.unlinked h' h)
      · exact Or.inl h'
    · exact Or.inr h

theorem jinv_unlink_tmp {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s) :
    JInv c fs0 r pre cm { s with fs := exec s.fs (.unlink c.jtmp) } := by
  have hne : c.jpath ≠ c.jtmp := fun e => H.premise.tmp_ne_dst e.symm
  have hn : (exec s.fs (.unlink c.jtmp)).ns c.jpath = s.fs.ns c.jpath := by simp [exec, hne]
  have hd : (exec s.fs (.unlink c.jtmp)).dns c.jpath = s.fs.dns c.jpath := rfl
  refine ⟨view_unlink_other hs.view hne, hs.redo, ?_, ?_, ?_⟩
  · intro h; dsimp only at h; rw [hn, hd] at h; exact hs.settled h
  · intro h1 h2; dsimp only at h1 h2; rw [hn] at h1; rw [hd] at h2; exact hs.unlinked h1 h2
  · intro h; dsimp only; rw [hd]; exact hs.cmt h

theorem jinv_unlink_dst {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s)
    (hp : s.db = runL pre (c.unit r)) :
    JInv c fs0 r pre cm { s with fs := exec s.fs (.unlink c.jpath) } :=
  ⟨view_unlink_dst hs.view H.fresh, hs.redo, fun _ => Or.inr hp, fun _ _ => hp, fun _ => Or.inr hp⟩

/-- While the journal is durable, any prefix of the unit keeps the invariant: a later full run
    still lands on the post-state (`Absorbing`). -/
theorem jinv_db {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s)
    (hn : s.fs.ns c.jpath = some (.file fs0.next)) (hd : s.fs.dns c.jpath = some (.file fs0.next))
    (j : Nat) : JInv c fs0 r pre cm ⟨s.fs, runL s.db ((c.unit r).take j)⟩ := by
  refine ⟨hs.view, ?_, ?_, ?_, ?_⟩
  · show runL (runL s.db _) _ = _
    rw [H.absorbing]; exact hs.redo
  · intro h; dsimp only at h; rw [hn, hd] at h; simp at h
  · intro h; dsimp only at h; rw [hn] at h; cases h
  · intro _; exact Or.inl hd

/-- The tail shared by the forget and the sweep: the unit, then marking the journal done. -/
theorem jinv_tail {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s)
    (hn : s.fs.ns c.jpath = some (.file fs0.next)) (hd : s.fs.dns c.jpath = some (.file fs0.next))
    (j : Nat) :
    JInv c fs0 r pre cm (runS s (((c.unit r).map Step.db ++ (endOps c).map Step.io).take j)) := by
  rw [List.take_append, runS_append, ← List.map_take, runS_db, List.length_map]
  have h1 := jinv_db H hs hn hd j
  by_cases hj : j ≤ (c.unit r).length
  · rw [show j - (c.unit r).length = 0 by omega]; exact h1
  · have hpost : runL s.db ((c.unit r).take j) = runL pre (c.unit r) := by
      rw [List.take_of_length_le (by omega)]; exact hs.redo
    obtain ⟨i, hi⟩ : ∃ i, j - (c.unit r).length = i + 1 := ⟨j - (c.unit r).length - 1, by omega⟩
    rw [hi]
    have h2 := jinv_unlink_dst H h1 hpost
    cases i with
    | zero => exact h2
    | succ i =>
      have ht : ((endOps c).map (Step.io (D := D))).take (i + 1 + 1) =
          [Step.io (.unlink c.jpath), Step.io (.fsyncDir c.jpath.dir)] := by simp [endOps]
      rw [ht]
      exact jinv_fsyncDir H h2

theorem published (H : Hyp c fs0 r) :
    (run fs0 (publishOps fs0.next c.jtmp c.jpath (c.codec.enc r))).ns c.jpath = some (.file fs0.next) ∧
    (run fs0 (publishOps fs0.next c.jtmp c.jpath (c.codec.enc r))).dns c.jpath =
      some (.file fs0.next) := by
  have htmp := H.premise.tmp_absent
  constructor <;> simp [publishOps, run, exec, htmp]

theorem run_dns_noDir (fs : FS) (ops : List Op) (h : ∀ o ∈ ops, ∀ d, o ≠ .fsyncDir d) :
    (run fs ops).dns = fs.dns := by
  induction ops generalizing fs with
  | nil => rfl
  | cons o ops ih =>
    rw [run_cons, ih _ (fun o' ho' => h o' (List.mem_cons_of_mem _ ho'))]
    have ho := h o (List.mem_cons_self ..)
    cases o with
    | create p => simp only [exec]; split <;> rfl
    | rename src dst => simp only [exec]; split <;> rfl
    | fsyncDir d => exact absurd rfl (ho d)
    | write _ _ => rfl
    | fsync _ => rfl
    | unlink _ => rfl

/-- Every prefix of the journal's publication satisfies the invariant; it is committed once the
    publication's directory fsync has returned. -/
theorem jinv_pub (H : Hyp c fs0 r) (k : Nat) :
    JInv c fs0 r pre (decide (5 ≤ k))
      ⟨run fs0 ((publishOps fs0.next c.jtmp c.jpath (c.codec.enc r)).take k), pre⟩ := by
  have hlen : (publishOps fs0.next c.jtmp c.jpath (c.codec.enc r)).length = 5 := rfl
  obtain ⟨hv, -⟩ := stage fs0 c.jtmp c.jpath (c.codec.enc r) H.premise k
  refine ⟨hv, rfl, fun _ => Or.inl rfl, ?_, ?_⟩
  · intro hn hd
    dsimp only at hn hd
    by_cases hk : k < 5
    · have hsub : ∀ o ∈ (publishOps fs0.next c.jtmp c.jpath (c.codec.enc r)).take k,
          ∀ d, o ≠ .fsyncDir d := by
        intro o ho d
        have ho4 : o ∈ (publishOps fs0.next c.jtmp c.jpath (c.codec.enc r)).take 4 :=
          List.IsPrefix.subset (List.prefix_take_le_iff (by rw [hlen]; omega) |>.mpr (by omega)) ho
        simp [publishOps] at ho4
        rcases ho4 with rfl | rfl | rfl | rfl <;> simp
      rw [run_dns_noDir _ _ hsub, ← H.premise.dst_synced, H.fresh] at hd
      cases hd
    · rw [List.take_of_length_le (by rw [hlen]; omega), (published H).1] at hn
      cases hn
  · intro hc
    have hk : 5 ≤ k := by simpa using hc
    left
    dsimp only
    rw [List.take_of_length_le (by rw [hlen]; omega)]
    exact (published H).2

/-- **Every crash point of the forget is reachable-safe.** -/
theorem jinv_forget (H : Hyp c fs0 r) (k : Nat) :
    JInv c fs0 r pre (decide (5 ≤ k)) (runS ⟨fs0, pre⟩ ((forgetSteps c fs0.next r).take k)) := by
  have hlen : (publishOps fs0.next c.jtmp c.jpath (c.codec.enc r)).length = 5 := rfl
  unfold forgetSteps
  rw [List.take_append, runS_append, ← List.map_take, runS_io, List.length_map, hlen]
  by_cases hk : k ≤ 5
  · rw [show k - 5 = 0 by omega, List.take_zero, runS_nil]
    exact jinv_pub H k
  · have h5 : JInv c fs0 r pre true
        ⟨run fs0 (publishOps fs0.next c.jtmp c.jpath (c.codec.enc r)), pre⟩ := by
      have := jinv_pub (pre := pre) H 5
      rwa [List.take_of_length_le (Nat.le_of_eq hlen)] at this
    rw [List.take_of_length_le (by rw [hlen]; omega), decide_eq_true (by omega : 5 ≤ k)]
    exact jinv_tail H h5 (published H).1 (published H).2 (k - 5)

/-- Under the invariant the sweep sees either no journal, or exactly this journal. -/
theorem sweepPlan_cases {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s) :
    (s.fs.ns c.jpath = none ∧ sweepPlan c s = some [Step.io (.unlink c.jtmp)]) ∨
    (s.fs.ns c.jpath = some (.file fs0.next) ∧
      sweepPlan c s = some ([Op.fsyncDir c.jpath.dir, .unlink c.jtmp].map Step.io ++
        ((c.unit r).map Step.db ++ (endOps c).map Step.io))) := by
  rcases hs.view.ns_cases with h | h
  · rw [H.fresh] at h
    exact Or.inl ⟨h, by simp [sweepPlan, observe, h]⟩
  · have hd := (hs.view.new_ns h).1
    exact Or.inr ⟨h, by simp [sweepPlan, observe, h, hd, c.codec.dec_enc]⟩

/-- **A reachable journal always decodes**, so the sweep's refusal branch is never taken. -/
theorem sweep_decodes {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s) :
    sweepPlan c s ≠ none := by
  rcases sweepPlan_cases H hs with ⟨_, hp⟩ | ⟨_, hp⟩ <;> simp [hp]

/-- **Every crash point of a sweep is reachable-safe.** -/
theorem jinv_sweep_prefix {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s) (k : Nat) :
    JInv c fs0 r pre cm (runS s (((sweepPlan c s).getD []).take k)) := by
  have hne : c.jpath ≠ c.jtmp := fun e => H.premise.tmp_ne_dst e.symm
  rcases sweepPlan_cases H hs with ⟨_, hp⟩ | ⟨hn, hp⟩
  · rw [hp]
    cases k with
    | zero => exact hs
    | succ k =>
      have ht : ([Step.io (Op.unlink c.jtmp)] : List (Step D)).take (k + 1) =
          [Step.io (.unlink c.jtmp)] := by simp
      rw [Option.getD_some, ht]
      exact jinv_unlink_tmp H hs
  · rw [hp, Option.getD_some, List.take_append, runS_append, ← List.map_take, runS_io,
      List.length_map]
    have h1 := jinv_fsyncDir H hs
    have h2 := jinv_unlink_tmp H h1
    match k with
    | 0 => exact hs
    | 1 => exact h1
    | k + 2 =>
      have ht : [Op.fsyncDir c.jpath.dir, Op.unlink c.jtmp].take (k + 2) =
          [Op.fsyncDir c.jpath.dir, Op.unlink c.jtmp] := by simp
      have hl : k + 2 - [Op.fsyncDir c.jpath.dir, Op.unlink c.jtmp].length = k := by simp
      rw [ht, hl]
      have hn2 : (exec (exec s.fs (.fsyncDir c.jpath.dir)) (.unlink c.jtmp)).ns c.jpath =
          some (.file fs0.next) := by simp [exec, hne, hn]
      have hd2 : (exec (exec s.fs (.fsyncDir c.jpath.dir)) (.unlink c.jtmp)).dns c.jpath =
          some (.file fs0.next) := by simp [exec, hn]
      exact jinv_tail H h2 hn2 hd2 k

theorem sweep_spec {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s) :
    JInv c fs0 r pre cm (sweep c s) ∧ (sweep c s).fs.ns c.jpath = none := by
  have hne : c.jpath ≠ c.jtmp := fun e => H.premise.tmp_ne_dst e.symm
  refine ⟨?_, ?_⟩
  · have := jinv_sweep_prefix H hs ((sweepPlan c s).getD []).length
    rwa [List.take_length] at this
  · rcases sweepPlan_cases H hs with ⟨hn, hp⟩ | ⟨hn, hp⟩
    · unfold sweep; rw [hp]; simp [runS, stepS, exec, hne, hn]
    · unfold sweep
      rw [hp, Option.getD_some, runS_append, runS_io, runS_append, runS_db, runS_io]
      simp [endOps, exec]

/-- **One completed sweep from any reachable state ends in the pre- or the post-state, with the
    journal gone.** -/
theorem sweep_final {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s) :
    ((sweep c s).db = pre ∨ (sweep c s).db = runL pre (c.unit r)) ∧
      (sweep c s).fs.ns c.jpath = none := by
  obtain ⟨hi, hn⟩ := sweep_spec H hs
  exact ⟨hi.settled (Or.inl hn), hn⟩

theorem sweep_post_of_committed {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre true s) :
    (sweep c s).db = runL pre (c.unit r) := by
  obtain ⟨hi, hn⟩ := sweep_spec H hs
  rcases hi.cmt rfl with hd | hp
  · exact hi.unlinked hn hd
  · exact hp

theorem jinv_sweeps (H : Hyp c fs0 r) :
    ∀ (l : List (Nat × Adversary)) (s : Sys D), JInv c fs0 r pre cm s →
      JInv c fs0 r pre cm (sweeps c l s)
  | [], _, h => h
  | (k, a) :: rest, _, h => jinv_sweeps H rest _ (jinv_crash H (jinv_sweep_prefix H h k) a)

/-- **MEM-02 (journal path): the forget converges.**  A crash after any step of the forget, under
    any adversary, then any number of sweeps that each crash anywhere, then one completed sweep:
    the store is the pre-forget or the post-forget state, and no journal is pending. -/
theorem forget_converges (H : Hyp c fs0 r) (k : Nat) (a : Adversary) (l : List (Nat × Adversary)) :
    let s := sweep c (sweeps c l (crashAtS (forgetSteps c fs0.next r) k a ⟨fs0, pre⟩))
    (s.db = pre ∨ s.db = runL pre (c.unit r)) ∧ s.fs.ns c.jpath = none :=
  sweep_final H (jinv_sweeps H l _ (jinv_crash H (jinv_forget H k) a))

/-- **The journal is the commitment point; it always rolls forward.**  Once the journal's
    publication has returned (step 5), every crash and every sequence of crashed sweeps ends in
    the post-state. -/
theorem committed_rolls_forward (H : Hyp c fs0 r) (k : Nat) (hk : 5 ≤ k) (a : Adversary)
    (l : List (Nat × Adversary)) :
    (sweep c (sweeps c l (crashAtS (forgetSteps c fs0.next r) k a ⟨fs0, pre⟩))).db =
      runL pre (c.unit r) := by
  have h := jinv_forget (pre := pre) H k
  rw [decide_eq_true hk] at h
  exact sweep_post_of_committed H (jinv_sweeps H l _ (jinv_crash H h a))

/-- **The sweep is idempotent**: a second sweep changes nothing. -/
theorem sweep_idempotent {s : Sys D} (H : Hyp c fs0 r) (hs : JInv c fs0 r pre cm s) :
    (sweep c (sweep c s)).db = (sweep c s).db ∧ (sweep c (sweep c s)).fs.ns c.jpath = none := by
  obtain ⟨hi, hn⟩ := sweep_spec H hs
  refine ⟨?_, (sweep_spec H hi).2⟩
  rcases sweepPlan_cases H hi with ⟨_, hp⟩ | ⟨hn', _⟩
  · show (runS (sweep c s) ((sweepPlan c (sweep c s)).getD [])).db = _
    rw [hp]; rfl
  · rw [hn] at hn'; cases hn'

/-- Without a crash the forget ends in the post-state with no journal pending. -/
theorem forget_completes :
    (runS ⟨fs0, pre⟩ (forgetSteps c fs0.next r)).db = runL pre (c.unit r) ∧
    (runS ⟨fs0, pre⟩ (forgetSteps c fs0.next r)).fs.ns c.jpath = none := by
  unfold forgetSteps
  rw [runS_append, runS_io, runS_append, runS_db, runS_io]
  exact ⟨rfl, by simp [endOps, exec]⟩

end Journal

/-! ### The instance: the forget unit of this file -/

/-- A journal record: everything the redo needs, the prior state included. -/
structure Rec where
  x : Item
  hardMode : Bool
  prior : Nat
  due : Nat
  deriving DecidableEq, Repr

def forgetUnit (q : Rec) : List (Store F → Store F) :=
  if q.hardMode then hardSteps q.x else retractSteps q.x q.prior q.due

theorem forgetUnit_absorbing (q : Rec) : Absorbing (forgetUnit (F := F) q) := by
  unfold forgetUnit
  split
  · exact hardSteps_absorbing _
  · exact retractSteps_absorbing _ _ _

open FerrosaFoundations.Crash FerrosaFoundations.AtomicPublish in
/-- **MEM-02 for a retract**: every crash point and every sequence of crashed sweeps ends with the
    item live and untouched, or retracted with every ref soft-marked. -/
theorem forget_journal_converges (c : Cfg (Store F) Rec) (hu : c.unit = forgetUnit) {fs0 : FS}
    {q : Rec} (hp : Premise fs0 c.jtmp c.jpath) (hf : fs0.ns c.jpath = none) {pre : Store F}
    (hpre : pre.st q.x = .live q.prior) (hr : q.hardMode = false) (k : Nat) (a : Adversary)
    (l : List (Nat × Adversary)) :
    let s := sweep c (sweeps c l (crashAtS (forgetSteps c fs0.next q) k a ⟨fs0, pre⟩))
    (s.db = pre ∨ s.db = retract q.x q.due pre) ∧ s.fs.ns c.jpath = none := by
  have H : Hyp c fs0 q := ⟨hp, hf, by rw [hu]; exact forgetUnit_absorbing q⟩
  have hpost : runL pre (c.unit q) = retract q.x q.due pre := by
    rw [hu]; simp [forgetUnit, hr, retract, hpre]
  have := forget_converges (pre := pre) H k a l
  rw [hpost] at this
  exact this

/-! ### Counterexamples for MEM-02 -/

section Counter

open FerrosaFoundations.Crash FerrosaFoundations.AtomicPublish

/-- A two-write unit over a pair of flags. -/
def flagUnit : List (Bool × Bool → Bool × Bool) := [fun d => (true, d.2), fun d => (d.1, true)]

def flagCfg : Cfg (Bool × Bool) Unit where
  jtmp := ⟨0, 1⟩
  jpath := ⟨0, 2⟩
  codec := ⟨fun _ => [1], fun b => if b = [1] then some () else none, fun _ => rfl⟩
  unit _ := flagUnit

theorem flagHyp : Hyp flagCfg FS.empty () := by
  refine ⟨⟨by decide, rfl, rfl, rfl, fun _ h => by simp [FS.empty] at h, empty_allocOk⟩, rfl, ?_⟩
  exact absorbing_pair _ _ (fun _ => rfl) (fun _ => rfl) (fun _ => rfl)

/-- Non-vacuity for `forget_converges`: its hypotheses hold for the flag unit. -/
example (k : Nat) (a : Adversary) (l : List (Nat × Adversary)) :
    let s := sweep flagCfg (sweeps flagCfg l
      (crashAtS (forgetSteps flagCfg FS.empty.next ()) k a ⟨FS.empty, (false, false)⟩))
    (s.db = (false, false) ∨ s.db = (true, true)) ∧ s.fs.ns flagCfg.jpath = none :=
  forget_converges flagHyp k a l

/-- A sweep without its directory fsync: it acts on whatever journal it sees. -/
def naivePlan {D R : Type} (c : Cfg D R) (s : Sys D) : List (Step D) :=
  match observe s.fs c.jpath with
  | .file b =>
    match c.codec.dec b with
    | some r => Step.io (.unlink c.jtmp) :: ((c.unit r).map Step.db ++ (endOps c).map Step.io)
    | none => []
  | _ => [Step.io (.unlink c.jtmp)]

/-- **Necessity of the sweep's directory fsync.**  A sweep runs while a forget is in flight: the
    journal has been renamed into place but its directory fsync has not returned.  The naive
    sweep sees it, applies the first write and crashes; the adversary drops the pending journal
    entry.  Every later sweep sees no journal, and the store is stuck at `(true, false)`: neither
    the pre-state nor the post-state. -/
theorem sweep_on_volatile_journal_diverges :
    let x := runS ⟨FS.empty, (false, false)⟩ ((forgetSteps flagCfg 0 ()).take 4)
    let y := crashAtS (naivePlan flagCfg x) 2 ⟨fun _ => false, fun _ => []⟩ x
    (sweep flagCfg y).db = (true, false) ∧ (sweep flagCfg y).db ≠ (false, false) ∧
      (sweep flagCfg y).db ≠ runL (false, false) flagUnit := by
  decide

end Counter

/-! ## The code's retract unit, as fixed (`fix/newuser-forget-durability`)

A transcription of `forget.rs` `confirm` / `dispose`, `roll_retract_forward`,
`recovery_prior_state`, `recover_journal` and `decode_targets`, and of `entity.rs`
`apply_retraction` (commits 43603919, 0358338b, 91c92826).  One target of one journal, retract
mode.

* `CSys` is what the code holds for the target: the entity row's memory state (`0` is
  `Unavailable`, `none` no row), its retraction rows (latest first; a row's prior state either
  parses or does not), and whether any typed edge or any derived row (confidence, temporal,
  derived cache) still names it.  `teardown_typed_edges` and `invalidate_derived` are several
  deletes each; the model collapses each to one flag, so a crash inside one leaves the flag
  set, and the redo clears it either way.
* The journal row is written before the first write (`redeem`); each target carries the prior
  state `screen_candidate` read (`JRow.target (some m)`).  A journal from before the field
  existed carries `none`.
* The code's restore deadline is recomputed from recovery's `now`; the model does not track it.

`fixedWrites p` is the unit `dispose` runs on a live target with no retraction row, as single
writes; a crash after `k` of them is `runL s0 ((fixedWrites p).take k)`. -/

/-- A retraction row's stored prior state: a memory state, or text that does not parse. -/
inductive Raw where
  | st (m : Nat)
  | bad
  deriving DecidableEq, Repr

/-- The code's view of one target. -/
structure CSys where
  state : Option Nat
  records : List Raw
  edges : Bool
  derived : Bool
  deriving DecidableEq, Repr

/-- A live target at rung `m`: no retraction row, edges and derived rows present. -/
def CSys.live (m : Nat) : CSys := ⟨some m, [], true, true⟩

/-- The retracted target: `Unavailable`, one row recording `p`, nothing names it. -/
def CSys.retracted (p : Nat) : CSys := ⟨some 0, [.st p], false, false⟩

/-- `dispose` on a fresh target, write by write: typed edges, the state, the retraction row
    (`apply_retraction`'s two writes), the derived rows. -/
def fixedWrites (p : Nat) : List (CSys → CSys) :=
  [fun s => { s with edges := false },
   fun s => { s with state := s.state.map fun _ => 0 },
   fun s => { s with records := .st p :: s.records },
   fun s => { s with derived := false }]

/-- `recovery_prior_state`: the journal's prior state; for a journal that predates it, the
    row's state, unless the row is already `Unavailable` (`none`: refuse). -/
def fixedPrior (jprior : Option Nat) (rowState : Nat) : Option Nat :=
  match jprior with
  | some p => some p
  | none => if rowState = 0 then none else some rowState

/-- `roll_retract_forward`: every step runs, in order.  An existing retraction row is kept and
    never duplicated; the state is set `Unavailable`; derived rows are cleared.  It returns the
    store it leaves and whether it finished; a refusal (`recovery_prior_state` errs) leaves the
    edge teardown done, writes nothing more, and keeps the journal pending. -/
def fixedRoll (jprior : Option Nat) (s : CSys) : CSys × Bool :=
  match s.state, s.records with
  | none, _ => ({ s with edges := false, derived := false }, true)
  | some _, _ :: _ => ({ s with edges := false, state := some 0, derived := false }, true)
  | some m, [] =>
    match fixedPrior jprior m with
    | some p => (⟨some 0, [.st p], false, false⟩, true)
    | none => ({ s with edges := false }, false)

/-- A journal row's `target_ids` as `decode_targets` reads it. -/
inductive JRow where
  | target (prior : Option Nat)
  | undecodable
  deriving DecidableEq, Repr

/-- `recover_journal` for one row: an undecodable row is an error, left `in_progress` and
    counted in the error `recover_unfinished_forgets` returns; it is never read as empty. -/
def fixedRecover : JRow → CSys → CSys × Bool
  | .target p, s => fixedRoll p s
  | .undecodable, s => (s, false)

/-- `dispose` on a fresh target is the unit's writes. -/
theorem fixed_dispose_is_the_unit (m p : Nat) :
    fixedRoll (some p) (CSys.live m) = (runL (CSys.live m) (fixedWrites p), true) ∧
      runL (CSys.live m) (fixedWrites p) = CSys.retracted p := by
  simp [fixedRoll, fixedPrior, fixedWrites, CSys.live, CSys.retracted]

/-- **MEM-02, fixed code: recovery rolls the whole unit forward from every crash point**, and
    lands exactly on the post-state: edges and derived rows cleared, `Unavailable`, one
    retraction row recording the journaled prior state. -/
theorem fixed_recovery_rolls_forward (m p k : Nat) :
    fixedRecover (.target (some p)) (runL (CSys.live m) ((fixedWrites p).take k)) =
      (CSys.retracted p, true) := by
  match k with
  | 0 | 1 | 2 | 3 => simp [fixedRecover, fixedRoll, fixedPrior, fixedWrites, CSys.live, CSys.retracted]
  | k + 4 => simp [fixedRecover, fixedRoll, fixedWrites, CSys.live, CSys.retracted]

/-- **A journal from before prior states were recorded**: at every crash point recovery either
    finishes with the true prior state, or refuses and keeps the journal pending with no
    retraction row written.  It never records `Unavailable` as the prior state. -/
theorem fixed_legacy_journal_never_records_unavailable (m k : Nat) (hm : m ≠ 0) :
    let r := fixedRecover (.target none) (runL (CSys.live m) ((fixedWrites m).take k))
    (r.2 = true → r.1 = CSys.retracted m) ∧ (r.2 = false → r.1.records = [] ∧ k = 2) := by
  match k with
  | 0 | 1 | 3 => simp [fixedRecover, fixedRoll, fixedPrior, fixedWrites, CSys.live, CSys.retracted, hm]
  | 2 => simp [fixedRecover, fixedRoll, fixedPrior, fixedWrites, CSys.live]
  | k + 4 => simp [fixedRecover, fixedRoll, fixedWrites, CSys.live, CSys.retracted]

/-- The refusal is reachable: a legacy journal, a crash between `apply_retraction`'s two
    writes. -/
example : fixedRecover (.target none) (runL (CSys.live 5) ((fixedWrites 5).take 2)) =
    (⟨some 0, [], false, true⟩, false) := by decide

/-- **Recovery is idempotent** once it has finished. -/
theorem fixed_roll_idempotent (jp : Option Nat) (s : CSys) (h : (fixedRoll jp s).2 = true) :
    fixedRoll jp (fixedRoll jp s).1 = fixedRoll jp s := by
  rcases s with ⟨_ | m, _ | ⟨r, rs⟩, e, d⟩
  · rfl
  · rfl
  · cases hp : fixedPrior jp m with
    | none => simp [fixedRoll, hp] at h
    | some p => simp [fixedRoll, hp]
  · rfl

/-- **Recovery never duplicates a retraction row**: an existing one is kept as is, and at most
    one is added. -/
theorem fixed_roll_never_duplicates (jp : Option Nat) (s : CSys) :
    (s.records ≠ [] → (fixedRoll jp s).1.records = s.records) ∧
      (fixedRoll jp s).1.records.length ≤ 1 + s.records.length := by
  rcases s with ⟨_ | m, _ | ⟨r, rs⟩, e, d⟩
  · simp [fixedRoll]
  · simp [fixedRoll]
  · cases hp : fixedPrior jp m <;> simp [fixedRoll, hp]
  · simp [fixedRoll]

/-- **An undecodable journal stays pending** and the store is untouched. -/
theorem fixed_undecodable_stays_pending (s : CSys) : fixedRecover .undecodable s = (s, false) :=
  rfl

/-! ### Pre-fix counterexamples

The code before `fix/newuser-forget-durability`, kept only to record what the fix closed. -/

/-- Pre-fix `recover_entity_target` (`forget.rs:812-841` at v0.54.1): skip a target whose
    retraction row exists; otherwise retract again, reading the prior state from the row as it
    is now.  Pre-fix `recover_journal` read `target_ids` with `unwrap_or_default`, so an
    undecodable row was an empty one, marked completed. -/
def prefixRecover : JRow → CSys → CSys × Bool
  | .undecodable, s => (s, true)
  | .target _, s =>
    match s.state, s.records with
    | some m, [] => (⟨some 0, [.st m], false, false⟩, true)
    | _, _ => (s, true)

/-- **Pre-fix**: a crash between `apply_retraction`'s two writes, then recovery, records
    `Unavailable` as the prior state (`Raw.st 0`).  The fixed recovery records the true one. -/
theorem prefix_recovery_records_unavailable_as_prior :
    (prefixRecover (.target none) (runL (CSys.live 5) ((fixedWrites 5).take 2))).1.records =
        [.st 0] ∧
      (fixedRecover (.target (some 5)) (runL (CSys.live 5) ((fixedWrites 5).take 2))).1.records =
        [.st 5] := by
  decide

/-- **Pre-fix**: a crash after the retraction row and before the derived rows, then the guarded
    recovery, leaves a derived row naming the retracted item for good.  The fixed recovery
    clears it. -/
theorem prefix_guarded_recovery_leaves_derived_live :
    let s := runL (CSys.live 5) ((fixedWrites 5).take 3)
    (prefixRecover (.target none) s).1.derived = true ∧ (prefixRecover (.target none) s).1.state = some 0 ∧
      (fixedRecover (.target (some 5)) s).1.derived = false := by
  decide

/-- **Pre-fix**: an undecodable journal was marked completed with nothing applied. -/
theorem prefix_undecodable_marked_done :
    let s := runL (CSys.live 5) ((fixedWrites 5).take 1)
    prefixRecover .undecodable s = (s, true) ∧ s.state = some 5 ∧
      fixedRecover .undecodable s = (s, false) := by
  decide

end FerrosaFormal.Memory.Forget
