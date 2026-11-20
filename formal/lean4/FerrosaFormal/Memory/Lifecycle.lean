import FerrosaFoundations.ApprovalLedger

/-!
# X-13 — The knowledge lifecycle

Sources, suite `specs/knowledge-tiers/decisions.md` unless noted:

* D16 — the states `proposed ⇄ revisit → approved → expired | superseded`; `rejected` from
  `proposed`, `revisit` and `approved`.  Answer Q-LIFE-01..03 (round 2), actor-checked:
  `Revisit → Proposed` is legal, `Rejected` is terminal (Q-LIFE-04); only a person approves,
  rejects or sends back; the clock expires; approving a newer version supersedes.  Round 27
  amends round 2's "`Proposed → Approved` only via `Revisit`": approval from `proposed` is an
  approved transition, so a person may approve a proposal as it stands.  A send-back is
  available but never required.
* D30 — superseding is automatic, in the same step as the approval.
* D27, D32, D44 — approval sets an expiry; no expiry means Wisdom; a claim carries an expiry from
  creation and approval resets it rather than granting it.  Q-CONTRA-05 (round 10): giving Wisdom
  an expiry makes it Knowledge.
* D34, D36, D46 — stale and expired land in Information, rejection in Data, and rejection is the
  only path to Data; the reasons stay distinguishable (Q-LIFE-05).
* Q-CONTRA-04 (round 10) — `stale` is an explicit state.  Q-CONTRA-31 — retract is a named
  exception to the ladder: it goes straight to `Unavailable` and restore returns to the exact
  prior state.
* D2 (amended), D13 — a tier promotion is curation; it never touches the fact store.
* F-09 — the approval step is the foundation's ledger: an approval is appended by
  `ApprovalLedger.append` with the actor's authenticated context, and the version becomes
  approved only when `authorized` holds for its exact version.  Until then the approval is
  recorded and the version waits (fail closed).

## Modelling choices

* One item; its versions are `vs : Nat → Option V`, with `next` the next version number.  The
  ledger key of the item is `Cfg.item`; F-09 versions are the version numbers.
* Each version stores its state, tier, expiry and demotion reason (`Why`).  The tier is
  stored (D25), not derived, so that its agreement with the state is a theorem
  (`Inv.ok`), not a definition.
* A superseded version lands in Information with reason `superseded`: D46 allows only rejection
  into Data, and no decision names another tier for it.
* `stale` is reached from `approved` by any actor (clock, a stale-checker agent or a person): it
  only demotes.  A stale version can still expire.  D16 draws no other edge out of it.
* A claim (proposed or revisit) expires into Information with reason `nobodyLooked` (D44, D46).
* Retraction stores the prior state and tier.  When a newer version is approved, a retracted
  version whose prior state is `approved` has that prior state superseded too
  (`Cfg.supersedeRetracted`).  Without it, restore re-creates a second approved version
  (`finding_restore_without_supersede_two_approved`): D30 and Q-CONTRA-31 are jointly consistent
  only under this reading.
* The fact store (agent-profiles, D13) is opaque here; no lifecycle event writes it.
-/

namespace FerrosaFormal.Memory.Lifecycle

open FerrosaFoundations.WorkspacePolicy
open FerrosaFoundations.ApprovalLedger

/-! ## States, tiers and the per-version record -/

inductive Tier where
  | data | information | claim | knowledge | wisdom | unavailable
  deriving DecidableEq, Repr

/-- Why a version left Knowledge (D34, D46, Q-LIFE-05). -/
inductive Why where
  | wasTrueThen | nobodyLooked | refused | stale | superseded
  deriving DecidableEq, Repr

inductive St where
  | proposed | revisit | approved | stale | expired | superseded | rejected
  /-- Retracted (Q-CONTRA-31): `Unavailable`, remembering the exact prior state and tier. -/
  | retracted (prior : St) (priorTier : Tier)
  deriving DecidableEq, Repr

/-- The lifecycle state, looking through a retraction. -/
def St.base : St → St
  | .retracted p _ => p
  | s => s

def St.terminal : St → Bool
  | .expired | .superseded | .rejected => true
  | _ => false

def St.isRetracted : St → Bool
  | .retracted _ _ => true
  | _ => false

structure V where
  st : St
  tier : Tier
  expiry : Option Nat
  why : Option Why
  deriving DecidableEq, Repr

/-- The decided agreement of state, tier, expiry and reason for a state that is not retracted. -/
def okBase (s : St) (t : Tier) (e : Option Nat) (w : Option Why) : Prop :=
  match s with
  | .proposed | .revisit => t = .claim ∧ e.isSome ∧ w = none
  | .approved => w = none ∧ ((t = .knowledge ∧ e.isSome) ∨ (t = .wisdom ∧ e = none))
  | .stale => t = .information ∧ w = some .stale
  | .expired => t = .information ∧ (w = some .wasTrueThen ∨ w = some .nobodyLooked)
  | .superseded => t = .information ∧ w = some .superseded
  | .rejected => t = .data ∧ w = some .refused
  | .retracted _ _ => False

def V.ok (x : V) : Prop :=
  match x.st with
  | .retracted p pt => x.tier = .unavailable ∧ okBase p pt x.expiry x.why
  | s => okBase s x.tier x.expiry x.why

def V.baseApproved (x : V) : Prop := x.st.base = .approved

attribute [local simp] okBase V.ok V.baseApproved St.base St.terminal St.isRetracted

/-! ## Actors, acts and the actor table -/

inductive Actor where
  | ctx (c : AuthCtx)
  | clock
  deriving DecidableEq, Repr

def Actor.isPerson : Actor → Bool
  | .ctx c => c.kind == .human
  | .clock => false

def Actor.isCtx : Actor → Bool
  | .ctx _ => true
  | .clock => false

inductive Act where
  | propose (expiry : Nat)
  | sendBack (v : Nat)
  | resubmit (v : Nat)
  | approve (v : Nat) (expiry : Option Nat)
  | reject (v : Nat)
  | expire (v : Nat) (now : Nat)
  | markStale (v : Nat)
  | setExpiry (v : Nat) (e : Nat)
  | retract (v : Nat)
  | restore (v : Nat)
  deriving DecidableEq, Repr

def Act.target : Act → Nat
  | .propose _ => 0
  | .sendBack v | .resubmit v | .approve v _ | .reject v | .expire v _ | .markStale v
  | .setExpiry v _ | .retract v | .restore v => v

/-- **Actor-checked** (Q-LIFE-03): a person approves, rejects, sends back, sets an expiry,
    retracts and restores; an agent or a person proposes and resubmits; the clock expires;
    staleness may come from anyone. -/
def allowed : Act → Actor → Bool
  | .propose _, a | .resubmit _, a => a.isCtx
  | .expire _ _, a => a == .clock
  | .markStale _, _ => true
  | .sendBack _, a | .approve _ _, a | .reject _, a | .setExpiry _ _, a | .retract _, a
  | .restore _, a => a.isPerson

/-! ## Steps -/

structure Cfg where
  item : Nat
  mode : Mode
  /-- Whether supersession reaches a retracted version's prior state (the decided reading). -/
  supersedeRetracted : Bool

structure World where
  vs : Nat → Option V
  next : Nat
  ledger : Ledger
  /-- The fact store (agent-profiles D25, D27): opaque to the tier plane. -/
  facts : List Nat

def World.init (facts : List Nat) : World := ⟨fun _ => none, 0, [], facts⟩

def put (f : Nat → Option V) (i : Nat) (x : V) : Nat → Option V :=
  fun j => if j = i then some x else f j

def claimV (e : Nat) : V := ⟨.proposed, .claim, some e, none⟩

def rejectV (x : V) : V := { x with st := .rejected, tier := .data, why := some .refused }

/-- Approval: the expiry is the approval's choice (a reset), and no expiry is Wisdom (D32). -/
def approveV (x : V) (exp : Option Nat) : V :=
  { x with st := .approved, tier := if exp.isSome then .knowledge else .wisdom, expiry := exp,
           why := none }

def supersedeOne (cfg : Cfg) (x : V) : V :=
  match x.st with
  | .approved => { x with st := .superseded, tier := .information, why := some .superseded }
  | .retracted .approved _ =>
    if cfg.supersedeRetracted then
      { x with st := .retracted .superseded .information, why := some .superseded }
    else x
  | _ => x

/-- D30: approving `v` supersedes every other version in the same step. -/
def supersedeOthers (cfg : Cfg) (f : Nat → Option V) (v : Nat) : Nat → Option V :=
  fun j => if j = v then f j else (f j).map (supersedeOne cfg)

/-- The single-version transitions that need no ledger write. -/
def localStep : Act → V → Option V
  | .sendBack _, x => if x.st = .proposed then some { x with st := .revisit } else none
  | .resubmit _, x => if x.st = .revisit then some { x with st := .proposed } else none
  | .expire _ now, x =>
    match x.expiry with
    | some e =>
      if e ≤ now then
        if x.st = .approved ∨ x.st = .stale then
          some { x with st := .expired, tier := .information, why := some .wasTrueThen }
        else if x.st = .proposed ∨ x.st = .revisit then
          some { x with st := .expired, tier := .information, why := some .nobodyLooked }
        else none
      else none
    | none => none
  | .markStale _, x =>
    if x.st = .approved then some { x with st := .stale, tier := .information, why := some .stale }
    else none
  | .setExpiry _ e, x =>
    if x.st = .approved ∧ x.tier = .wisdom then some { x with tier := .knowledge, expiry := some e }
    else none
  | .retract _, x =>
    if x.st.isRetracted then none
    else some { x with st := .retracted x.st x.tier, tier := .unavailable }
  | .restore _, x =>
    match x.st with
    | .retracted p t => some { x with st := p, tier := t }
    | _ => none
  | .propose _, _ | .approve _ _, _ | .reject _, _ => none

def proposeBody (cfg : Cfg) (w : World) (c : AuthCtx) (e : Nat) : Option World :=
  (append w.ledger c cfg.item w.next .propose).map fun L =>
    { w with ledger := L, next := w.next + 1, vs := put w.vs w.next (claimV e) }

/-- The approval step is F-09's: append with the actor's context; promote only when
    `authorized` holds for this exact version; otherwise record and wait.  A claim is
    approvable whether proposed or sent back (round 27). -/
def approveBody (cfg : Cfg) (w : World) (c : AuthCtx) (v : Nat) (exp : Option Nat) :
    Option World :=
  match w.vs v with
  | none => none
  | some x =>
    if x.st = .proposed ∨ x.st = .revisit then
      match append w.ledger c cfg.item v .approve with
      | none => none
      | some L =>
        if authorized L cfg.item v cfg.mode = true then
          some { w with ledger := L, vs := put (supersedeOthers cfg w.vs v) v (approveV x exp) }
        else some { w with ledger := L }
    else none

def rejectBody (cfg : Cfg) (w : World) (c : AuthCtx) (v : Nat) : Option World :=
  match w.vs v with
  | none => none
  | some x =>
    if x.st = .proposed ∨ x.st = .revisit ∨ x.st = .approved then
      (append w.ledger c cfg.item v .reject).map fun L =>
        { w with ledger := L, vs := put w.vs v (rejectV x) }
    else none

def localBody (w : World) (act : Act) : Option World :=
  match w.vs act.target with
  | none => none
  | some x => (localStep act x).map fun x' => { w with vs := put w.vs act.target x' }

def body (cfg : Cfg) (w : World) : Actor → Act → Option World
  | .ctx c, .propose e => proposeBody cfg w c e
  | .ctx c, .approve v exp => approveBody cfg w c v exp
  | .ctx c, .reject v => rejectBody cfg w c v
  | _, act => localBody w act

def step (cfg : Cfg) (w : World) (a : Actor) (act : Act) : Option World :=
  if allowed act a = true then body cfg w a act else none

inductive Reachable (cfg : Cfg) : World → Prop
  | init (facts : List Nat) : Reachable cfg (World.init facts)
  | next {w w' : World} {a : Actor} {act : Act} :
      Reachable cfg w → step cfg w a act = some w' → Reachable cfg w'

def runAll (cfg : Cfg) (w : World) : List (Actor × Act) → Option World
  | [] => some w
  | (a, act) :: rest => (step cfg w a act).bind fun w' => runAll cfg w' rest

theorem runAll_reachable {cfg : Cfg} :
    ∀ {w w' : World} {evs : List (Actor × Act)}, runAll cfg w evs = some w' →
      Reachable cfg w → Reachable cfg w'
  | _, _, [], h, hr => by cases h; exact hr
  | w, w', (a, act) :: rest, h, hr => by
    simp only [runAll] at h
    cases hs : step cfg w a act with
    | none => rw [hs] at h; cases h
    | some w₁ =>
      rw [hs] at h
      exact runAll_reachable h (.next hr hs)

/-! ## The shape of a step -/

/-- How a step can change the versions.  No step writes the fact store. -/
inductive Change (cfg : Cfg) (w : World) (act : Act) (w' : World) : Prop
  | same : w'.vs = w.vs → w'.next = w.next → w'.facts = w.facts → Change cfg w act w'
  | local {x x' : V} : w.vs act.target = some x → localStep act x = some x' →
      w'.vs = put w.vs act.target x' → w'.next = w.next → w'.facts = w.facts →
      Change cfg w act w'
  | reject {v : Nat} {x : V} : act = .reject v → w.vs v = some x →
      (x.st = .proposed ∨ x.st = .revisit ∨ x.st = .approved) →
      w'.vs = put w.vs v (rejectV x) → w'.next = w.next → w'.facts = w.facts →
      Change cfg w act w'
  | fresh {e : Nat} : act = .propose e → w'.vs = put w.vs w.next (claimV e) →
      w'.next = w.next + 1 → w'.facts = w.facts → Change cfg w act w'
  | approve {v : Nat} {exp : Option Nat} {x : V} : act = .approve v exp → w.vs v = some x →
      (x.st = .proposed ∨ x.st = .revisit) →
      w'.vs = put (supersedeOthers cfg w.vs v) v (approveV x exp) →
      w'.next = w.next → w'.facts = w.facts → Change cfg w act w'

theorem localBody_change {cfg : Cfg} {w w' : World} {act : Act} (h : localBody w act = some w') :
    Change cfg w act w' := by
  unfold localBody at h
  cases hv : w.vs act.target with
  | none => simp [hv] at h
  | some x =>
    cases hl : localStep act x with
    | none => simp [hv, hl] at h
    | some x' =>
      simp only [hv, hl, Option.map_some, Option.some.injEq] at h
      subst h
      exact .local hv hl rfl rfl rfl

theorem step_allowed {cfg : Cfg} {w w' : World} {a : Actor} {act : Act}
    (h : step cfg w a act = some w') : allowed act a = true := by
  unfold step at h
  split at h
  · assumption
  · cases h

theorem step_body {cfg : Cfg} {w w' : World} {a : Actor} {act : Act}
    (h : step cfg w a act = some w') : body cfg w a act = some w' := by
  unfold step at h
  split at h
  · exact h
  · cases h

theorem step_change {cfg : Cfg} {w w' : World} {a : Actor} {act : Act}
    (h : step cfg w a act = some w') : Change cfg w act w' := by
  have hb := step_body h
  cases a with
  | clock => exact localBody_change hb
  | ctx c =>
    cases act with
    | propose e =>
      simp only [body, proposeBody] at hb
      cases hL : append w.ledger c cfg.item w.next .propose with
      | none => simp [hL] at hb
      | some L =>
        simp only [hL, Option.map_some, Option.some.injEq] at hb
        subst hb
        exact .fresh rfl rfl rfl rfl
    | approve v exp =>
      simp only [body, approveBody] at hb
      cases hv : w.vs v with
      | none => simp [hv] at hb
      | some x =>
        simp only [hv] at hb
        split at hb
        · next hst =>
          cases hL : append w.ledger c cfg.item v .approve with
          | none => simp [hL] at hb
          | some L =>
            simp only [hL] at hb
            split at hb
            · cases hb; exact .approve rfl hv hst rfl rfl rfl
            · cases hb; exact .same rfl rfl rfl
        · cases hb
    | reject v =>
      simp only [body, rejectBody] at hb
      cases hv : w.vs v with
      | none => simp [hv] at hb
      | some x =>
        simp only [hv] at hb
        split at hb
        · next hst =>
          cases hL : append w.ledger c cfg.item v .reject with
          | none => simp [hL] at hb
          | some L =>
            simp only [hL, Option.map_some, Option.some.injEq] at hb
            subst hb
            exact .reject rfl hv hst rfl rfl rfl
        · cases hb
    | sendBack _ | resubmit _ | expire _ _ | markStale _ | setExpiry _ _ | retract _
    | restore _ => exact localBody_change hb

/-- **Tier promotion never changes the fact store** (D2 amended, D13): no lifecycle event
    writes it, so no promotion is an adjudication. -/
theorem step_keeps_facts {cfg : Cfg} {w w' : World} {a : Actor} {act : Act}
    (h : step cfg w a act = some w') : w'.facts = w.facts := by
  cases step_change h with
  | same _ _ hf | «local» _ _ _ _ hf | reject _ _ _ _ _ hf | fresh _ _ _ hf
  | approve _ _ _ _ _ hf => exact hf

/-! ## The single-version transitions, characterised -/

/-- Every single-version transition, with the act that makes it. -/
theorem localStep_cases {act : Act} {x x' : V} (h : localStep act x = some x') :
    ((∃ v, act = .sendBack v) ∧ x.st = .proposed ∧ x' = { x with st := .revisit }) ∨
    ((∃ v, act = .resubmit v) ∧ x.st = .revisit ∧ x' = { x with st := .proposed }) ∨
    ((∃ v n, act = .expire v n) ∧ (x.st = .approved ∨ x.st = .stale) ∧
      x' = { x with st := .expired, tier := .information, why := some .wasTrueThen }) ∨
    ((∃ v n, act = .expire v n) ∧ (x.st = .proposed ∨ x.st = .revisit) ∧
      x' = { x with st := .expired, tier := .information, why := some .nobodyLooked }) ∨
    ((∃ v, act = .markStale v) ∧ x.st = .approved ∧
      x' = { x with st := .stale, tier := .information, why := some .stale }) ∨
    ((∃ v e, act = .setExpiry v e ∧ x' = { x with tier := .knowledge, expiry := some e }) ∧
      x.st = .approved ∧ x.tier = .wisdom) ∨
    ((∃ v, act = .retract v) ∧ x.st.isRetracted = false ∧
      x' = { x with st := .retracted x.st x.tier, tier := .unavailable }) ∨
    ((∃ v, act = .restore v) ∧ ∃ p t, x.st = .retracted p t ∧ x' = { x with st := p, tier := t }) := by
  cases act with
  | propose _ => simp [localStep] at h
  | approve _ _ => simp [localStep] at h
  | reject _ => simp [localStep] at h
  | sendBack v =>
    simp only [localStep] at h
    split at h
    · next hs => simp only [Option.some.injEq] at h; exact .inl ⟨⟨v, rfl⟩, hs, h.symm⟩
    · cases h
  | resubmit v =>
    simp only [localStep] at h
    split at h
    · next hs => simp only [Option.some.injEq] at h; exact .inr (.inl ⟨⟨v, rfl⟩, hs, h.symm⟩)
    · cases h
  | expire v n =>
    simp only [localStep] at h
    split at h
    · split at h
      · split at h
        · next hs =>
          simp only [Option.some.injEq] at h
          exact .inr (.inr (.inl ⟨⟨v, n, rfl⟩, hs, h.symm⟩))
        · split at h
          · next hs =>
            simp only [Option.some.injEq] at h
            exact .inr (.inr (.inr (.inl ⟨⟨v, n, rfl⟩, hs, h.symm⟩)))
          · cases h
      · cases h
    · cases h
  | markStale v =>
    simp only [localStep] at h
    split at h
    · next hs =>
      simp only [Option.some.injEq] at h
      exact .inr (.inr (.inr (.inr (.inl ⟨⟨v, rfl⟩, hs, h.symm⟩))))
    · cases h
  | setExpiry v e =>
    simp only [localStep] at h
    split at h
    · next hs =>
      simp only [Option.some.injEq] at h
      exact .inr (.inr (.inr (.inr (.inr (.inl ⟨⟨v, e, rfl, h.symm⟩, hs.1, hs.2⟩)))))
    · cases h
  | retract v =>
    simp only [localStep] at h
    split at h
    · cases h
    · next hs =>
      simp only [Option.some.injEq] at h
      exact .inr (.inr (.inr (.inr (.inr (.inr (.inl ⟨⟨v, rfl⟩, by simpa using hs, h.symm⟩))))))
    -- the `if` is on a `Bool`; `simpa` turns `¬ b = true` into `b = false`
  | restore v =>
    simp only [localStep] at h
    split at h
    · next p t hs =>
      simp only [Option.some.injEq] at h
      exact .inr (.inr (.inr (.inr (.inr (.inr (.inr ⟨⟨v, rfl⟩, p, t, hs, h.symm⟩))))))
    · cases h

theorem localStep_ok {act : Act} {x x' : V} (h : localStep act x = some x') (hx : x.ok) :
    x'.ok ∧ (x'.baseApproved → x.baseApproved) := by
  rcases x with ⟨s, t, e, w⟩
  rcases localStep_cases h with
    ⟨_, hs, rfl⟩ | ⟨_, hs, rfl⟩ | ⟨_, hs, rfl⟩ | ⟨_, hs, rfl⟩ | ⟨_, hs, rfl⟩ |
    ⟨⟨_, e', _, rfl⟩, hs, ht⟩ | ⟨_, hs, rfl⟩ | ⟨_, p, pt, hs, rfl⟩
  · simp only at hs; subst hs; simp_all
  · simp only at hs; subst hs; simp_all
  · simp only at hs; rcases hs with rfl | rfl <;> simp_all
  · simp only at hs; rcases hs with rfl | rfl <;> simp_all
  · simp only at hs; subst hs; simp_all
  · simp only at hs ht; subst hs ht; simp_all
  · cases s <;> simp_all
  · simp only at hs; subst hs; cases p <;> simp_all

theorem rejectV_ok (x : V) : (rejectV x).ok ∧ ¬ (rejectV x).baseApproved := by
  simp [rejectV]

theorem claimV_ok (e : Nat) : (claimV e).ok ∧ ¬ (claimV e).baseApproved := by
  simp [claimV]

theorem approveV_ok (x : V) (exp : Option Nat) : (approveV x exp).ok := by
  cases exp <;> simp [approveV]

/-- What `supersedeOne` does: nothing, or supersede an approved version, or supersede the prior
    state of a retracted approved version. -/
theorem supersedeOne_cases (cfg : Cfg) (y : V) :
    supersedeOne cfg y = y ∨
    (y.st = .approved ∧
      supersedeOne cfg y = { y with st := .superseded, tier := .information, why := some .superseded }) ∨
    (∃ t, y.st = .retracted .approved t ∧ cfg.supersedeRetracted = true ∧
      supersedeOne cfg y = { y with st := .retracted .superseded .information, why := some .superseded }) := by
  rcases y with ⟨s, t, e, w⟩
  cases s with
  | approved => exact .inr (.inl ⟨rfl, rfl⟩)
  | retracted p pt =>
    cases p with
    | approved =>
      cases hc : cfg.supersedeRetracted
      · exact .inl (by simp [supersedeOne, hc])
      · exact .inr (.inr ⟨pt, rfl, rfl, by simp [supersedeOne, hc]⟩)
    | _ => exact .inl rfl
  | _ => exact .inl rfl

theorem supersedeOne_ok (cfg : Cfg) {y : V} (hy : y.ok) : (supersedeOne cfg y).ok := by
  rcases supersedeOne_cases cfg y with h | ⟨hs, h⟩ | ⟨t, hs, _, h⟩ <;> rw [h]
  · exact hy
  · simp
  · rcases y with ⟨s, t', e, w⟩
    simp only at hs
    subst hs
    simp_all

theorem supersedeOne_not_baseApproved {cfg : Cfg} (hc : cfg.supersedeRetracted = true) (y : V) :
    ¬ (supersedeOne cfg y).baseApproved := by
  rcases supersedeOne_cases cfg y with h | ⟨_, h⟩ | ⟨_, _, _, h⟩ <;> rw [h]
  · rcases y with ⟨s, t, e, w⟩
    cases s with
    | approved => simp [supersedeOne] at h
    | retracted p pt =>
      cases p <;> simp_all [supersedeOne]
    | _ => simp
  · simp
  · simp

theorem supersedeOne_tier_data (cfg : Cfg) (y : V) (h : (supersedeOne cfg y).tier = .data) :
    y.tier = .data := by
  rcases supersedeOne_cases cfg y with h' | ⟨_, h'⟩ | ⟨_, _, _, h'⟩ <;> rw [h'] at h
  · exact h
  · cases h
  · exact h

/-! ## The invariant -/

/-- What every reachable world satisfies. -/
structure Inv (w : World) : Prop where
  ok : ∀ i x, w.vs i = some x → x.ok
  amo : ∀ i j x y, w.vs i = some x → w.vs j = some y → x.baseApproved → y.baseApproved → i = j
  fresh : ∀ i, w.next ≤ i → w.vs i = none

theorem Inv.lt {w : World} (hi : Inv w) {i : Nat} {x : V} (h : w.vs i = some x) : i < w.next := by
  apply Classical.byContradiction
  intro hn
  rw [hi.fresh i (by omega)] at h
  cases h

theorem put_self (f : Nat → Option V) (i : Nat) (x : V) : put f i x i = some x := by
  simp [put]

theorem put_other (f : Nat → Option V) {i j : Nat} (x : V) (h : j ≠ i) : put f i x j = f j := by
  simp [put, h]

theorem inv_congr {w w' : World} (hi : Inv w) (hvs : w'.vs = w.vs) (hn : w'.next = w.next) :
    Inv w' := by
  obtain ⟨h1, h2, h3⟩ := hi
  refine ⟨?_, ?_, ?_⟩ <;> rw [hvs] <;> (try rw [hn]) <;> assumption

/-- A put of a value that is ok, and newly base-approved only if the old one was. -/
theorem inv_put {w w' : World} (hi : Inv w) {v : Nat} {x x' : V} (hv : w.vs v = some x)
    (hok : x'.ok) (hba : x'.baseApproved → x.baseApproved) (hvs : w'.vs = put w.vs v x')
    (hn : w'.next = w.next) : Inv w' := by
  have hlt := hi.lt hv
  refine ⟨?_, ?_, ?_⟩
  · intro i y hy
    rw [hvs] at hy
    by_cases hiv : i = v
    · subst hiv; rw [put_self] at hy; cases hy; exact hok
    · rw [put_other _ _ hiv] at hy; exact hi.ok i y hy
  · intro i j y z hy hz hya hza
    rw [hvs] at hy hz
    have key : ∀ k u, put w.vs v x' k = some u → u.baseApproved →
        ∃ u', w.vs k = some u' ∧ u'.baseApproved := by
      intro k u hk hu
      by_cases hkv : k = v
      · subst hkv; rw [put_self] at hk; cases hk; exact ⟨x, hv, hba hu⟩
      · rw [put_other _ _ hkv] at hk; exact ⟨u, hk, hu⟩
    obtain ⟨y', hy', hya'⟩ := key i y hy hya
    obtain ⟨z', hz', hza'⟩ := key j z hz hza
    exact hi.amo i j y' z' hy' hz' hya' hza'
  · intro i hi'
    rw [hvs]
    rw [hn] at hi'
    rw [put_other _ _ (by omega)]
    exact hi.fresh i hi'

theorem inv_fresh {w w' : World} (hi : Inv w) {e : Nat} (hvs : w'.vs = put w.vs w.next (claimV e))
    (hn : w'.next = w.next + 1) : Inv w' := by
  refine ⟨?_, ?_, ?_⟩
  · intro i y hy
    rw [hvs] at hy
    by_cases hiv : i = w.next
    · subst hiv; rw [put_self] at hy; cases hy; exact (claimV_ok e).1
    · rw [put_other _ _ hiv] at hy; exact hi.ok i y hy
  · intro i j y z hy hz hya hza
    rw [hvs] at hy hz
    by_cases hiv : i = w.next
    · subst hiv; rw [put_self] at hy; cases hy; exact absurd hya (claimV_ok e).2
    · by_cases hjv : j = w.next
      · subst hjv; rw [put_self] at hz; cases hz; exact absurd hza (claimV_ok e).2
      · rw [put_other _ _ hiv] at hy
        rw [put_other _ _ hjv] at hz
        exact hi.amo i j y z hy hz hya hza
  · intro i hi'
    rw [hvs, put_other _ _ (by omega)]
    exact hi.fresh i (by omega)

theorem supersedeOthers_other {cfg : Cfg} {f : Nat → Option V} {v k : Nat} (hk : k ≠ v) :
    supersedeOthers cfg f v k = (f k).map (supersedeOne cfg) := by
  simp [supersedeOthers, hk]

theorem inv_approve {cfg : Cfg} (hc : cfg.supersedeRetracted = true) {w w' : World} (hi : Inv w)
    {v : Nat} {x : V} {exp : Option Nat} (hv : w.vs v = some x)
    (hvs : w'.vs = put (supersedeOthers cfg w.vs v) v (approveV x exp)) (hn : w'.next = w.next) :
    Inv w' := by
  have hlt := hi.lt hv
  have other : ∀ k u, k ≠ v → put (supersedeOthers cfg w.vs v) v (approveV x exp) k = some u →
      ∃ u', w.vs k = some u' ∧ u = supersedeOne cfg u' := by
    intro k u hk h
    rw [put_other _ _ hk, supersedeOthers_other hk] at h
    cases hw : w.vs k with
    | none => rw [hw] at h; cases h
    | some u' => rw [hw] at h; cases h; exact ⟨u', rfl, rfl⟩
  refine ⟨?_, ?_, ?_⟩
  · intro i y hy
    rw [hvs] at hy
    by_cases hiv : i = v
    · subst hiv; rw [put_self] at hy; cases hy; exact approveV_ok x exp
    · obtain ⟨u', hu', rfl⟩ := other i y hiv hy
      exact supersedeOne_ok cfg (hi.ok i u' hu')
  · intro i j y z hy hz hya hza
    rw [hvs] at hy hz
    have only : ∀ k u, put (supersedeOthers cfg w.vs v) v (approveV x exp) k = some u →
        u.baseApproved → k = v := by
      intro k u hk hu
      apply Classical.byContradiction
      intro hkv
      obtain ⟨u', _, rfl⟩ := other k u hkv hk
      exact supersedeOne_not_baseApproved hc u' hu
    rw [only i y hy hya, only j z hz hza]
  · intro i hi'
    rw [hn] at hi'
    have hiv : i ≠ v := by omega
    rw [hvs, put_other _ _ hiv, supersedeOthers_other hiv, hi.fresh i hi']
    rfl

theorem inv_step {cfg : Cfg} (hc : cfg.supersedeRetracted = true) {w w' : World} {a : Actor}
    {act : Act} (hi : Inv w) (h : step cfg w a act = some w') : Inv w' := by
  cases step_change h with
  | same hvs hn _ => exact inv_congr hi hvs hn
  | «local» hv hl hvs hn _ =>
    have := localStep_ok hl (hi.ok _ _ hv)
    exact inv_put hi hv this.1 this.2 hvs hn
  | reject _ hv _ hvs hn _ =>
    exact inv_put hi hv (rejectV_ok _).1 (fun h => absurd h (rejectV_ok _).2) hvs hn
  | fresh _ hvs hn _ => exact inv_fresh hi hvs hn
  | approve _ hv _ hvs hn _ => exact inv_approve hc hi hv hvs hn

theorem init_inv (facts : List Nat) : Inv (World.init facts) :=
  ⟨fun _ _ h => (by cases h), fun _ _ _ _ h => (by cases h), fun _ _ => rfl⟩

/-- **The invariant holds in every reachable world** (decided configuration). -/
theorem reachable_inv {cfg : Cfg} (hc : cfg.supersedeRetracted = true) {w : World}
    (h : Reachable cfg w) : Inv w := by
  induction h with
  | init facts => exact init_inv facts
  | next _ hs ih => exact inv_step hc ih hs

/-! ## Headline theorems -/

/-- **At most one approved version** (D30): approving v(n+1) supersedes v(n) in the same step,
    and restore cannot bring a second one back. -/
theorem at_most_one_approved {cfg : Cfg} (hc : cfg.supersedeRetracted = true) {w : World}
    (h : Reachable cfg w) {i j : Nat} {x y : V} (hx : w.vs i = some x) (hy : w.vs j = some y)
    (hxa : x.st = .approved) (hya : y.st = .approved) : i = j :=
  (reachable_inv hc h).amo i j x y hx hy (by simp [hxa]) (by simp [hya])

/-- Decoding the stored record. -/
theorem ok_decode {x : V} (h : x.ok) :
    (x.tier = .data ↔ x.st = .rejected) ∧
    (x.tier = .knowledge → x.expiry.isSome) ∧
    (x.st = .approved → (x.tier = .wisdom ↔ x.expiry = none)) ∧
    ((x.st = .proposed ∨ x.st = .revisit) → x.expiry.isSome) ∧
    (x.tier = .information → (x.st = .stale ∨ x.st = .expired ∨ x.st = .superseded)) := by
  rcases x with ⟨s, t, e, w⟩
  cases s with
  | retracted p pt => cases p <;> simp_all
  | _ => cases t <;> cases e <;> simp_all

/-- **Every Knowledge version has a finite expiry** (D27): no-expiry approval is Wisdom. -/
theorem knowledge_has_expiry {cfg : Cfg} (hc : cfg.supersedeRetracted = true) {w : World}
    (h : Reachable cfg w) {i : Nat} {x : V} (hx : w.vs i = some x) (hk : x.tier = .knowledge) :
    x.expiry.isSome :=
  (ok_decode ((reachable_inv hc h).ok i x hx)).2.1 hk

/-- **Data is exactly the rejected** (D34, D46). -/
theorem data_iff_rejected {cfg : Cfg} (hc : cfg.supersedeRetracted = true) {w : World}
    (h : Reachable cfg w) {i : Nat} {x : V} (hx : w.vs i = some x) :
    x.tier = .data ↔ x.st = .rejected :=
  (ok_decode ((reachable_inv hc h).ok i x hx)).1

/-- **An approved version is Wisdom iff it has no expiry** (D27, D32). -/
theorem approved_wisdom_iff_no_expiry {cfg : Cfg} (hc : cfg.supersedeRetracted = true)
    {w : World} (h : Reachable cfg w) {i : Nat} {x : V} (hx : w.vs i = some x)
    (ha : x.st = .approved) : x.tier = .wisdom ↔ x.expiry = none :=
  (ok_decode ((reachable_inv hc h).ok i x hx)).2.2.1 ha

/-- An edge of the decided lifecycle. -/
inductive Edge : St → St → Prop
  /-- D16 `proposed → revisit`: send back (D36). -/
  | sendBack : Edge .proposed .revisit
  /-- D16 `revisit → proposed` (Q-LIFE-02). -/
  | resubmit : Edge .revisit .proposed
  /-- D16 `revisit → approved` (Q-LIFE-01), and `proposed → approved` (round 27): the only way
      in besides restore. -/
  | approve {s : St} : s = .proposed ∨ s = .revisit → Edge s .approved
  /-- D16, D30. -/
  | supersede : Edge .approved .superseded
  /-- D16. -/
  | expireApproved : Edge .approved .expired
  /-- D44, D46: claims expire too. -/
  | expireClaim {s : St} : s = .proposed ∨ s = .revisit → Edge s .expired
  /-- D16, D34, Q-CONTRA-04. -/
  | stale : Edge .approved .stale
  /-- D16: stale and expired differ; time still passes. -/
  | expireStale : Edge .stale .expired
  /-- D16, D36. -/
  | reject {s : St} : s = .proposed ∨ s = .revisit ∨ s = .approved → Edge s .rejected
  /-- Q-CONTRA-31: the named exception. -/
  | retract {s : St} (t : Tier) : s.isRetracted = false → Edge s (.retracted s t)
  | restore (s : St) (t : Tier) : Edge (.retracted s t) s
  /-- D30 reaching a retracted approved version. -/
  | supersedeRetracted (t : Tier) :
      Edge (.retracted .approved t) (.retracted .superseded .information)

theorem localStep_edge {act : Act} {x x' : V} (h : localStep act x = some x') :
    x'.st = x.st ∨ Edge x.st x'.st := by
  rcases localStep_cases h with
    ⟨_, hs, rfl⟩ | ⟨_, hs, rfl⟩ | ⟨_, hs, rfl⟩ | ⟨_, hs, rfl⟩ | ⟨_, hs, rfl⟩ |
    ⟨⟨_, _, _, rfl⟩, _, _⟩ | ⟨_, hs, rfl⟩ | ⟨_, p, t, hs, rfl⟩
  · rw [hs]; exact .inr .sendBack
  · rw [hs]; exact .inr .resubmit
  · rcases hs with hs | hs <;> rw [hs]
    · exact .inr .expireApproved
    · exact .inr .expireStale
  · exact .inr (.expireClaim hs)
  · rw [hs]; exact .inr .stale
  · exact .inl rfl
  · exact .inr (.retract _ hs)
  · rw [hs]; exact .inr (.restore p t)

theorem supersedeOne_edge (cfg : Cfg) (y : V) :
    (supersedeOne cfg y).st = y.st ∨ Edge y.st (supersedeOne cfg y).st := by
  rcases supersedeOne_cases cfg y with h | ⟨hs, h⟩ | ⟨t, hs, _, h⟩ <;> rw [h]
  · exact .inl rfl
  · rw [hs]; exact .inr .supersede
  · rw [hs]; exact .inr (.supersedeRetracted t)

/-- **Only D16 transitions occur** (with D44's claim expiry, the `stale` state and the retract
    exception): every version either keeps its state or moves along one `Edge`. -/
theorem only_lifecycle_edges {cfg : Cfg} {w w' : World} {a : Actor} {act : Act} (hi : Inv w)
    (h : step cfg w a act = some w') {i : Nat} {x x' : V} (hx : w.vs i = some x)
    (hx' : w'.vs i = some x') : x'.st = x.st ∨ Edge x.st x'.st := by
  cases step_change h with
  | same hvs _ _ => rw [hvs, hx] at hx'; cases hx'; exact .inl rfl
  | @«local» y y' hv hl hvs _ _ =>
    rw [hvs] at hx'
    by_cases hiv : i = act.target
    · rw [hiv, put_self] at hx'
      rw [hiv, hv] at hx
      cases hx; cases hx'
      exact localStep_edge hl
    · rw [put_other _ _ hiv, hx] at hx'; cases hx'; exact .inl rfl
  | @reject v y _ hv hst hvs _ _ =>
    rw [hvs] at hx'
    by_cases hiv : i = v
    · subst hiv; rw [put_self] at hx'; cases hx'; rw [hv] at hx; cases hx
      exact .inr (.reject hst)
    · rw [put_other _ _ hiv, hx] at hx'; cases hx'; exact .inl rfl
  | fresh _ hvs _ _ =>
    rw [hvs] at hx'
    have hne : i ≠ w.next := fun he => by have := hi.lt hx; omega
    rw [put_other _ _ hne, hx] at hx'; cases hx'; exact .inl rfl
  | @approve v exp y _ hv hst hvs _ _ =>
    rw [hvs] at hx'
    by_cases hiv : i = v
    · subst hiv; rw [put_self] at hx'; cases hx'; rw [hv] at hx; cases hx
      exact .inr (.approve hst)
    · rw [put_other _ _ hiv, supersedeOthers_other hiv, hx] at hx'
      cases hx'
      exact supersedeOne_edge cfg x

theorem base_of_terminal {s : St} (h : s.terminal = true) : s.base = s := by
  cases s <;> simp_all

theorem base_of_not_retracted {s : St} (h : s.isRetracted = false) : s.base = s := by
  cases s <;> simp_all

theorem edge_terminal_stable {s s' : St} (h : Edge s s') (ht : s.base.terminal = true) :
    s'.base = s.base := by
  cases h with
  | retract t hr => exact (base_of_not_retracted hr).symm
  | restore p t =>
    simp only [St.base] at ht ⊢
    exact base_of_terminal ht
  | expireClaim hs => rcases hs with rfl | rfl <;> simp at ht
  | reject hs => rcases hs with rfl | rfl | rfl <;> simp at ht
  | approve hs => rcases hs with rfl | rfl <;> simp at ht
  | sendBack | resubmit | supersede | expireApproved | stale | expireStale
  | supersedeRetracted _ => simp at ht

/-- **Terminal states do not re-enter** (Q-LIFE-04): once expired, superseded or rejected, a
    version's lifecycle state never changes; retract and restore only wrap and unwrap it. -/
theorem terminal_stays {cfg : Cfg} {w w' : World} {a : Actor} {act : Act} (hi : Inv w)
    (h : step cfg w a act = some w') {i : Nat} {x x' : V} (hx : w.vs i = some x)
    (hx' : w'.vs i = some x') (ht : x.st.base.terminal = true) : x'.st.base = x.st.base := by
  rcases only_lifecycle_edges hi h hx hx' with he | he
  · rw [he]
  · exact edge_terminal_stable he ht

theorem localStep_to_approved {act : Act} {x x' : V} (h : localStep act x = some x')
    (ha : x'.st = .approved) (hn : x.st ≠ .approved) : ∃ v, act = .restore v := by
  rcases localStep_cases h with
    ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ |
    ⟨⟨_, _, _, rfl⟩, hs, _⟩ | ⟨_, _, rfl⟩ | ⟨hr, _⟩
  · cases ha
  · cases ha
  · cases ha
  · cases ha
  · cases ha
  · exact absurd hs hn
  · cases ha
  · exact hr

/-- **`Approved` is reached only by a person**: through F-09's approval (whose writer the ledger
    refuses for an agent) or by restoring a version that was approved before it was
    retracted. -/
theorem approved_only_by_a_person {cfg : Cfg} {w w' : World} {a : Actor} {act : Act}
    (h : step cfg w a act = some w') {i : Nat} {x' : V} (hx' : w'.vs i = some x')
    (ha : x'.st = .approved) (hn : ∀ x, w.vs i = some x → x.st ≠ .approved) :
    a.isPerson = true ∧ ((∃ v exp, act = .approve v exp) ∨ ∃ v, act = .restore v) := by
  have hal := step_allowed h
  have hact : (∃ v exp, act = .approve v exp) ∨ ∃ v, act = .restore v := by
    cases step_change h with
    | same hvs _ _ => rw [hvs] at hx'; exact absurd ha (hn x' hx')
    | @«local» y y' hv hl hvs _ _ =>
      rw [hvs] at hx'
      by_cases hiv : i = act.target
      · rw [hiv, put_self] at hx'; cases hx'
        exact .inr (localStep_to_approved hl ha (hn y (hiv ▸ hv)))
      · rw [put_other _ _ hiv] at hx'; exact absurd ha (hn x' hx')
    | @reject v y _ _ _ hvs _ _ =>
      rw [hvs] at hx'
      by_cases hiv : i = v
      · subst hiv; rw [put_self] at hx'; cases hx'; simp [rejectV] at ha
      · rw [put_other _ _ hiv] at hx'; exact absurd ha (hn x' hx')
    | fresh _ hvs _ _ =>
      rw [hvs] at hx'
      by_cases hiv : i = w.next
      · subst hiv; rw [put_self] at hx'; cases hx'; simp [claimV] at ha
      · rw [put_other _ _ hiv] at hx'; exact absurd ha (hn x' hx')
    | approve he _ _ _ _ _ => exact .inl ⟨_, _, he⟩
  refine ⟨?_, hact⟩
  rcases hact with ⟨v, exp, rfl⟩ | ⟨v, rfl⟩ <;> exact hal

/-- **The approval step is F-09's**: a version an approval moved to `approved` is `authorized`
    for its exact version in the ledger the step wrote. -/
theorem approval_is_authorized {cfg : Cfg} {w w' : World} {a : Actor} {v : Nat}
    {exp : Option Nat} (h : step cfg w a (.approve v exp) = some w') {x' : V}
    (hx' : w'.vs v = some x') (ha : x'.st = .approved)
    (hn : ∀ x, w.vs v = some x → x.st ≠ .approved) :
    authorized w'.ledger cfg.item v cfg.mode = true := by
  have hb := step_body h
  cases a with
  | clock =>
    simp only [body, localBody, Act.target, localStep] at hb
    split at hb <;> simp at hb
  | ctx c =>
    simp only [body, approveBody] at hb
    cases hv : w.vs v with
    | none => simp [hv] at hb
    | some x =>
      simp only [hv] at hb
      split at hb
      · cases hL : append w.ledger c cfg.item v .approve with
        | none => simp [hL] at hb
        | some L =>
          simp only [hL] at hb
          split at hb
          · next hauth => cases hb; exact hauth
          · cases hb; exact absurd ha (hn x' hx')
      · cases hb

/-- **Approval resets the expiry and never grants one** (D27, D44): the version already carried
    an expiry as a claim, and afterwards carries exactly the one the approval chose. -/
theorem approval_resets_expiry {cfg : Cfg} {w w' : World} {a : Actor} {v : Nat}
    {exp : Option Nat} (hi : Inv w) (h : step cfg w a (.approve v exp) = some w') {x x' : V}
    (hx : w.vs v = some x) (hx' : w'.vs v = some x') (ha : x'.st = .approved)
    (hn : x.st ≠ .approved) :
    x.expiry.isSome ∧ x'.expiry = exp ∧ (x'.tier = .knowledge ↔ exp.isSome) := by
  cases step_change h with
  | same hvs _ _ => rw [hvs, hx] at hx'; cases hx'; exact absurd ha hn
  | «local» _ hl _ _ _ => simp [localStep] at hl
  | reject he _ _ _ _ _ => cases he
  | fresh he _ _ _ => cases he
  | @approve v' exp' y he hv hst hvs _ _ =>
    cases he
    rw [hvs, put_self] at hx'
    cases hx'
    rw [hv] at hx
    cases hx
    refine ⟨(ok_decode (hi.ok _ _ hv)).2.2.2.1 hst, rfl, ?_⟩
    cases exp <;> simp [approveV]

/-- **Wisdom given an expiry is Knowledge** (D32, Q-CONTRA-05). -/
theorem wisdom_with_expiry_is_knowledge {cfg : Cfg} {w w' : World} {a : Actor} {v e : Nat}
    (h : step cfg w a (.setExpiry v e) = some w') {x : V} (hx : w.vs v = some x) :
    x.st = .approved ∧ x.tier = .wisdom ∧
      w'.vs v = some { x with tier := .knowledge, expiry := some e } := by
  have hb : localBody w (.setExpiry v e) = some w' := by
    cases a <;> exact step_body h
  unfold localBody at hb
  simp only [Act.target, hx, localStep] at hb
  split at hb
  · next hc =>
    simp only [Option.map_some, Option.some.injEq] at hb
    subst hb
    exact ⟨hc.1, hc.2, put_self _ _ _⟩
  · simp at hb

/-- **Rejection is the only path into Data** (D46): a version enters Data only by a person's
    rejection, or by restoring a version that was rejected before it was retracted. -/
theorem only_rejection_enters_data {cfg : Cfg} {w w' : World} {a : Actor} {act : Act}
    (hi : Inv w) (h : step cfg w a act = some w') {i : Nat} {x' : V} (hx' : w'.vs i = some x')
    (hd : x'.tier = .data) (hn : ∀ x, w.vs i = some x → x.tier ≠ .data) :
    ((∃ v, act = .reject v) ∧ a.isPerson = true) ∨
      ∃ v x, act = .restore v ∧ w.vs i = some x ∧ x.st.base = .rejected := by
  have hal := step_allowed h
  cases step_change h with
  | same hvs _ _ => rw [hvs] at hx'; exact absurd hd (hn x' hx')
  | @«local» y y' hv hl hvs _ _ =>
    rw [hvs] at hx'
    by_cases hiv : i = act.target
    · rw [hiv, put_self] at hx'
      cases hx'
      have hny := hn y (hiv ▸ hv)
      have hok := hi.ok _ _ hv
      rcases localStep_cases hl with
        ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ |
        ⟨⟨_, _, _, rfl⟩, _, _⟩ | ⟨_, _, rfl⟩ | ⟨⟨v, hact⟩, p, t, hs, rfl⟩
      · exact absurd hd hny
      · exact absurd hd hny
      · cases hd
      · cases hd
      · cases hd
      · cases hd
      · cases hd
      · refine .inr ⟨v, y, hact, hiv ▸ hv, ?_⟩
        simp only at hd
        subst hd
        rcases y with ⟨s, ty, ey, wy⟩
        simp only at hs
        subst hs
        cases p <;> simp_all
    · rw [put_other _ _ hiv] at hx'; exact absurd hd (hn x' hx')
  | @reject v y he _ _ _ _ _ =>
    subst he
    exact .inl ⟨⟨v, rfl⟩, hal⟩
  | fresh _ hvs _ _ =>
    rw [hvs] at hx'
    by_cases hiv : i = w.next
    · subst hiv; rw [put_self] at hx'; cases hx'; simp [claimV] at hd
    · rw [put_other _ _ hiv] at hx'; exact absurd hd (hn x' hx')
  | @approve v exp y _ _ _ hvs _ _ =>
    rw [hvs] at hx'
    by_cases hiv : i = v
    · subst hiv; rw [put_self] at hx'; cases hx'
      cases exp <;> simp [approveV] at hd
    · rw [put_other _ _ hiv, supersedeOthers_other hiv] at hx'
      cases hw : w.vs i with
      | none => rw [hw] at hx'; cases hx'
      | some u =>
        rw [hw] at hx'
        simp only [Option.map_some, Option.some.injEq] at hx'
        subst hx'
        exact absurd (supersedeOne_tier_data cfg u hd) (hn u hw)

/-- **Staleness and expiry go to Information**, never to Data (D34, D46). -/
theorem time_demotes_to_information {cfg : Cfg} {w w' : World} {a : Actor} {act : Act}
    (h : step cfg w a act = some w')
    (hact : (∃ v now, act = .expire v now) ∨ ∃ v, act = .markStale v) {i : Nat} {x x' : V}
    (hx : w.vs i = some x) (hx' : w'.vs i = some x') (hne : x' ≠ x) :
    x'.tier = .information ∧ x'.why ≠ some .refused := by
  cases step_change h with
  | same hvs _ _ => rw [hvs, hx] at hx'; cases hx'; exact absurd rfl hne
  | @«local» y y' hv hl hvs _ _ =>
    rw [hvs] at hx'
    by_cases hiv : i = act.target
    · rw [hiv, put_self] at hx'
      cases hx'
      rcases localStep_cases hl with
        ⟨⟨_, ha⟩, _, rfl⟩ | ⟨⟨_, ha⟩, _, rfl⟩ | ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ | ⟨_, _, rfl⟩ |
        ⟨⟨_, _, ha, rfl⟩, _, _⟩ | ⟨⟨_, ha⟩, _, rfl⟩ | ⟨⟨_, ha⟩, _⟩ <;>
        first
        | (simp; done)
        | (rcases hact with ⟨_, _, hb⟩ | ⟨_, hb⟩ <;> rw [ha] at hb <;> cases hb)
    · rw [put_other _ _ hiv, hx] at hx'; cases hx'; exact absurd rfl hne
  | reject he _ _ _ _ _ => rcases hact with ⟨_, _, h⟩ | ⟨_, h⟩ <;> rw [he] at h <;> cases h
  | fresh he _ _ _ => rcases hact with ⟨_, _, h⟩ | ⟨_, h⟩ <;> rw [he] at h <;> cases h
  | approve he _ _ _ _ _ => rcases hact with ⟨_, _, h⟩ | ⟨_, h⟩ <;> rw [he] at h <;> cases h

/-- **Retract is undone exactly by restore** (Q-CONTRA-31): every version is as it was. -/
theorem restore_undoes_retract {cfg : Cfg} {w w₁ w₂ : World} {a b : Actor} {v : Nat}
    (h₁ : step cfg w a (.retract v) = some w₁) (h₂ : step cfg w₁ b (.restore v) = some w₂) :
    w₂.vs = w.vs := by
  have hb₁ : localBody w (.retract v) = some w₁ := by cases a <;> exact step_body h₁
  have hb₂ : localBody w₁ (.restore v) = some w₂ := by cases b <;> exact step_body h₂
  unfold localBody at hb₁ hb₂
  simp only [Act.target] at hb₁ hb₂
  cases hv : w.vs v with
  | none => simp [hv] at hb₁
  | some x =>
    rcases x with ⟨s, t, e, wy⟩
    simp only [hv, localStep] at hb₁
    split at hb₁
    · simp at hb₁
    · simp only [Option.map_some, Option.some.injEq] at hb₁
      subst hb₁
      simp only [put_self, localStep, Option.map_some, Option.some.injEq] at hb₂
      subst hb₂
      funext j
      by_cases hj : j = v
      · subst hj; simp [put, hv]
      · simp [put, hj]

/-! ## Non-vacuity -/

def bot : AuthCtx := ⟨9, 90, .agent⟩
def cfgD : Cfg := ⟨7, kmode, true⟩
def cfgNaive : Cfg := ⟨7, kmode, false⟩

/-- An agent proposes; A sends back; A approves (one person: pending); B approves (active). -/
def demo : List (Actor × Act) :=
  [(.ctx bot, .propose 30), (.ctx pA, .sendBack 0), (.ctx pA, .approve 0 (some 60)),
   (.ctx pB, .approve 0 (some 60))]

def stAt (cfg : Cfg) (evs : List (Actor × Act)) (i : Nat) : Option (Option St) :=
  (runAll cfg (World.init []) evs).map fun w => (w.vs i).map V.st

example : stAt cfgD (demo.take 3) 0 = some (some .revisit) := by decide
example : stAt cfgD demo 0 = some (some .approved) := by decide
/-- An agent cannot approve, and the clock cannot send back. -/
example : stAt cfgD [(.ctx bot, .propose 30), (.ctx bot, .approve 0 none)] 0 = none := by decide
example : stAt cfgD [(.ctx bot, .propose 30), (.clock, .sendBack 0)] 0 = none := by decide
/-- Round 27: two people approve straight from `proposed`, with no send-back, into Wisdom. -/
example : stAt cfgD [(.ctx bot, .propose 30), (.ctx pA, .approve 0 none),
    (.ctx pB, .approve 0 none)] 0 = some (some .approved) := by decide
/-- One person's approval from `proposed` is recorded and the version waits as a claim. -/
example : stAt cfgD [(.ctx bot, .propose 30), (.ctx pA, .approve 0 none)] 0 =
    some (some .proposed) := by decide
/-- An agent cannot approve from `proposed` either, and the clock cannot approve. -/
example : stAt cfgD [(.ctx bot, .propose 30), (.ctx pA, .approve 0 none),
    (.ctx bot, .approve 0 none)] 0 = none := by decide
example : stAt cfgD [(.ctx bot, .propose 30), (.clock, .approve 0 none)] 0 = none := by decide

/-- A second version is approved: the first is superseded in the same step. -/
def demo2 : List (Actor × Act) :=
  demo ++ [(.ctx bot, .propose 90), (.ctx pA, .sendBack 1), (.ctx pA, .approve 1 (some 120)),
    (.ctx pB, .approve 1 (some 120))]

example : stAt cfgD demo2 0 = some (some .superseded) ∧ stAt cfgD demo2 1 = some (some .approved) :=
  by decide

/-- Expiry: approved goes to `expired` in Information; rejection goes to Data. -/
example : stAt cfgD (demo ++ [(.clock, .expire 0 60)]) 0 = some (some .expired) := by decide
example : stAt cfgD (demo ++ [(.ctx pC, .reject 0)]) 0 = some (some .rejected) := by decide

theorem demo_reachable : ∃ w, Reachable cfgD w ∧ (w.vs 0).map V.st = some .approved := by
  have hd : (runAll cfgD (World.init []) demo).map (fun w => (w.vs 0).map V.st) =
      some (some .approved) := by decide
  cases h : runAll cfgD (World.init []) demo with
  | none => rw [h] at hd; cases hd
  | some w => rw [h] at hd; exact ⟨w, runAll_reachable h (.init _), Option.some.inj hd⟩

/-- The headlines' hypotheses are met: a reachable approved Knowledge version exists. -/
example : ∃ w x, Reachable cfgD w ∧ w.vs 0 = some x ∧ x.st = .approved ∧ x.tier = .knowledge := by
  have hd : (runAll cfgD (World.init []) demo).map (fun w => w.vs 0) =
      some (some ⟨.approved, .knowledge, some 60, none⟩) := by decide
  cases h : runAll cfgD (World.init []) demo with
  | none => rw [h] at hd; cases hd
  | some w =>
    rw [h] at hd
    exact ⟨w, _, runAll_reachable h (.init _), Option.some.inj hd, rfl, rfl⟩

/-! ## Spec findings -/

/-- Approve v0, retract it, approve v1, restore v0. -/
def restoreRun : List (Actor × Act) :=
  demo ++ [(.ctx pA, .retract 0), (.ctx bot, .propose 90), (.ctx pA, .sendBack 1),
    (.ctx pA, .approve 1 (some 120)), (.ctx pB, .approve 1 (some 120)), (.ctx pA, .restore 0)]

/-- **Finding (D30 × Q-CONTRA-31)**: if supersession does not reach a retracted version's prior
    state, restoring it after a newer approval yields two approved versions.  With the decided
    reading the restored version comes back superseded. -/
theorem finding_restore_without_supersede_two_approved :
    stAt cfgNaive restoreRun 0 = some (some .approved) ∧
      stAt cfgNaive restoreRun 1 = some (some .approved) ∧
      stAt cfgD restoreRun 0 = some (some .superseded) ∧
      stAt cfgD restoreRun 1 = some (some .approved) := by
  decide

/-! ## Approval from `proposed` (round 27) -/

/-- **A person may approve a proposal as it stands** (round 27): from `proposed`, with no
    send-back, a person's approval is always written to the ledger, and the version is approved
    (superseding the others) exactly when the ledger then authorizes it; otherwise it waits. -/
theorem person_approves_from_proposed (cfg : Cfg) (w : World) {c : AuthCtx}
    (hc : c.kind = .human) {v : Nat} {x : V} (exp : Option Nat) (hx : w.vs v = some x)
    (hp : x.st = .proposed) :
    step cfg w (.ctx c) (.approve v exp) =
      some (if authorized (w.ledger ++ [⟨cfg.item, v, .approved, c, w.ledger.length⟩]) cfg.item v
            cfg.mode = true then
          { w with ledger := w.ledger ++ [⟨cfg.item, v, .approved, c, w.ledger.length⟩],
                   vs := put (supersedeOthers cfg w.vs v) v (approveV x exp) }
        else { w with ledger := w.ledger ++ [⟨cfg.item, v, .approved, c, w.ledger.length⟩] }) := by
  have hal : allowed (.approve v exp) (.ctx c) = true := by
    simp [allowed, Actor.isPerson, hc]
  have hne : ¬ (c.kind = .agent ∧ Cmd.approve ≠ .propose) := by
    rw [hc]; decide
  simp only [step, hal, ite_true, body, approveBody, hx, hp, true_or, append, hne,
    ite_false, Cmd.decision]
  split <;> rfl

/-- The send-back stays optional: the same two approvals reach `approved` with or without it. -/
theorem sendback_is_optional :
    stAt cfgD [(.ctx bot, .propose 30), (.ctx pA, .approve 0 none), (.ctx pB, .approve 0 none)] 0 =
        some (some .approved) ∧
      stAt cfgD [(.ctx bot, .propose 30), (.ctx pA, .sendBack 0), (.ctx pA, .approve 0 none),
        (.ctx pB, .approve 0 none)] 0 = some (some .approved) := by
  decide

/-- Non-vacuity of `person_approves_from_proposed`: its hypotheses hold in a reachable world
    (an agent's fresh proposal), and the authorized branch is taken there. -/
example : ∃ w x, Reachable cfgD w ∧ w.vs 0 = some x ∧ x.st = .proposed ∧
    (step cfgD w (.ctx pB) (.approve 0 none)).map (fun w' => (w'.vs 0).map V.st) =
      some (some .approved) := by
  have hd : (runAll cfgD (World.init []) [(.ctx bot, .propose 30), (.ctx pA, .approve 0 none)]).map
      (fun w => (w.vs 0, (step cfgD w (.ctx pB) (.approve 0 none)).map
        (fun w' => (w'.vs 0).map V.st))) =
      some (some ⟨.proposed, .claim, some 30, none⟩, some (some .approved)) := by decide
  cases h : runAll cfgD (World.init []) [(.ctx bot, .propose 30), (.ctx pA, .approve 0 none)] with
  | none => rw [h] at hd; cases hd
  | some w =>
    rw [h] at hd
    simp only [Option.map_some, Option.some.injEq, Prod.mk.injEq] at hd
    exact ⟨w, _, runAll_reachable h (.init _), hd.1, rfl, hd.2⟩

end FerrosaFormal.Memory.Lifecycle
