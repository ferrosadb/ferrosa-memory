/-!
# F-06 — the bounded channel

Source: `specs/formal-candidates/merged.md` foundation F-06 ("capacity invariant, no lost
wakeup, backpressure as a typed outcome; `pool` turned into a parameter").  The engine's
`Commons/Flow` (`Flow.Buffer`, public repo) is the stylistic model; it is restated here, not
imported, with the capacity as a parameter.

A channel is a FIFO list of weighted items (`Item`, weight = bytes).  Two admission rules:

* **strict** (`offerStrict`): admit iff the item fits under the capacity; otherwise the typed
  outcome `backpressure`, which hands the item back — nothing is dropped.
* **paced** (`pump`): admit while the load is at or below a high-water mark.  This is the
  send pacer's rule (mobile D035): the load may overshoot the mark by at most one item.

and one release rule (`drain`: the link takes `k` bytes off the front).  The headline facts:

* `offerStrict_bound`, `offerStrict_backpressure_iff` — capacity invariant; backpressure
  happens exactly when the item does not fit.
* `pump_fifo`, `pump_bound`, `pump_stops_only_when_closed` — the paced pump preserves order,
  keeps the load ≤ mark + one item, and stops with work left only when the gate is closed.
  The last is the **no lost wakeup** property in its level-triggered form: a waiter is never
  asleep while it could proceed.
* `drain_total` — releasing `k` bytes lowers the load by exactly `min k load`.
-/

namespace FerrosaFormal.BoundedChannel

/-- A queued unit of work: an identity and its size in bytes. -/
structure Item where
  id : Nat
  size : Nat
  deriving DecidableEq, Repr

/-- Bytes held by a list of items. -/
def total : List Item → Nat
  | [] => 0
  | x :: xs => x.size + total xs

@[simp] theorem total_nil : total [] = 0 := rfl
@[simp] theorem total_cons (x : Item) (xs : List Item) : total (x :: xs) = x.size + total xs := rfl

@[simp] theorem total_append (l m : List Item) : total (l ++ m) = total l + total m := by
  induction l with
  | nil => simp
  | cons x xs ih => simp [ih, Nat.add_assoc]

/-! ## Strict admission: backpressure as a typed outcome -/

/-- The outcome of offering an item: accepted (with the new queue) or backpressure, which
    hands the item back to the caller. -/
inductive Offer where
  | accepted (q : List Item)
  | backpressure (x : Item)
  deriving DecidableEq, Repr

def offerStrict (cap : Nat) (q : List Item) (x : Item) : Offer :=
  if total q + x.size ≤ cap then .accepted (q ++ [x]) else .backpressure x

/-- **Capacity invariant.** -/
theorem offerStrict_bound {cap : Nat} {q q' : List Item} {x : Item}
    (h : offerStrict cap q x = .accepted q') : total q' ≤ cap := by
  unfold offerStrict at h
  split at h
  · cases h; simpa using ‹_›
  · cases h

/-- **Backpressure exactly when the item does not fit, and it loses nothing**: the refused
    item comes back unchanged and the queue is the caller's, untouched. -/
theorem offerStrict_backpressure_iff {cap : Nat} {q : List Item} {x : Item} :
    offerStrict cap q x = .backpressure x ↔ cap < total q + x.size := by
  unfold offerStrict
  split <;> simp_all <;> omega

/-- An accepted item is appended at the tail (FIFO). -/
theorem offerStrict_fifo {cap : Nat} {q q' : List Item} {x : Item}
    (h : offerStrict cap q x = .accepted q') : q' = q ++ [x] := by
  unfold offerStrict at h
  split at h <;> cases h
  rfl

/-! ## Paced admission -/

/-- Move items from `pending` onto `out` while `out` holds at most `mark` bytes.  Structural
    on `pending`, so it always terminates (Rule 2). -/
def pump (mark : Nat) : List Item → List Item → List Item × List Item
  | out, [] => (out, [])
  | out, x :: xs => if total out ≤ mark then pump mark (out ++ [x]) xs else (out, x :: xs)

/-- **FIFO.** The pump only moves the boundary: what was taken is a prefix of what waited. -/
theorem pump_fifo (mark : Nat) :
    ∀ (out pending : List Item), ∃ pre,
      (pump mark out pending).1 = out ++ pre ∧ pending = pre ++ (pump mark out pending).2
  | out, [] => ⟨[], by simp [pump]⟩
  | out, x :: xs => by
      unfold pump
      split
      · obtain ⟨pre, h1, h2⟩ := pump_fifo mark (out ++ [x]) xs
        exact ⟨x :: pre, by simp [h1], by simp [← h2]⟩
      · exact ⟨[], by simp, by simp⟩

/-- **No lost wakeup (level-triggered).** The pump stops with work left only when the gate is
    closed: the load is above the mark. -/
theorem pump_stops_only_when_closed (mark : Nat) :
    ∀ (out pending : List Item), (pump mark out pending).2 ≠ [] →
      mark < total (pump mark out pending).1
  | out, [], h => by simp [pump] at h
  | out, x :: xs, h => by
      unfold pump at h ⊢
      by_cases hle : total out ≤ mark
      · simp only [hle, ite_true] at h ⊢
        exact pump_stops_only_when_closed mark _ xs h
      · simp only [hle, ite_false]
        omega

/-- **Bound.** With every item at most `piece` bytes, a load at most `mark + piece` stays so. -/
theorem pump_bound {mark piece : Nat} :
    ∀ (out pending : List Item), (∀ x ∈ pending, x.size ≤ piece) → total out ≤ mark + piece →
      total (pump mark out pending).1 ≤ mark + piece
  | out, [], _, h => by simpa [pump] using h
  | out, x :: xs, hp, h => by
      unfold pump
      split
      · rename_i hle
        apply pump_bound _ xs (fun y hy => hp y (List.mem_cons_of_mem _ hy))
        have := hp x List.mem_cons_self
        simp; omega
      · exact h

/-! ## Release -/

/-- The link takes `k` bytes off the front: a partly sent item shrinks, a fully sent one
    leaves. -/
def drain : Nat → List Item → List Item
  | _, [] => []
  | k, x :: xs => if k < x.size then { x with size := x.size - k } :: xs else drain (k - x.size) xs

/-- Releasing `k` bytes lowers the load by exactly `min k load`. -/
theorem drain_total : ∀ (k : Nat) (l : List Item), total (drain k l) = total l - k
  | _, [] => by simp [drain]
  | k, x :: xs => by
      unfold drain
      split
      · simp; omega
      · rw [drain_total]; simp; omega

/-- Draining keeps identities: every item left was in the list. -/
theorem drain_ids : ∀ (k : Nat) (l : List Item) (y : Item), y ∈ drain k l → ∃ x ∈ l, x.id = y.id
  | _, [], y, h => by simp [drain] at h
  | k, x :: xs, y, h => by
      unfold drain at h
      split at h
      · rcases List.mem_cons.mp h with rfl | h
        · exact ⟨x, List.mem_cons_self, rfl⟩
        · exact ⟨y, List.mem_cons_of_mem _ h, rfl⟩
      · obtain ⟨z, hz, he⟩ := drain_ids _ xs y h
        exact ⟨z, List.mem_cons_of_mem _ hz, he⟩

/-! ## Non-vacuity -/

example : offerStrict 10 [⟨0, 6⟩] ⟨1, 4⟩ = .accepted [⟨0, 6⟩, ⟨1, 4⟩] := by decide
example : offerStrict 10 [⟨0, 6⟩] ⟨1, 5⟩ = .backpressure ⟨1, 5⟩ := by decide

/-- With mark 4 and 3-byte items, the pump admits two (4 ≥ 3 → 6 > 4) and stops. -/
example : pump 4 [] [⟨0, 3⟩, ⟨1, 3⟩, ⟨2, 3⟩] = ([⟨0, 3⟩, ⟨1, 3⟩], [⟨2, 3⟩]) := by decide

end FerrosaFormal.BoundedChannel
