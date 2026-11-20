/-!
# MEM-25 — The retention sweep covers every tenant, and only under that tenant

Sources:
* `ferrosa-memory/specs/memory-lifecycle.md` (Phase 4 table: `purge_expired_retractions`
  hard-deletes retractions whose `restorable_until` has elapsed, in the `decay-forget` job);
* `ferrosa-memory/specs/todo/feat-forget-memory.md` "Purge policy & configuration"
  (`restorable_until = retracted_at + retract_purge_days`) and T-FORGET-012 (the journal
  recovery sweep);
* `specs/formal-candidates/answers.md`:
  - Q-RET-08 — the decay-forget job is deployed and iterates the tenant registry; it must purge
    expired retractions and recover forgets within one sweep period;
  - F-4 — the registrar is the only tenantless worker, and it may only create or read registry
    rows; batch jobs iterate the registry and run each unit under that tenant's context;
  - Q-RET-04 / -05 — the forget journal always rolls forward (recovery finishes it).

Model choices, stated rather than hidden:
* "Elapsed" is `restorableUntil ≤ now` (`Expired`).  The boundary convention (F-11, `<` vs `≤`)
  is not fixed by the spec; with the other convention only `purged_within_one_period`'s
  inequality shifts by one tick.
* The registry is read once at the start of a sweep (`sweepPlan s.registry`); a tenant
  registered mid-sweep is covered by the next sweep.
* Recovery is modelled by its contract (every unfinished journal ends finished, none is lost),
  not by the per-step effects of the forget it replays; those are MEM-02 / MEM-04.

Headline theorems:
* `sweep_covers_every_registered_tenant` — after one sweep, no registered tenant holds an
  expired retraction or an unfinished journal;
* `sweep_keeps_the_restore_window` — nothing still restorable is purged;
* `exec_tenant_scoped`, `sweep_touches_only_registered` — each unit changes only the tenant
  whose context it runs under; unregistered tenants are untouched;
* `sweep_plan_admissible`, `tenantless_cannot_touch_tenant_data` — the sweep never runs
  tenantless; only the registrar may, and then only on registry rows (F-4);
* `purged_within_one_period` — with sweeps every `P` ticks, a retraction is gone by the first
  sweep at or after it expires, which is less than `P` after expiry;
* `random_tenant_sweep_misses_everyone` — the GAP-04 shape (one sweep under a fresh, unregistered
  tenant id) leaves every registered tenant untouched, and the concrete example shows the
  coverage theorem failing for it.
-/
namespace FerrosaFormal.Memory.Retention

abbrev Tid := Nat

structure Retraction where
  entity : Nat
  restorableUntil : Nat
  deriving DecidableEq, Repr

structure Journal where
  id : Nat
  finished : Bool
  deriving DecidableEq, Repr

structure TenantData where
  retractions : List Retraction
  journals : List Journal

structure Store where
  registry : List Tid
  data : Tid → TenantData

/-- The restore window has elapsed. -/
def Expired (now : Nat) (r : Retraction) : Prop := r.restorableUntil ≤ now

/-- `purge_expired_retractions`, on one tenant's data. -/
def purgeData (now : Nat) (d : TenantData) : TenantData :=
  { d with retractions := d.retractions.filter fun r => decide (now < r.restorableUntil) }

/-- `recover_unfinished_forgets`, on one tenant's data: every journal rolls forward. -/
def recoverData (d : TenantData) : TenantData :=
  { d with journals := d.journals.map fun j => { j with finished := true } }

def update (s : Store) (t : Tid) (f : TenantData → TenantData) : Store :=
  { s with data := fun u => if u = t then f (s.data t) else s.data u }

/-! ## Contexts, workers and admissible units (F-4) -/

inductive Ctx where
  | tenant (t : Tid)
  | tenantless
  deriving DecidableEq, Repr

inductive Op where
  | purgeExpired (now : Nat)
  | recoverForgets
  | createRegistryRow (t : Tid)
  | readRegistry
  deriving DecidableEq, Repr

inductive Worker where
  | registrar
  | sweep
  | indexer
  | consolidation
  | batch
  deriving DecidableEq, Repr

inductive Refusal where
  | needsTenant
  | registryIsTenantless
  deriving DecidableEq, Repr

/-- Storage operations, scoped by the context they run under.  Tenant data needs a tenant
    context; registry rows need the tenantless one. -/
def exec : Ctx → Op → Store → Except Refusal Store
  | .tenant t, .purgeExpired now, s => .ok (update s t (purgeData now))
  | .tenant t, .recoverForgets, s => .ok (update s t recoverData)
  | .tenant _, .createRegistryRow _, _ => .error .registryIsTenantless
  | .tenant _, .readRegistry, _ => .error .registryIsTenantless
  | .tenantless, .purgeExpired _, _ => .error .needsTenant
  | .tenantless, .recoverForgets, _ => .error .needsTenant
  | .tenantless, .createRegistryRow t, s =>
      .ok (if t ∈ s.registry then s else { s with registry := s.registry ++ [t] })
  | .tenantless, .readRegistry, s => .ok s

/-- One unit of work: who runs it, under which context, doing what. -/
structure Unit where
  worker : Worker
  ctx : Ctx
  op : Op

/-- F-4: a tenantless unit is the registrar creating or reading registry rows. -/
def Admissible (u : Unit) : Prop :=
  u.ctx = .tenantless →
    u.worker = .registrar ∧ (u.op = .readRegistry ∨ ∃ t, u.op = .createRegistryRow t)

/-- The sweep: for each registered tenant, purge then recover, under that tenant. -/
def sweepPlan (reg : List Tid) (now : Nat) : List Unit :=
  reg.flatMap fun t => [⟨.sweep, .tenant t, .purgeExpired now⟩, ⟨.sweep, .tenant t, .recoverForgets⟩]

def run : List Unit → Store → Except Refusal Store
  | [], s => .ok s
  | u :: us, s => match exec u.ctx u.op s with
    | .ok s' => run us s'
    | .error e => .error e

/-- The sweep's effect, tenant by tenant. -/
def sweepData (now : Nat) : List Tid → Store → Store
  | [], s => s
  | t :: ts, s => sweepData now ts (update (update s t (purgeData now)) t recoverData)

/-- What the sweep at `now` leaves behind. -/
def sweep (now : Nat) (s : Store) : Store := sweepData now s.registry s

/-! ## The plan is admissible and runs to completion -/

theorem sweep_plan_admissible (reg : List Tid) (now : Nat) :
    ∀ u ∈ sweepPlan reg now, Admissible u ∧ u.ctx ≠ .tenantless := by
  intro u hu
  simp only [sweepPlan, List.mem_flatMap, List.mem_cons, List.not_mem_nil, or_false] at hu
  obtain ⟨t, _, rfl | rfl⟩ := hu <;> exact ⟨fun h => (by cases h), fun h => (by cases h)⟩

theorem run_sweepPlan (now : Nat) :
    ∀ (reg : List Tid) (s : Store), run (sweepPlan reg now) s = .ok (sweepData now reg s)
  | [], _ => rfl
  | t :: ts, s => by
      simp only [sweepPlan, List.flatMap_cons, List.cons_append, List.nil_append] at *
      exact run_sweepPlan now ts _

/-- The sweep never refuses, so it cannot fail quietly into "nothing happened". -/
theorem sweep_runs (now : Nat) (s : Store) : run (sweepPlan s.registry now) s = .ok (sweep now s) :=
  run_sweepPlan now s.registry s

/-! ## Scoping -/

theorem update_other (s : Store) (t u : Tid) (f : TenantData → TenantData) (h : u ≠ t) :
    (update s t f).data u = s.data u := by
  simp [update, h]

theorem update_same (s : Store) (t : Tid) (f : TenantData → TenantData) :
    (update s t f).data t = f (s.data t) := by
  simp [update]

/-- **A unit under tenant `t` changes only tenant `t`'s data, and never the registry.** -/
theorem exec_tenant_scoped {t : Tid} {op : Op} {s s' : Store} (h : exec (.tenant t) op s = .ok s') :
    s'.registry = s.registry ∧ ∀ u, u ≠ t → s'.data u = s.data u := by
  cases op <;> simp [exec] at h <;> subst h <;>
    exact ⟨rfl, fun u hu => update_other _ _ _ _ hu⟩

/-- **A tenantless unit never touches tenant data.** -/
theorem tenantless_cannot_touch_tenant_data {op : Op} {s s' : Store}
    (h : exec .tenantless op s = .ok s') : s'.data = s.data := by
  cases op <;> simp [exec] at h
  · subst h; split <;> rfl
  · subst h; rfl

theorem sweepData_registry (now : Nat) :
    ∀ (reg : List Tid) (s : Store), (sweepData now reg s).registry = s.registry
  | [], _ => rfl
  | _ :: ts, _ => sweepData_registry now ts _

theorem sweepData_untouched (now : Nat) :
    ∀ (reg : List Tid) (s : Store) (u : Tid), u ∉ reg → (sweepData now reg s).data u = s.data u
  | [], _, _, _ => rfl
  | t :: ts, s, u, hu => by
      have hne : u ≠ t := fun h => hu (h ▸ List.mem_cons_self ..)
      simp only [sweepData]
      rw [sweepData_untouched now ts _ u (fun h => hu (List.mem_cons_of_mem _ h)),
        update_other _ _ _ _ hne, update_other _ _ _ _ hne]

/-- **The sweep touches only registered tenants.** -/
theorem sweep_touches_only_registered (now : Nat) (s : Store) (u : Tid) (hu : u ∉ s.registry) :
    (sweep now s).data u = s.data u :=
  sweepData_untouched now s.registry s u hu

/-! ## Coverage -/

/-- A tenant's data after its sweep: nothing expired, nothing unfinished. -/
def Clean (now : Nat) (d : TenantData) : Prop :=
  (∀ r ∈ d.retractions, ¬ Expired now r) ∧ ∀ j ∈ d.journals, j.finished = true

theorem clean_after_unit (now : Nat) (d : TenantData) : Clean now (recoverData (purgeData now d)) := by
  constructor
  · intro r hr
    simp only [recoverData, purgeData, List.mem_filter, decide_eq_true_eq] at hr
    simp only [Expired]
    omega
  · intro j hj
    simp only [recoverData, List.mem_map] at hj
    obtain ⟨_, _, rfl⟩ := hj
    rfl

theorem sweepData_clean (now : Nat) :
    ∀ (reg : List Tid) (s : Store) (t : Tid), t ∈ reg → Clean now ((sweepData now reg s).data t)
  | [], _, _, h => absurd h (List.not_mem_nil)
  | x :: ts, s, t, h => by
      simp only [sweepData]
      by_cases ht : t ∈ ts
      · exact sweepData_clean now ts _ t ht
      · have htx : t = x := by
          rcases List.mem_cons.mp h with h | h
          · exact h
          · exact absurd h ht
        subst htx
        rw [sweepData_untouched now ts _ t ht, update_same, update_same]
        exact clean_after_unit now _

/-- **Every registered tenant is swept.**  After one sweep at `now`, no registered tenant holds
    a retraction whose restore window has elapsed, nor an unfinished forget journal. -/
theorem sweep_covers_every_registered_tenant (now : Nat) (s : Store) (t : Tid)
    (ht : t ∈ s.registry) :
    (∀ r ∈ ((sweep now s).data t).retractions, ¬ Expired now r) ∧
      ∀ j ∈ ((sweep now s).data t).journals, j.finished = true :=
  sweepData_clean now s.registry s t ht

/-- **The restore window is honoured**: a retraction still restorable at `now` survives. -/
theorem sweep_keeps_the_restore_window (now : Nat) :
    ∀ (reg : List Tid) (s : Store) (t : Tid) (r : Retraction), r ∈ (s.data t).retractions →
      now < r.restorableUntil → r ∈ ((sweepData now reg s).data t).retractions
  | [], _, _, _, h, _ => h
  | x :: ts, s, t, r, h, hr => by
      simp only [sweepData]
      apply sweep_keeps_the_restore_window now ts _ t r _ hr
      by_cases htx : t = x
      · subst htx
        rw [update_same, update_same]
        simp only [recoverData, purgeData, List.mem_filter, decide_eq_true_eq]
        exact ⟨h, hr⟩
      · rw [update_other _ _ _ _ htx, update_other _ _ _ _ htx]
        exact h

/-- **No journal is lost**: recovery keeps every journal, by id. -/
theorem sweep_keeps_journal_ids (now : Nat) :
    ∀ (reg : List Tid) (s : Store) (t : Tid),
      ((sweepData now reg s).data t).journals.map Journal.id = (s.data t).journals.map Journal.id
  | [], _, _ => rfl
  | x :: ts, s, t => by
      simp only [sweepData]
      rw [sweep_keeps_journal_ids now ts _ t]
      by_cases htx : t = x
      · subst htx
        rw [update_same, update_same]
        simp [recoverData, purgeData, Function.comp_def]
      · rw [update_other _ _ _ _ htx, update_other _ _ _ _ htx]

/-! ## Within one sweep period -/

/-- With sweeps at `0, P, 2P, …`, every expiry time `e` is followed by a sweep at or after `e`
    and less than `P` later. -/
theorem next_sweep_within_period (e P : Nat) (hP : 0 < P) : ∃ k, e ≤ P * k ∧ P * k < e + P := by
  refine ⟨(e + P - 1) / P, ?_⟩
  have hdm := Nat.div_add_mod (e + P - 1) P
  have hmod := Nat.mod_lt (e + P - 1) hP
  generalize P * ((e + P - 1) / P) = m at hdm ⊢
  generalize (e + P - 1) % P = r at hdm hmod
  omega

/-- **Purged within one sweep period.**  Sweeping every `P > 0` ticks, a registered tenant's
    retraction that expires at `e` is gone after the sweep at the first multiple of `P` at or
    after `e`, which falls before `e + P`. -/
theorem purged_within_one_period (P : Nat) (hP : 0 < P) (r : Retraction) :
    ∃ k, r.restorableUntil ≤ P * k ∧ P * k < r.restorableUntil + P ∧
      ∀ (s : Store) (t : Tid), t ∈ s.registry → r ∉ ((sweep (P * k) s).data t).retractions := by
  obtain ⟨k, hk1, hk2⟩ := next_sweep_within_period r.restorableUntil P hP
  exact ⟨k, hk1, hk2, fun s t ht hr =>
    (sweep_covers_every_registered_tenant (P * k) s t ht).1 r hr hk1⟩

/-! ## GAP-04: a sweep under a fresh tenant id covers nobody -/

/-- The shape on `main`: one pass under a single context whose tenant is a fresh id. -/
def randomTenantSweep (now : Tid) (fresh : Tid) (s : Store) : Store := sweepData now [fresh] s

/-- **Such a sweep leaves every registered tenant exactly as it was.** -/
theorem random_tenant_sweep_misses_everyone (now fresh : Nat) (s : Store)
    (hfresh : fresh ∉ s.registry) (t : Tid) (ht : t ∈ s.registry) :
    (randomTenantSweep now fresh s).data t = s.data t :=
  sweepData_untouched now [fresh] s t (by
    intro h
    rcases List.mem_cons.mp h with h | h
    · exact hfresh (h ▸ ht)
    · exact absurd h List.not_mem_nil)

/-! ## Non-vacuity -/

/-- Tenant 1 is registered and holds a retraction expired at 5 and one restorable until 50, and
    an unfinished journal. -/
def exampleStore : Store where
  registry := [1]
  data t := if t = 1 then ⟨[⟨10, 5⟩, ⟨11, 50⟩], [⟨7, false⟩]⟩ else ⟨[], []⟩

/-- The hypotheses hold and the sweep does its job: at time 10 the expired retraction is gone,
    the restorable one stays, and the journal is finished. -/
example : ((sweep 10 exampleStore).data 1).retractions = [⟨11, 50⟩] ∧
    ((sweep 10 exampleStore).data 1).journals = [⟨7, true⟩] := by
  decide

/-- The guard bites: the GAP-04 sweep under fresh tenant 99 leaves the expired retraction in
    place, so the coverage property fails for it. -/
example : ⟨10, 5⟩ ∈ ((randomTenantSweep 10 99 exampleStore).data 1).retractions ∧
    Expired 10 ⟨10, 5⟩ := by
  refine ⟨?_, by simp [Expired]⟩
  rw [random_tenant_sweep_misses_everyone 10 99 exampleStore (by decide) 1 (by decide)]
  decide

/-- A tenantless purge is refused, and a registrar row creation is admitted. -/
example : exec .tenantless (.purgeExpired 10) exampleStore = .error .needsTenant := rfl
example : Admissible ⟨.registrar, .tenantless, .createRegistryRow 2⟩ :=
  fun _ => ⟨rfl, .inr ⟨2, rfl⟩⟩
example : ¬ Admissible ⟨.sweep, .tenantless, .purgeExpired 10⟩ :=
  fun h => by have := (h rfl).1; cases this

end FerrosaFormal.Memory.Retention
