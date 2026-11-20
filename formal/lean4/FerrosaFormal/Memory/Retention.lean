import FerrosaFormal.Memory.Forget
import FerrosaFormal.Memory.RetentionSweep

/-!
# MEM-04 — retract, restore and the purge window

Sources:
* `ferrosa-memory/specs/todo/feat-forget-memory.md`: URS-FORGET-003 (retract by default,
  reversible), URS-FORGET-007 (retracted items excluded from all recall and search, restorable
  until purged), "Companion — `restore_forgotten`" (restores the prior state and unmarks the
  refs retracted with it), "Purge policy & configuration"
  (`restorable_until = retracted_at + retract_purge_days`, then the same cleanup as a hard
  forget);
* `ferrosa-memory/specs/memory-lifecycle.md` Phase 4 (`purge_expired_retractions`);
* `specs/formal-candidates/answers.md`: Q-RET-01 (every edge family soft-marked,
  `restore ∘ retract = id` exactly), Q-RET-02 (every store cleared synchronously), Q-RET-08
  (the decay-forget job purges expired retractions within one sweep period), Q-CONTRA-31
  (retract goes straight to `Unavailable`; restore returns the exact `prior_state`).

The store, `retract`, `restore`, `hard` and the invariant `Inv` are MEM-01's (`Forget.lean`).
The sweep's tenant coverage is MEM-25 (`RetentionSweep.lean`); this file supplies the per-item
half and reuses MEM-25's period lemma.

Boundary convention (F-11): an item is restorable while `now < restorableUntil` and purgeable
once `restorableUntil ≤ now`.  `window_boundary` shows the two never overlap and leave no gap.

Headline theorems:
* `restore_retract` — `restore ∘ retract = id` on the whole store (item and every ref) before the
  deadline;
* `retracted_invisible` — a retracted item is in no recall result and no live ref names it, so
  traversal never reaches it;
* `window_boundary` — before the deadline, restore works and purge leaves the item alone; from
  the deadline on, restore refuses and purge deletes it;
* `purge_never_early` — purge changes no item whose window is still open, and no live item;
* `purged_within_one_period` — sweeping every `P`, an expired retraction is deleted before
  `restorableUntil + P`;
* `purge_inv` — purge preserves MEM-01's invariant (it is a hard forget).
* `fixed_restore_after_any_crash`, `fixed_legacy_restore_after_any_crash` — the code as fixed:
  a crash at any write of the forget, recovery, then restore puts the entity row back at its
  prior rung with no retraction row left;
* `fixed_restore_refuses_unparseable`, `fixed_restore_while_pending_survives`,
  `fixed_legacy_restore_while_pending`, `fixed_restore_refused_while_unreadable_pending`.
Findings: `double_retract_breaks_restore` (spec), `edge_delete_breaks_restore` (GAP-01),
`prefix_restore_defaults_unparseable`,
`prefix_restore_while_pending_is_rolled_forward` (pre-fix).
-/

namespace FerrosaFormal.Memory.RetractRestore

open FerrosaFormal.Memory.Forget

variable {F : Type}

/-- Recall returns only live items. -/
def recallItems (s : Store F) (q : List Item) : List Item := q.filter fun x => (s.st x).isLive

/-- Traversal from `y` follows only live refs. -/
def neighbours (s : Store F) (y : Item) : List Item :=
  (s.refs.filter fun r => r.live && decide (y ∈ r.ends)).flatMap (·.ends)

/-! ## `restore ∘ retract = id` -/

theorem filter_ne_self {x : Item} {l : List Item} (hx : x ∉ l) :
    l.filter (fun y => decide (y ≠ x)) = l :=
  List.filter_eq_self.mpr fun a ha => by
    simp only [decide_eq_true_eq]
    rintro rfl
    exact hx ha

theorem unmark_mark {x : Item} {r : Ref F} (hx : x ∉ r.marks) : unmarkRef x (markRef x r) = r := by
  by_cases h : x ∈ r.ends ∧ x ∉ r.marks
  · unfold markRef
    rw [ite_eq_left h]
    cases r
    simp only [unmarkRef, Ref.mk.injEq, true_and]
    simp only [List.filter_cons, ne_eq, not_true_eq_false, decide_false, Bool.false_eq_true,
      ite_false]
    exact filter_ne_self hx
  · rw [markRef_of_not h]
    cases r
    simp only [unmarkRef, Ref.mk.injEq, true_and]
    exact filter_ne_self hx

/-- **MEM-04: `restore ∘ retract = id`** before the deadline, on the item and every ref. -/
theorem restore_retract {s : Store F} {x m u now : Nat} (hs : Inv s) (hx : s.st x = .live m)
    (hn : now < u) : restore x now (retract x u s) = s := by
  have hret : retract x u s = setSt x (.retracted m u) (markRefs x s) := by
    simp [retract, hx, retractSteps]
  have hst : (setSt x (.retracted m u) (markRefs x s)).st x = .retracted m u := by
    simp [setSt_st]
  rw [hret]
  unfold restore
  rw [hst]
  simp only [hn, ite_true]
  have hnm : ∀ r ∈ s.refs, x ∉ r.marks := by
    intro r hr hm
    have := (hs.byRetracted r hr x hm).2
    rw [hx] at this
    cases this
  cases s with
  | mk st refs =>
    simp only [unmarkRefs, setSt, markRefs, Store.mk.injEq]
    constructor
    · funext y
      by_cases h : y = x
      · subst h; simpa using hx.symm
      · simp [h]
    · rw [List.map_map]
      conv => rhs; rw [← List.map_id refs]
      exact List.map_congr_left fun r hr => unmark_mark (hnm r hr)

/-! ## Retracted items are invisible -/

/-- **A retracted item is in no recall result, and traversal never reaches it.** -/
theorem retracted_invisible {s : Store F} {x m u : Nat} (hs : Inv s) (hx : s.st x = .live m)
    (q : List Item) (y : Item) :
    x ∉ recallItems (retract x u s) q ∧ x ∉ neighbours (retract x u s) y := by
  have hret : retract x u s = setSt x (.retracted m u) (markRefs x s) := by
    simp [retract, hx, retractSteps]
  obtain ⟨-, hnl⟩ := retract_no_live_reference hs hx u
  refine ⟨?_, ?_⟩
  · intro h
    simp only [recallItems, List.mem_filter] at h
    rw [hret, setSt_st, ite_eq_left rfl] at h
    cases h.2
  · intro h
    simp only [neighbours, List.mem_flatMap, List.mem_filter, Bool.and_eq_true] at h
    obtain ⟨r, ⟨hr, hl, -⟩, hxr⟩ := h
    rw [hnl r hr hxr] at hl
    cases hl

/-! ## The purge -/

/-- Purge one candidate: hard-delete it if its window has closed. -/
def purgeOne (now : Nat) (s : Store F) (x : Item) : Store F :=
  match s.st x with
  | .retracted _ u => if u ≤ now then hard x s else s
  | _ => s

/-- `purge_expired_retractions` over the tenant's retraction rows `xs`. -/
def purge (now : Nat) (xs : List Item) (s : Store F) : Store F := xs.foldl (purgeOne now) s

theorem hard_st_other {s : Store F} {x y : Item} (h : y ≠ x) : (hard x s).st y = s.st y := by
  simp [hard, hardSteps, setSt, dropRefs, h]

theorem hard_st_self (s : Store F) (x : Item) : (hard x s).st x = .deleted := by
  simp [hard, hardSteps, setSt, dropRefs]

theorem purgeOne_open {s : Store F} {x y now : Nat}
    (h : ∀ p u, s.st x = .retracted p u → now < u) : (purgeOne now s y).st x = s.st x := by
  unfold purgeOne
  by_cases hy : y = x
  · subst hy
    split
    · rename_i p u he
      have := h p u he
      rw [ite_eq_right (by omega)]
    · rfl
  · split
    · split
      · exact hard_st_other (Ne.symm hy)
      · rfl
    · rfl

/-- **Purge never acts early**: an item whose window is still open, a live item and a deleted
    item are all left exactly as they are. -/
theorem purge_never_early {x now : Nat} :
    ∀ (xs : List Item) (s : Store F), (∀ p u, s.st x = .retracted p u → now < u) →
      (purge now xs s).st x = s.st x
  | [], _, _ => rfl
  | y :: ys, s, h => by
    have h1 := purgeOne_open (y := y) h
    have h2 : ∀ p u, (purgeOne now s y).st x = .retracted p u → now < u := by
      rw [h1]; exact h
    show (purge now ys (purgeOne now s y)).st x = s.st x
    rw [purge_never_early ys _ h2, h1]

theorem purge_keeps_deleted {x now : Nat} (xs : List Item) {s : Store F} (h : s.st x = .deleted) :
    (purge now xs s).st x = .deleted := by
  rw [purge_never_early xs s (by intro p u hp; rw [h] at hp; cases hp)]
  exact h

/-- **An expired retraction in the purge's list is deleted.** -/
theorem purge_deletes_expired {x p u now : Nat} (hu : u ≤ now) :
    ∀ (xs : List Item) (s : Store F), x ∈ xs → s.st x = .retracted p u →
      (purge now xs s).st x = .deleted
  | [], _, hx, _ => absurd hx List.not_mem_nil
  | y :: ys, s, hx, hst => by
    show (purge now ys (purgeOne now s y)).st x = .deleted
    by_cases hy : y = x
    · subst hy
      have : purgeOne now s y = hard y s := by
        unfold purgeOne; rw [hst]; exact ite_eq_left hu
      rw [this]
      exact purge_keeps_deleted ys (hard_st_self s y)
    · have hx' : x ∈ ys := by
        rcases List.mem_cons.mp hx with h | h
        · exact absurd h.symm hy
        · exact h
      have hst' : (purgeOne now s y).st x = .retracted p u := by
        unfold purgeOne
        split
        · split
          · rw [hard_st_other (Ne.symm hy)]; exact hst
          · exact hst
        · exact hst
      exact purge_deletes_expired hu ys _ hx' hst'

/-- **Purge preserves MEM-01's invariant**: each purge is a hard forget. -/
theorem purge_inv {now : Nat} : ∀ (xs : List Item) {s : Store F}, Inv s → Inv (purge now xs s)
  | [], _, h => h
  | y :: ys, s, h => by
    show Inv (purge now ys (purgeOne now s y))
    apply purge_inv ys
    unfold purgeOne
    split
    · split
      · exact (hard_no_reference h y).1
      · exact h
    · exact h

/-! ## The window boundary -/

/-- **The window boundary (F-11 convention `<` / `≤`).**  Before the deadline restore returns
    the item to its prior state and purge leaves it alone; from the deadline on restore refuses
    and purge deletes it.  At no instant are both possible, and at none is neither. -/
theorem window_boundary {s : Store F} {x p u now : Nat} (hx : s.st x = .retracted p u)
    (xs : List Item) (hxs : x ∈ xs) :
    (now < u → (restore x now s).st x = .live p ∧ (purge now xs s).st x = .retracted p u) ∧
    (u ≤ now → restore x now s = s ∧ (purge now xs s).st x = .deleted) := by
  refine ⟨fun hn => ⟨?_, ?_⟩, fun hn => ⟨?_, purge_deletes_expired hn xs s hxs hx⟩⟩
  · unfold restore; rw [hx]; simp [hn, unmarkRefs, setSt]
  · rw [purge_never_early xs s (by intro p' u' h; rw [hx] at h; cases h; exact hn)]; exact hx
  · unfold restore; rw [hx]; exact ite_eq_right (by omega)

/-- **Purged within one sweep period** (with MEM-25's tenant coverage): sweeping at `0, P, 2P,
    …`, an expired retraction is deleted by the first sweep at or after its deadline, which
    falls before `restorableUntil + P`. -/
theorem purged_within_one_period {s : Store F} {x p u : Nat} (hx : s.st x = .retracted p u)
    (xs : List Item) (hxs : x ∈ xs) (P : Nat) (hP : 0 < P) :
    ∃ k, u ≤ P * k ∧ P * k < u + P ∧ (purge (P * k) xs s).st x = .deleted := by
  obtain ⟨k, h1, h2⟩ := FerrosaFormal.Memory.Retention.next_sweep_within_period u P hP
  exact ⟨k, h1, h2, purge_deletes_expired h1 xs s hxs hx⟩

/-! ## Non-vacuity -/

/-- `ex0` retracted at item 0 and restored at time 5 is `ex0` again, refs included. -/
example : (restore 0 5 (retract 0 10 ex0)).refs = ex0.refs := by
  rw [restore_retract ex0_inv rfl (by decide)]
example : 0 ∉ recallItems (retract 0 10 ex0) [0, 1] ∧ 0 ∉ neighbours (retract 0 10 ex0) 1 :=
  retracted_invisible ex0_inv rfl [0, 1] 1
example : (purge 10 [0] (retract 0 10 ex0)).st 0 = .deleted ∧
    (purge 9 [0] (retract 0 10 ex0)).st 0 = .retracted 3 10 := by
  decide

/-! ## Findings -/

/-- A retract that does not refuse a non-live item: the prior state it records is the item's
    current rung, and `0` (`Unavailable`) for an item that is not live. -/
def naiveRetract (x u : Nat) (s : Store F) : Store F :=
  setSt x (.retracted (match s.st x with | .live m => m | _ => 0) u) (markRefs x s)

/-- **Spec finding**: `restore ∘ retract = id` needs retract to refuse an item that is already
    retracted.  Retracting twice records `Unavailable` as the prior state, so restore leaves the
    item at rung `0` instead of `3`.  `retract` here refuses, which is what `restore_retract`
    relies on.  The code does not refuse (see the README's code gaps). -/
theorem double_retract_breaks_restore :
    (restore 0 5 (naiveRetract 0 10 (naiveRetract 0 10 ex0))).st 0 = .live 0 ∧
    (restore 0 5 (retract 0 10 (retract 0 10 ex0))).st 0 = .live 3 := by
  decide

/-- The code's retract (`forget.rs:554-557`): typed edges naming the item are deleted, not
    marked. -/
def codeRetractDeletes (x u : Nat) (s : Store Fam) : Store Fam :=
  match s.st x with
  | .live m => setSt x (.retracted m u)
      { s with refs := s.refs.filter fun r => decide (r.fam ≠ .typed ∨ x ∉ r.ends) }
  | _ => s

/-- **GAP-01 as a failed theorem**: with edges deleted on retract, restore cannot bring them back,
    so `restore ∘ retract ≠ id`. -/
theorem edge_delete_breaks_restore :
    (restore 0 5 (codeRetractDeletes 0 10 ex0)).refs ≠ ex0.refs := by
  decide

/-! ## The code's restore, as fixed (`fix/newuser-forget-durability`)

`entity.rs` `restore_entity` (commit d5cc67bf) over MEM-02's code model `CSys`
(`Forget.lean`): no retraction row is "nothing to restore"; a row whose prior state does not
parse refuses and keeps the row; otherwise the state is put back and the row deleted.  The
code's restore does not bring back typed edges or derived rows (GAP-01, `edge_delete_breaks_restore`),
so the identity below is on the entity row and its retraction rows. -/

inductive RestoreRefused where
  | unreadablePrior
  deriving DecidableEq, Repr

/-- `restore_entity`: `ok (_, false)` when there is no row; an error when its prior state does
    not parse, the row kept. -/
def fixedRestore (s : CSys) : Except RestoreRefused (CSys × Bool) :=
  match s.records with
  | [] => .ok (s, false)
  | .bad :: _ => .error .unreadablePrior
  | .st p :: rest => .ok ({ s with state := s.state.map fun _ => p, records := rest }, true)

/-- **MEM-04, fixed code: `restore ∘ retract = id` across every crash point.**  A crash after any
    write of the forget, recovery from its journal, then restore: the entity row is back at its
    prior rung `m` and no retraction row is left, exactly as before the forget. -/
theorem fixed_restore_after_any_crash (m k : Nat) :
    (fixedRestore (fixedRecover (.target (some m))
      (runL (CSys.live m) ((fixedWrites m).take k))).1).map
        (fun r => (r.1.state, r.1.records, r.2)) =
      .ok (some m, [], true) := by
  rw [fixed_recovery_rolls_forward]
  rfl

/-- The same for a journal written before prior states were recorded, at every crash point
    where its recovery finishes (`fixed_legacy_journal_never_records_unavailable` covers the
    one where it refuses). -/
theorem fixed_legacy_restore_after_any_crash (m k : Nat) (hm : m ≠ 0)
    (hc : (fixedRecover (.target none) (runL (CSys.live m) ((fixedWrites m).take k))).2 = true) :
    (fixedRestore (fixedRecover (.target none)
      (runL (CSys.live m) ((fixedWrites m).take k))).1).map
        (fun r => (r.1.state, r.1.records, r.2)) =
      .ok (some m, [], true) := by
  rw [(fixed_legacy_journal_never_records_unavailable m k hm).1 hc]
  rfl

/-- **A restore refuses an unreadable prior state** and changes nothing. -/
theorem fixed_restore_refuses_unparseable (s : CSys) (rest : List Raw)
    (h : s.records = .bad :: rest) : fixedRestore s = .error .unreadablePrior := by
  simp [fixedRestore, h]

/-! ### A restore while a forget journal is pending (`forget::restore`, commit ad1f0e77)

`restore` first rolls forward and completes every pending journal that names the item, then
restores.  A pending journal it cannot read might name the item, and one it cannot finish is
still completing: either refuses the restore with "retry".  `pending` is the journal naming
the target that is still `in_progress` (`none`: none is), or an undecodable one. -/

/-- The forget journal pending for the target, if any, and the store. -/
structure PSys where
  store : CSys
  pending : Option JRow
  deriving DecidableEq, Repr

inductive OrderedRefused where
  | retry
  | unreadablePrior
  deriving DecidableEq, Repr

/-- `recover_unfinished_forgets` for the target: a finished journal is marked completed. -/
def recoverPending (s : PSys) : PSys :=
  match s.pending with
  | none => s
  | some j =>
    let r := fixedRecover j s.store
    ⟨r.1, if r.2 then none else some j⟩

/-- `forget::restore`: complete the pending journal, then `restore_entity`.  The result is the
    state it leaves (a refused roll-forward may already have torn edges down, as the code does)
    and the outcome. -/
def orderedRestore (s : PSys) : PSys × Except OrderedRefused Bool :=
  let restoreNow (st : CSys) : PSys × Except OrderedRefused Bool :=
    match fixedRestore st with
    | .ok (st', b) => (⟨st', none⟩, .ok b)
    | .error _ => (⟨st, none⟩, .error .unreadablePrior)
  match s.pending with
  | none => restoreNow s.store
  | some .undecodable => (s, .error .retry)
  | some j@(.target _) =>
    let r := fixedRecover j s.store
    if r.2 then restoreNow r.1 else (⟨r.1, some j⟩, .error .retry)

/-- The forget crashed after `k` writes, its journal (carrying `jp`) still pending. -/
def crashedPending (m k : Nat) (jp : Option Nat) : PSys :=
  ⟨runL (CSys.live m) ((fixedWrites m).take k), some (.target jp)⟩

/-- **A restore while the forget is pending survives recovery**: for every crash point, crash,
    restore, then recovery leaves the item at its prior rung `m` with no retraction row and no
    pending journal. -/
theorem fixed_restore_while_pending_survives (m k : Nat) :
    (orderedRestore (crashedPending m k (some m))).2 = .ok true ∧
      let after := recoverPending (orderedRestore (crashedPending m k (some m))).1
      after.store.state = some m ∧ after.store.records = [] ∧ after.pending = none := by
  have h := fixed_recovery_rolls_forward m m k
  simp only [crashedPending, orderedRestore, h, ite_true]
  exact ⟨rfl, rfl, rfl, rfl⟩

/-- The same for a journal from before prior states were recorded: at every crash point the
    restore either succeeds and survives recovery, or is refused with "retry" and changes
    nothing at all. -/
theorem fixed_legacy_restore_while_pending (m k : Nat) (hm : m ≠ 0) :
    let r := orderedRestore (crashedPending m k none)
    (r.2 = .ok true ∧ (recoverPending r.1).store.state = some m ∧
        (recoverPending r.1).store.records = [] ∧ (recoverPending r.1).pending = none) ∨
      (r.2 = .error .retry ∧ r.1 = crashedPending m k none) := by
  have h := fixed_legacy_journal_never_records_unavailable m k hm
  simp only at h
  cases hr : (fixedRecover (.target none) (runL (CSys.live m) ((fixedWrites m).take k))).2
  · obtain ⟨-, hk⟩ := (h.2 hr)
    subst hk
    right
    simp only [crashedPending, orderedRestore, hr]
    refine ⟨rfl, ?_⟩
    simp [fixedRecover, fixedRoll, fixedPrior, fixedWrites, CSys.live]
  · left
    have hpost := h.1 hr
    simp only [crashedPending, orderedRestore, hr, ite_true, hpost]
    exact ⟨rfl, rfl, rfl, rfl⟩

/-- The refusal branch is reachable: a legacy journal, a crash between `apply_retraction`'s two
    writes. -/
example : (orderedRestore (crashedPending 5 2 none)).2 = .error .retry := rfl

/-- **A pending journal that cannot be read refuses the restore**, and nothing changes. -/
theorem fixed_restore_refused_while_unreadable_pending (st : CSys) :
    orderedRestore ⟨st, some .undecodable⟩ = (⟨st, some .undecodable⟩, .error .retry) := rfl

/-- **Pre-fix**: `forget::restore` ignored pending journals.  At every crash point, crash, restore,
    then recovery forgets the item again: the user's restore is lost to the earlier forget.  Where
    the crash fell before the retraction row, the restore found nothing and did nothing. -/
theorem prefix_restore_while_pending_is_rolled_forward (m k : Nat) (r : CSys × Bool)
    (h : fixedRestore (runL (CSys.live m) ((fixedWrites m).take k)) = .ok r) :
    fixedRecover (.target (some m)) r.1 = (CSys.retracted m, true) := by
  match k with
  | 0 | 1 | 2 | 3 =>
    simp [fixedRestore, fixedWrites, CSys.live] at h
    subst h
    simp [fixedRecover, fixedRoll, fixedPrior, CSys.retracted]
  | k + 4 =>
    simp [fixedRestore, fixedWrites, CSys.live] at h
    subst h
    simp [fixedRecover, fixedRoll, fixedPrior, CSys.retracted]

/-- Pre-fix `restore_entity` (`entity.rs:492-493` at v0.54.1): an unparseable prior state read
    as the default state `dflt`, and the row was deleted. -/
def prefixRestore (dflt : Nat) (s : CSys) : CSys × Bool :=
  match s.records with
  | [] => (s, false)
  | .bad :: rest => ({ s with state := s.state.map fun _ => dflt, records := rest }, true)
  | .st p :: rest => ({ s with state := s.state.map fun _ => p, records := rest }, true)

/-- **Pre-fix**: an unreadable retraction row restored the default state, one the item never
    held, and deleted the only record of the one it did.  The fixed restore refuses. -/
theorem prefix_restore_defaults_unparseable :
    let s : CSys := ⟨some 0, [.bad], false, false⟩
    prefixRestore 1 s = (⟨some 1, [], false, false⟩, true) ∧
      fixedRestore s = .error .unreadablePrior :=
  ⟨rfl, rfl⟩

end FerrosaFormal.Memory.RetractRestore
