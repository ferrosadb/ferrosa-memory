import FerrosaFoundations.SingleUse
import FerrosaFoundations.AtomicPublish

/-!
# MEM-22 — learner ingest is version-monotone

Sources:
* `ferrosa-memory-sync/src/learner_ingest.rs` module header, citing MR-P2P-10 to MR-P2P-13
  (verify before parse; apply as one unit through stage-then-flip; re-applying the same pack
  equals applying it once; an older version is refused; provenance and TTL commit with the rows);
* `specs/formal-candidates/answers.md` Q-SYNC-03 / Q-SYNC-04 (binding): the version advance is a
  **CAS**, and a same-version redelivery with different content is **refused and logged as
  equivocation**; Round 28 (binding): durable state is in the **database**, never in files.

Per pack id the state is the last applied `(version, content)`, what readers see, and what is
staged.  An ingest is a process with three steps that any scheduler may interleave with other
ingests: read `last_applied`, stage (invisible), flip.  The flip is F-04's conditional write: it
applies iff `last_applied` still equals what the process read.

Headline theorems:
* `step_monotone`, `prefix_monotone` — `last_applied` never decreases, at any event of any
  interleaving of any number of ingests;
* `flip_is_cas`, `at_most_one_flip_per_read` (F-04) — of the ingests that read the same
  `last_applied`, at most one flips;
* `redelivery_noop` and `apply_twice_is_once` — applying twice is applying once;
  `older_refused` — an older version changes nothing; `equivocation_refused` — the same version
  with other content is refused and changes nothing;
* `visible_only_at_flip`, `visible_is_applied` — nothing becomes visible except at a flip, and what
  is visible is always the last applied version;
* `db_never_shows_a_partial_version`, `db_prefix_monotone` (Round 28) — the store is the
  database: rows staged under `(version, digest)`, one conditional write on an applied pointer,
  readers reading through the pointer.  Over any interleaving of ingests and recoveries, stopped
  at any point, a reader sees nothing or the complete rows of exactly one version, and the
  pointer never moves down.
GAP-18, GAP-19 and GAP-20 as failed theorems: `check_then_blind_flip_regresses`,
`code_judge_hides_equivocation`, `row_by_row_flip_exposes_a_mix`, and for the retired file store
`two_rename_flip_loses_pack`.
-/

namespace FerrosaFormal.Memory.LearnerIngest

open FerrosaFoundations.SingleUse

/-- A pack version and the digest of its content. -/
structure Applied where
  version : Nat
  content : Nat
  deriving DecidableEq, Repr

/-- One pack id: the last applied version, what readers see, and the staged versions. -/
structure Pack where
  applied : Option Applied
  visible : Option Applied
  staged : List Applied
  deriving DecidableEq, Repr

/-- `none` below every version. -/
def ver : Option Applied → Nat
  | none => 0
  | some a => a.version + 1

inductive Verdict where
  | proceed
  | duplicate
  | older
  | equivocation
  deriving DecidableEq, Repr

/-- The decided judgement of an incoming pack against what was read (Q-SYNC-03 / -04). -/
def judge (read : Option Applied) (p : Applied) : Verdict :=
  match read with
  | none => .proceed
  | some a =>
    if p.version < a.version then .older
    else if p.version = a.version then (if p.content = a.content then .duplicate else .equivocation)
    else .proceed

/-- The flip: `IF last_applied = read SET last_applied = p, visible = p`, unstaging `p`. -/
def flip (read : Option Applied) (p : Applied) : Lwt Pack :=
  ⟨fun s => s.applied == read,
   fun s => { s with applied := some p, visible := some p, staged := s.staged.erase p }⟩

theorem judge_proceed {r : Option Applied} {p : Applied} (h : judge r p = .proceed) :
    ver r < ver (some p) := by
  cases r with
  | none => simp [ver]
  | some a =>
    simp only [judge] at h
    simp only [ver]
    by_cases h1 : p.version < a.version
    · rw [ite_eq_left h1] at h; cases h
    · rw [ite_eq_right h1] at h
      by_cases h2 : p.version = a.version
      · rw [ite_eq_left h2] at h; split at h <;> cases h
      · omega

/-! ## Interleaved ingests -/

/-- An event of some ingest process `i`. -/
inductive Ev where
  | read (i : Nat)
  | stage (i : Nat)
  | flip (i : Nat)
  deriving DecidableEq, Repr

/-- The pack, each process's incoming pack, and what each process has read. -/
structure World where
  pk : Pack
  procs : Nat → Applied
  reads : Nat → Option (Option Applied)

def step (w : World) : Ev → World
  | .read i => { w with reads := fun j => if j = i then some w.pk.applied else w.reads j }
  | .stage i => { w with pk := { w.pk with staged := w.procs i :: w.pk.staged } }
  | .flip i =>
    match w.reads i with
    | some r =>
      if judge r (w.procs i) = .proceed then { w with pk := ((flip r (w.procs i)).execute w.pk).1 }
      else w
    | none => w

def runEv (w : World) (es : List Ev) : World := es.foldl step w

theorem runEv_append (w : World) (a b : List Ev) : runEv w (a ++ b) = runEv (runEv w a) b := by
  simp [runEv, List.foldl_append]

/-- **Each event leaves `last_applied` where it was or moves it up.** -/
theorem step_monotone (w : World) (e : Ev) : ver w.pk.applied ≤ ver (step w e).pk.applied := by
  cases e with
  | read i => exact Nat.le_refl _
  | stage i => exact Nat.le_refl _
  | flip i =>
    simp only [step]
    split
    · rename_i r _
      split
      · rename_i hj
        unfold Lwt.execute
        split
        · rename_i hc
          have hr : w.pk.applied = r := by simpa [flip] using hc
          have := judge_proceed hj
          simp only [flip]
          rw [hr]; exact Nat.le_of_lt this
        · exact Nat.le_refl _
      · exact Nat.le_refl _
    · exact Nat.le_refl _

theorem runEv_monotone : ∀ (es : List Ev) (w : World), ver w.pk.applied ≤ ver (runEv w es).pk.applied
  | [], _ => Nat.le_refl _
  | e :: es, w => Nat.le_trans (step_monotone w e) (runEv_monotone es (step w e))

/-- **MEM-22: `last_applied` is monotone over every interleaving.**  For any schedule of reads,
    stages and flips of any number of concurrent ingests, every prefix's `last_applied` is at
    most every longer prefix's. -/
theorem prefix_monotone (w : World) (es₁ es₂ : List Ev) :
    ver (runEv w es₁).pk.applied ≤ ver (runEv w (es₁ ++ es₂)).pk.applied := by
  rw [runEv_append]; exact runEv_monotone es₂ _

/-! ## The flip is a CAS (F-04) -/

/-- **The flip applies iff `last_applied` is still what the ingest read.** -/
theorem flip_is_cas (r : Option Applied) (p : Applied) (s : Pack) :
    ((flip r p).execute s).2 = true ↔ s.applied = r := by
  rw [applied_iff_cond]; simp [flip]

theorem flips_exclusive (r : Option Applied) (ps : List Applied)
    (h : ∀ p ∈ ps, judge r p = .proceed) : Exclusive (ps.map (flip r)) := by
  intro a ha b hb s _
  simp only [List.mem_map] at ha hb
  obtain ⟨p, hp, rfl⟩ := ha
  obtain ⟨q, -, rfl⟩ := hb
  have hlt := judge_proceed (h p hp)
  simp only [flip, beq_eq_false_iff_ne, ne_eq]
  intro he
  rw [← he] at hlt
  exact Nat.lt_irrefl _ hlt

/-- **Of the ingests that read the same `last_applied`, at most one flips**, in any order. -/
theorem at_most_one_flip_per_read (r : Option Applied) (ps : List Applied)
    (h : ∀ p ∈ ps, judge r p = .proceed) (s : Pack) :
    applied (runAll s (ps.map (flip r))).2 ≤ 1 :=
  at_most_one_applies _ (flips_exclusive r ps h) s

/-! ## Idempotence, older versions, equivocation -/

/-- A whole ingest by process `i`, runEv without interleaving. -/
def ingest (i : Nat) : List Ev := [.read i, .stage i, .flip i]

theorem ingest_judged (w : World) (i : Nat) (hj : judge w.pk.applied (w.procs i) ≠ .proceed) :
    (runEv w (ingest i)).pk.applied = w.pk.applied ∧ (runEv w (ingest i)).pk.visible = w.pk.visible := by
  simp only [ingest, runEv, List.foldl_cons, List.foldl_nil, step]
  simp [hj]

/-- **A redelivery of the applied pack changes nothing.** -/
theorem redelivery_noop (w : World) (i : Nat) (h : w.pk.applied = some (w.procs i)) :
    (runEv w (ingest i)).pk.applied = w.pk.applied ∧ (runEv w (ingest i)).pk.visible = w.pk.visible :=
  ingest_judged w i (by rw [h]; simp [judge])

/-- **An older version is refused and changes nothing.** -/
theorem older_refused (w : World) (i : Nat) (a : Applied) (h : w.pk.applied = some a)
    (hv : (w.procs i).version < a.version) :
    judge w.pk.applied (w.procs i) = .older ∧
      (runEv w (ingest i)).pk.applied = w.pk.applied ∧ (runEv w (ingest i)).pk.visible = w.pk.visible := by
  have hj : judge w.pk.applied (w.procs i) = .older := by
    rw [h]; simp [judge, hv]
  exact ⟨hj, ingest_judged w i (by rw [hj]; decide)⟩

/-- **The same version with other content is refused as equivocation** and changes nothing. -/
theorem equivocation_refused (w : World) (i : Nat) (a : Applied) (h : w.pk.applied = some a)
    (hv : (w.procs i).version = a.version) (hc : (w.procs i).content ≠ a.content) :
    judge w.pk.applied (w.procs i) = .equivocation ∧
      (runEv w (ingest i)).pk.applied = w.pk.applied ∧ (runEv w (ingest i)).pk.visible = w.pk.visible := by
  have hj : judge w.pk.applied (w.procs i) = .equivocation := by
    rw [h]; simp [judge, hv, hc]
  exact ⟨hj, ingest_judged w i (by rw [hj]; decide)⟩

/-- **Applying twice is applying once**: two sequential ingests of the same newer pack leave the
    same `last_applied` and visible state as one. -/
theorem apply_twice_is_once (w : World) (i j : Nat) (hij : w.procs j = w.procs i)
    (hj : judge w.pk.applied (w.procs i) = .proceed) :
    (runEv w (ingest i ++ ingest j)).pk.applied = (runEv w (ingest i)).pk.applied ∧
    (runEv w (ingest i ++ ingest j)).pk.visible = (runEv w (ingest i)).pk.visible := by
  have h1 : (runEv w (ingest i)).pk.applied = some (w.procs i) := by
    simp [ingest, runEv, step, hj, Lwt.execute, flip]
  have hp : (runEv w (ingest i)).procs = w.procs := by
    simp [ingest, runEv, step, hj]
  rw [runEv_append]
  apply redelivery_noop
  rw [h1, hp, hij]

/-! ## Visibility -/

/-- **Nothing becomes visible except at a flip.** -/
theorem visible_only_at_flip (w : World) (e : Ev) (h : (step w e).pk.visible ≠ w.pk.visible) :
    ∃ i, e = .flip i := by
  cases e with
  | read i => exact absurd rfl h
  | stage i => exact absurd rfl h
  | flip i => exact ⟨i, rfl⟩

/-- **What is visible is always the last applied version** (the flip writes both in one unit). -/
theorem visible_is_applied (w : World) (h : w.pk.visible = w.pk.applied) (e : Ev) :
    (step w e).pk.visible = (step w e).pk.applied := by
  cases e with
  | read i => exact h
  | stage i => exact h
  | flip i =>
    simp only [step]
    split
    · split
      · unfold Lwt.execute
        split
        · rfl
        · exact h
      · exact h
    · exact h

/-! ## GAP-18 and GAP-19 as failed theorems -/

/-- The code's flip (`learner_ingest.rs:236-282`): judged on the earlier read, then written
    unconditionally. -/
def codeStep (w : World) : Ev → World
  | .flip i =>
    match w.reads i with
    | some r =>
      if judge r (w.procs i) = .proceed then
        { w with pk := { w.pk with applied := some (w.procs i), visible := some (w.procs i) } }
      else w
    | none => w
  | e => step w e

/-- Version 1 is applied; ingest 0 brings version 3, ingest 1 brings version 2. -/
def w0 : World := ⟨⟨some ⟨1, 10⟩, some ⟨1, 10⟩, []⟩, fun i => if i = 0 then ⟨3, 30⟩ else ⟨2, 20⟩,
  fun _ => none⟩

def race : List Ev := [.read 0, .read 1, .flip 0, .flip 1]

/-- **GAP-18**: both ingests read version 1; version 3 flips, then version 2 flips over it with the
    code's unconditional write, so `last_applied` regresses from 3 to 2.  The CAS refuses the
    second flip and keeps 3. -/
theorem check_then_blind_flip_regresses :
    (race.foldl codeStep w0).pk.applied = some ⟨2, 20⟩ ∧
    ver ((race.take 3).foldl codeStep w0).pk.applied > ver (race.foldl codeStep w0).pk.applied ∧
    (runEv w0 race).pk.applied = some ⟨3, 30⟩ := by
  decide

/-- The code's judgement: versions only (`learner_ingest.rs:244-264`). -/
def codeJudge (read : Option Applied) (p : Applied) : Verdict :=
  match read with
  | none => .proceed
  | some a =>
    if p.version < a.version then .older
    else if p.version = a.version then .duplicate
    else .proceed

/-- **GAP-19**: the same version with other content is an idempotent no-op to the code (reported
    with counts as if applied); the decided judgement refuses it as equivocation. -/
theorem code_judge_hides_equivocation :
    codeJudge (some ⟨2, 7⟩) ⟨2, 8⟩ = .duplicate ∧ judge (some ⟨2, 7⟩) ⟨2, 8⟩ = .equivocation := by
  decide

/-- Non-vacuity: a newer pack proceeds and its flip applies; a redelivery is a duplicate. -/
example : (runEv w0 (ingest 0)).pk.applied = some ⟨3, 30⟩ ∧
    (runEv w0 (ingest 0)).pk.visible = some ⟨3, 30⟩ ∧
    judge (some ⟨3, 30⟩) ⟨3, 30⟩ = .duplicate := by
  decide

example : applied (runAll (⟨some ⟨1, 10⟩, none, []⟩ : Pack)
    ([⟨3, 30⟩, ⟨2, 20⟩, ⟨4, 40⟩].map (flip (some ⟨1, 10⟩)))).2 ≤ 1 :=
  at_most_one_flip_per_read _ _ (by decide) _

/-! ## The store is the database (Round 28)

Durable learner state lives in app-owned Ferrosa tables, never in files (answers.md Round 28).
A pack version's rows are staged under the key `(version, digest)`; the flip is one conditional
write (F-04) on an applied-pointer row; readers read the rows under the pointer's key.  Each
write is atomic and durable once acknowledged (the database's contract), so a crash is a stop
after any prefix of the events, and the theorems below hold at every reachable state, which is
every crash point.  Recovery is `clean`, which deletes the rows of a superseded key. -/

section Database

/-- What a pack version contains.  The digest names the content, so `(version, digest)` fixes
    the rows; `ids` lists the row ids that carry a row. -/
structure Spec where
  payload : Applied → Nat → Option Nat
  ids : Applied → List Nat
  supp : ∀ a n, payload a n ≠ none → n ∈ ids a

/-- The tables: the applied-version pointer row, and staged rows keyed by `(version, digest)`. -/
structure Db where
  pointer : Option Applied
  rows : Applied → Nat → Option Nat

/-- What a reader sees: the rows under the pointer's key, and nothing before the first flip. -/
def Db.visible (d : Db) : Nat → Option Nat :=
  match d.pointer with
  | none => fun _ => none
  | some a => d.rows a

/-- Upsert row `n` of key `a`. -/
def Db.upsert (d : Db) (a : Applied) (n : Nat) (v : Option Nat) : Db :=
  { d with rows := fun b m => if b = a ∧ m = n then v else d.rows b m }

/-- Delete every row of key `a`. -/
def Db.dropKey (d : Db) (a : Applied) : Db :=
  { d with rows := fun b m => if b = a then none else d.rows b m }

/-- The flip: `UPDATE applied SET pointer = p IF pointer = read`. -/
def dbFlip (read : Option Applied) (p : Applied) : Lwt Db :=
  ⟨fun d => d.pointer == read, fun d => { d with pointer := some p }⟩

/-- An event: ingest `i` reads the pointer, upserts row `n` of its pack, or flips; or recovery
    deletes the rows of key `a`. -/
inductive DEv where
  | read (i : Nat)
  | stage (i n : Nat)
  | flip (i : Nat)
  | clean (a : Applied)
  deriving DecidableEq, Repr

/-- The tables, each ingest's pack, what each has read, and which rows each has staged. -/
structure DWorld where
  db : Db
  procs : Nat → Applied
  reads : Nat → Option (Option Applied)
  done : Nat → List Nat

/-- One event.  An ingest flips only after staging every row of its pack (program order).
    `clean` deletes only the rows of a key that is not the pointer's and not newer than it. -/
def dstep (sp : Spec) (w : DWorld) : DEv → DWorld
  | .read i => { w with reads := fun j => if j = i then some w.db.pointer else w.reads j }
  | .stage i n =>
    { w with
      db := w.db.upsert (w.procs i) n (sp.payload (w.procs i) n)
      done := fun j => if j = i then n :: w.done j else w.done j }
  | .flip i =>
    match w.reads i with
    | some r =>
      if judge r (w.procs i) = .proceed ∧ (∀ n ∈ sp.ids (w.procs i), n ∈ w.done i) then
        { w with db := ((dbFlip r (w.procs i)).execute w.db).1 }
      else w
    | none => w
  | .clean a =>
    match w.db.pointer with
    | some p =>
      if a ≠ p ∧ a.version ≤ p.version then { w with db := w.db.dropKey a } else w
    | none => w

def druns (sp : Spec) (w : DWorld) (es : List DEv) : DWorld := es.foldl (dstep sp) w

/-- The pointer never moves down. -/
theorem dstep_monotone (sp : Spec) (w : DWorld) (e : DEv) :
    ver w.db.pointer ≤ ver (dstep sp w e).db.pointer := by
  cases e with
  | read i => exact Nat.le_refl _
  | stage i n => exact Nat.le_refl _
  | clean a =>
    simp only [dstep]
    split
    · split <;> exact Nat.le_refl _
    · exact Nat.le_refl _
  | flip i =>
    simp only [dstep]
    split
    · rename_i r _
      split
      · rename_i hg
        unfold Lwt.execute
        split
        · rename_i hc
          have hr : w.db.pointer = r := by simpa [dbFlip] using hc
          have := judge_proceed hg.1
          simp only [dbFlip]
          rw [hr]; exact Nat.le_of_lt this
        · exact Nat.le_refl _
      · exact Nat.le_refl _
    · exact Nat.le_refl _

/-- The invariant: every stored row is its key's row; the pointer's key is complete; and each
    ingest's staged rows are still there, unless its pack is no newer than the pointer (then its
    flip can never apply). -/
def Inv (sp : Spec) (w : DWorld) : Prop :=
  (∀ a n v, w.db.rows a n = some v → sp.payload a n = some v) ∧
  (∀ a, w.db.pointer = some a → ∀ n, w.db.rows a n = sp.payload a n) ∧
  (∀ i, (∀ n ∈ w.done i, w.db.rows (w.procs i) n = sp.payload (w.procs i) n) ∨
        ver (some (w.procs i)) ≤ ver w.db.pointer)

/-- A sound key whose staged ids cover its pack is complete. -/
theorem complete_of_staged (sp : Spec) (d : Db) (a : Applied) (ns : List Nat)
    (h1 : ∀ a n v, d.rows a n = some v → sp.payload a n = some v)
    (hcov : ∀ n ∈ sp.ids a, n ∈ ns) (hs : ∀ n ∈ ns, d.rows a n = sp.payload a n) (m : Nat) :
    d.rows a m = sp.payload a m := by
  by_cases hm : m ∈ sp.ids a
  · exact hs m (hcov m hm)
  · have hp : sp.payload a m = none := by
      cases hq : sp.payload a m with
      | none => rfl
      | some _ => exact absurd (sp.supp a m (by simp [hq])) hm
    cases hr : d.rows a m with
    | none => rw [hp]
    | some v => have := h1 a m v hr; rw [hp] at this; cases this

theorem inv_stage (sp : Spec) (w : DWorld) (h : Inv sp w) (i n : Nat) :
    Inv sp (dstep sp w (.stage i n)) := by
  obtain ⟨h1, h2, h3⟩ := h
  have keep : ∀ b m, w.db.rows b m = sp.payload b m →
      (if b = w.procs i ∧ m = n then sp.payload (w.procs i) n else w.db.rows b m) =
        sp.payload b m := by
    intro b m hb
    split
    · rename_i hc; obtain ⟨rfl, rfl⟩ := hc; rfl
    · exact hb
  refine ⟨?_, ?_, ?_⟩
  · intro b m v hv
    simp only [dstep, Db.upsert] at hv
    split at hv
    · rename_i hc; obtain ⟨rfl, rfl⟩ := hc; exact hv
    · exact h1 b m v hv
  · intro b hb m
    simp only [dstep, Db.upsert]
    exact keep b m (h2 b hb m)
  · intro j
    simp only [dstep, Db.upsert]
    rcases h3 j with hl | hr
    · left
      intro m hm
      by_cases hj : j = i
      · subst hj
        simp only [ite_true] at hm
        rcases List.mem_cons.mp hm with rfl | hm'
        · simp
        · exact keep _ _ (hl m hm')
      · simp only [hj, ite_false] at hm
        exact keep _ _ (hl m hm)
    · right; exact hr

theorem inv_flip (sp : Spec) (w : DWorld) (h : Inv sp w) (i : Nat) :
    Inv sp (dstep sp w (.flip i)) := by
  obtain ⟨h1, h2, h3⟩ := h
  simp only [dstep]
  split
  · rename_i r _
    split
    · rename_i hg
      unfold Lwt.execute
      split
      · rename_i hc
        have hr : w.db.pointer = r := by simpa [dbFlip] using hc
        have hlt := judge_proceed hg.1
        refine ⟨h1, ?_, ?_⟩
        · intro b hb m
          simp only [dbFlip, Option.some.injEq] at hb
          subst hb
          rcases h3 i with hl | hv
          · exact complete_of_staged sp w.db _ (w.done i) h1 hg.2 hl m
          · rw [hr] at hv; exact absurd hv (Nat.not_le.mpr hlt)
        · intro j
          rcases h3 j with hl | hv
          · left; exact hl
          · right
            simp only [dbFlip]
            rw [hr] at hv
            exact Nat.le_trans hv (Nat.le_of_lt hlt)
      · exact ⟨h1, h2, h3⟩
    · exact ⟨h1, h2, h3⟩
  · exact ⟨h1, h2, h3⟩

theorem inv_clean (sp : Spec) (w : DWorld) (h : Inv sp w) (a : Applied) :
    Inv sp (dstep sp w (.clean a)) := by
  obtain ⟨h1, h2, h3⟩ := h
  simp only [dstep]
  split
  · rename_i p hp
    split
    · rename_i hg
      refine ⟨?_, ?_, ?_⟩
      · intro b m v hv
        simp only [Db.dropKey] at hv
        split at hv
        · cases hv
        · exact h1 b m v hv
      · intro b hb m
        simp only [Db.dropKey] at hb ⊢
        rw [hp] at hb
        have hba : b ≠ a := by
          intro he; subst he; simp at hb; exact hg.1 hb.symm
        simp only [hba, ite_false]
        exact h2 b (by rw [hp]; exact hb) m
      · intro j
        simp only [Db.dropKey]
        by_cases hj : w.procs j = a
        · right; rw [hp, hj]; simp only [ver]; omega
        · rcases h3 j with hl | hv
          · left; intro m hm; simp only [hj, ite_false]; exact hl m hm
          · right; exact hv
    · exact ⟨h1, h2, h3⟩
  · exact ⟨h1, h2, h3⟩

theorem inv_step (sp : Spec) (w : DWorld) (h : Inv sp w) : ∀ e, Inv sp (dstep sp w e)
  | .read _ => h
  | .stage i n => inv_stage sp w h i n
  | .flip i => inv_flip sp w h i
  | .clean a => inv_clean sp w h a

theorem inv_runs (sp : Spec) : ∀ (es : List DEv) (w : DWorld), Inv sp w → Inv sp (druns sp w es)
  | [], _, h => h
  | e :: es, w, h => inv_runs sp es (dstep sp w e) (inv_step sp w h e)

/-- An empty store, before any ingest. -/
def dempty (procs : Nat → Applied) : DWorld :=
  ⟨⟨none, fun _ _ => none⟩, procs, fun _ => none, fun _ => []⟩

theorem inv_empty (sp : Spec) (procs : Nat → Applied) : Inv sp (dempty procs) := by
  refine ⟨?_, ?_, ?_⟩
  · intro _ _ _ hv; cases hv
  · intro _ hb; cases hb
  · intro _; left; intro _ hm; cases hm

/-- What a reader sees is exactly one whole version: nothing before the first flip, then the
    complete rows of the version the pointer names. -/
theorem visible_is_a_whole_version (sp : Spec) (w : DWorld) (h : Inv sp w) :
    (w.db.pointer = none ∧ ∀ n, w.db.visible n = none) ∨
    ∃ a, w.db.pointer = some a ∧ ∀ n, w.db.visible n = sp.payload a n := by
  cases hp : w.db.pointer with
  | none => left; exact ⟨rfl, fun n => by simp [Db.visible, hp]⟩
  | some a => right; exact ⟨a, rfl, fun n => by simp only [Db.visible, hp]; exact h.2.1 a hp n⟩

/-- **MEM-22 on the database: no crash point shows part of a version.**  For any interleaving of
    any number of ingests and recoveries, stopped anywhere, a reader sees nothing or the complete
    rows of exactly one version. -/
theorem db_never_shows_a_partial_version (sp : Spec) (procs : Nat → Applied) (es : List DEv) :
    let w := druns sp (dempty procs) es
    (w.db.pointer = none ∧ ∀ n, w.db.visible n = none) ∨
    ∃ a, w.db.pointer = some a ∧ ∀ n, w.db.visible n = sp.payload a n :=
  visible_is_a_whole_version sp _ (inv_runs sp es _ (inv_empty sp procs))

theorem druns_append (sp : Spec) (w : DWorld) (a b : List DEv) :
    druns sp w (a ++ b) = druns sp (druns sp w a) b := by
  simp [druns, List.foldl_append]

theorem druns_monotone (sp : Spec) : ∀ (es : List DEv) (w : DWorld),
    ver w.db.pointer ≤ ver (druns sp w es).db.pointer
  | [], _ => Nat.le_refl _
  | e :: es, w => Nat.le_trans (dstep_monotone sp w e) (druns_monotone sp es (dstep sp w e))

/-- **The applied version never decreases on the database store**, at any crash point. -/
theorem db_prefix_monotone (sp : Spec) (w : DWorld) (es₁ es₂ : List DEv) :
    ver (druns sp w es₁).db.pointer ≤ ver (druns sp w (es₁ ++ es₂)).db.pointer := by
  rw [druns_append]; exact druns_monotone sp es₂ _

/-! ### Non-vacuity -/

/-- Two rows per version; row `n` of `(v, c)` is `10·c + n`. -/
def sp0 : Spec where
  payload a n := if n < 2 then some (10 * a.content + n) else none
  ids _ := [0, 1]
  supp a n h := by
    by_cases hn : n < 2
    · simp only [List.mem_cons, List.mem_nil_iff, or_false]; omega
    · simp [hn] at h

/-- Ingest 0 brings `(2, 5)`, ingest 1 brings `(1, 3)`; both read the empty pointer, stage
    interleaved, 0 flips, 1's flip is refused by the CAS, and recovery cleans 1's rows. -/
def sched : List DEv :=
  [.read 0, .read 1, .stage 0 0, .stage 1 0, .stage 0 1, .stage 1 1, .flip 0, .flip 1,
   .clean ⟨1, 3⟩]

def procs0 : Nat → Applied := fun i => if i = 0 then ⟨2, 5⟩ else ⟨1, 3⟩

example :
    (druns sp0 (dempty procs0) sched).db.pointer = some ⟨2, 5⟩ ∧
    (druns sp0 (dempty procs0) sched).db.visible 0 = some 50 ∧
    (druns sp0 (dempty procs0) sched).db.visible 1 = some 51 ∧
    (druns sp0 (dempty procs0) sched).db.rows ⟨1, 3⟩ 0 = none ∧
    (druns sp0 (dempty procs0) (sched.take 5)).db.visible 0 = none := by
  decide

/-! ### GAP-20 on the database: a row-by-row flip -/

/-- An apply with no staging writes each row straight into the table readers see. -/
def rowWise (tbl : Nat → Option Nat) : List (Nat × Nat) → Nat → Option Nat
  | [] => tbl
  | (n, v) :: rs => rowWise (fun m => if m = n then some v else tbl m) rs

/-- **GAP-20 (no BATCH, rows written in place):** version 1 is `0 ↦ 10, 1 ↦ 11`; applying
    version 2 (`0 ↦ 20, 1 ↦ 21`) row by row and stopping after the first row leaves
    `0 ↦ 20, 1 ↦ 11`, which is neither version.  The staged design above never shows it. -/
theorem row_by_row_flip_exposes_a_mix :
    let v1 : Nat → Option Nat := fun m => if m = 0 then some 10 else if m = 1 then some 11 else none
    let t := rowWise v1 [(0, 20)]
    t 0 = some 20 ∧ t 1 = some 11 ∧ t 0 ≠ v1 0 ∧ t 1 ≠ some 21 := by
  decide

end Database

/-! ## GAP-20 in the file store (superseded by Round 28) -/

section FileStore

open FerrosaFoundations.Crash FerrosaFoundations.AtomicPublish

/-- The landing directory of `peer_cli.rs`'s `DirPackApplyStore`: the staged pack at `⟨0, 1⟩`
    (inode 0) and `versions.json` at `⟨0, 3⟩` (inode 1, no version yet), both durable. -/
def fsCli : FS :=
  ⟨fun q => if q = ⟨0, 1⟩ then some (.file 0) else if q = ⟨0, 3⟩ then some (.file 1) else none,
   fun q => if q = ⟨0, 1⟩ then some (.file 0) else if q = ⟨0, 3⟩ then some (.file 1) else none,
   fun j => if j = 0 then [7] else [],
   fun j => if j = 0 then [7] else [],
   2⟩

/-- `DirPackApplyStore::flip` (`peer_cli.rs:208-215`): rename the staged file to the applied
    name, then write `versions.json` through a temp and rename it.  No fsync anywhere. -/
def cliFlip : List Op :=
  [.rename ⟨0, 1⟩ ⟨0, 2⟩, .create ⟨0, 4⟩, .write 2 [5], .rename ⟨0, 4⟩ ⟨0, 3⟩]

/-- **GAP-20 on F-05**: the file store's flip is two renames and neither is made durable.  A
    crash that keeps the `versions.json` rename and drops the pack's records version 5 as applied
    while the applied pack is absent; a redelivery of version 5 is then judged a duplicate, so the
    pack is never applied.  Round 28 retires the file store: the fix is the database store above,
    not a hardened file store. -/
theorem two_rename_flip_loses_pack :
    let adv : Adversary := ⟨fun q => q == ⟨0, 3⟩ || q == ⟨0, 4⟩, fun j => if j = 2 then [5] else []⟩
    let fs := crash adv (run fsCli cliFlip)
    observe fs ⟨0, 3⟩ = .file [5] ∧ observe fs ⟨0, 2⟩ = .absent ∧
      codeJudge (some ⟨5, 0⟩) ⟨5, 77⟩ = .duplicate := by
  decide

end FileStore

end FerrosaFormal.Memory.LearnerIngest
