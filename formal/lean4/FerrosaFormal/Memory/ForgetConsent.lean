import FerrosaFormal.Memory.Forget
import FerrosaFoundations.SingleUse

/-!
# MEM-03 — forget consent and the TOCTOU guard

Sources:
* `ferrosa-memory/specs/todo/feat-forget-memory.md`: URS-FORGET-002 (never forget without explicit
  confirmation of the specific items), URS-FORGET-006 (refuse a candidate that changed since it
  was proposed), "Propose" (read-only), "`forget_token` and the consistency guard",
  "Guardrails" (the high-impact gate; `selected_ids` a subset of the token's candidates);
* `specs/formal-candidates/answers.md` (binding):
  - Q-RET-06 / -07 — the token is an HMAC bound to tenant, actor and scope hash, all checked at
    confirm, and it is **single-use** (server-side state);
  - Q-RET-03 — the TOCTOU hash covers content, tags and edges, and excludes warmth,
    `last_accessed` and `memory_state`.

The token is F-04's one-time token (`SingleUse.Token`, `redeem`), bound to a `Binding`: the tenant,
the actor, the scope hash and the candidate list with each candidate's content hash at propose.
The HMAC check is F-04's `verified` bit (F-12).  Confirm redeems the token and applies the forget
in ONE conditional write, so "consume only with commit" holds by construction.

Headline theorems:
* `propose_pure` — propose writes a token row and changes no item and no ref;
* `confirm_only_consented` — every item whose state confirm changes was selected, is in the
  token's candidate set with its content hash unchanged since propose, and is not an
  unacknowledged high-impact item;
* `forged_mutates_nothing`, `spent_mutates_nothing`, `wrong_principal_mutates_nothing`,
  `missing_token_mutates_nothing` — a forged, expired, consumed, other-tenant or other-actor
  token changes nothing at all;
* `confirm_at_most_once` — of any sequence of confirms presenting one token (replays,
  concurrent retries), at most one applies;
* `fixed_confirm_only_consented`, `fixed_confirm_at_most_once`, `fixed_replay_refused`,
  `fixed_wrong_principal_does_not_spend` — the code as fixed on `fix/newuser-forget-durability`:
  the journal row keyed by the token's nonce is the server-side state, inserted once;
* `prefix_stateless_token_replays` — **pre-fix and spec finding**: the stateless token (no
  server-side storage, TTL only) lets a replay re-forget an item the user restored in between.
-/

namespace FerrosaFormal.Memory.ForgetConsent

open FerrosaFormal.Memory.Forget
open FerrosaFoundations.SingleUse

/-- What a forget token is bound to. -/
structure Binding where
  tenant : Nat
  actor : Nat
  scope : Nat
  /-- Each candidate with its content hash at propose. -/
  cands : List (Item × Nat)
  deriving DecidableEq, Repr

variable {F : Type}

/-- The memory store and the server-side token table. -/
structure Sys (F : Type) where
  mem : Store F
  tokens : Nat → Option (Token Binding)

/-- The content hash (content, tags and edges; not warmth, `last_accessed` or state) and the
    high-impact predicate, both functions of the store at the moment they are read. -/
structure Params (F : Type) where
  hash : Store F → Item → Nat
  highImpact : Store F → Item → Bool

/-- Propose: record a live token for the candidates the search found, with their hashes now. -/
def propose (P : Params F) (tid tenant actor scope : Nat) (found : List Item) (s : Sys F) : Sys F :=
  let tok : Token Binding :=
    { binding := { tenant, actor, scope, cands := found.map (fun x => (x, P.hash s.mem x)) },
      status := .live }
  { s with tokens := fun t => if t = tid then some tok else s.tokens t }

/-- A confirm request.  `tenant` and `actor` come from the authenticated context; `scope` and
    `cands` are what the presented token claims; `verified` is the HMAC check. -/
structure Req where
  tid : Nat
  tenant : Nat
  actor : Nat
  scope : Nat
  cands : List (Item × Nat)
  verified : Bool
  sel : List Item
  ack : Bool
  hardMode : Bool

def Req.attempt (q : Req) : Attempt Binding := ⟨⟨q.tenant, q.actor, q.scope, q.cands⟩, q.verified⟩

/-- The selected items that pass the guards: in the candidate set with an unchanged hash, and
    acknowledged if high-impact. -/
def eligible (P : Params F) (m : Store F) (b : Binding) (q : Req) : List Item :=
  q.sel.filter fun x => decide ((x, P.hash m x) ∈ b.cands) && (!P.highImpact m x || q.ack)

def forgetOne (hardMode : Bool) (u : Nat) (m : Store F) (x : Item) : Store F :=
  if hardMode then hard x m else retract x u m

def applyAll (hardMode : Bool) (u : Nat) (xs : List Item) (m : Store F) : Store F :=
  xs.foldl (forgetOne hardMode u) m

/-- Confirm: redeem the token and apply the forget in one conditional write.  `u` is the
    restore deadline a retract records. -/
def confirm (P : Params F) (u : Nat) (q : Req) (s : Sys F) : Sys F × Bool :=
  match s.tokens q.tid with
  | none => (s, false)
  | some t =>
    if ((redeem q.attempt).execute t).2 then
      ({ mem := applyAll q.hardMode u (eligible P s.mem t.binding q) s.mem,
         tokens := fun i => if i = q.tid then some ((redeem q.attempt).execute t).1 else s.tokens i },
       true)
    else (s, false)

/-! ## Propose is pure -/

/-- **Propose changes no item and no ref**; it only writes the token row. -/
theorem propose_pure (P : Params F) (tid tenant actor scope : Nat) (found : List Item) (s : Sys F) :
    (propose P tid tenant actor scope found s).mem = s.mem := rfl

/-! ## Refusals change nothing -/

theorem refused_unchanged {P : Params F} {u : Nat} {q : Req} {s : Sys F}
    (h : (confirm P u q s).2 = false) : (confirm P u q s).1 = s := by
  unfold confirm at *
  split
  · rfl
  · split
    · simp_all
    · rfl

theorem missing_token_mutates_nothing (P : Params F) (u : Nat) (q : Req) (s : Sys F)
    (h : s.tokens q.tid = none) : confirm P u q s = (s, false) := by
  simp [confirm, h]

/-- **A forged token (the HMAC does not verify) changes nothing.** -/
theorem forged_mutates_nothing (P : Params F) (u : Nat) (q : Req) (s : Sys F)
    (h : q.verified = false) : confirm P u q s = (s, false) := by
  unfold confirm
  split
  · rfl
  · rename_i t _
    have : (redeem q.attempt).execute t = (t, false) :=
      unverified_consumes_nothing q.attempt t (by simp [Req.attempt, h])
    simp [this]

/-- **An expired or already-consumed token changes nothing.** -/
theorem spent_mutates_nothing (P : Params F) (u : Nat) (q : Req) (s : Sys F) (t : Token Binding)
    (ht : s.tokens q.tid = some t) (hs : t.status ≠ .live) : confirm P u q s = (s, false) := by
  have : (redeem q.attempt).execute t = (t, false) := by
    simp [Lwt.execute, redeem, hs]
  simp [confirm, ht, this]

/-- **A token issued to another tenant or another actor, or for another scope, changes
    nothing**: the binding is checked against the authenticated context. -/
theorem wrong_principal_mutates_nothing (P : Params F) (u : Nat) (q : Req) (s : Sys F)
    (t : Token Binding) (ht : s.tokens q.tid = some t)
    (hb : t.binding.tenant ≠ q.tenant ∨ t.binding.actor ≠ q.actor ∨ t.binding.scope ≠ q.scope) :
    confirm P u q s = (s, false) := by
  have hne : q.attempt.presented ≠ t.binding := by
    intro he
    simp only [Req.attempt] at he
    rcases hb with h | h | h <;> exact h (by rw [← he])
  have : (redeem q.attempt).execute t = (t, false) := wrong_binding_consumes_nothing _ _ hne
  simp [confirm, ht, this]

/-! ## Only consented items change -/

theorem forgetOne_frame {hardMode : Bool} {u : Nat} {m : Store F} {x y : Item} (h : y ≠ x) :
    (forgetOne hardMode u m x).st y = m.st y := by
  unfold forgetOne
  split
  · simp [hard, hardSteps, setSt, dropRefs, h]
  · unfold retract
    split
    · simp [retractSteps, setSt, markRefs, h]
    · rfl

theorem applyAll_frame {hardMode : Bool} {u : Nat} {y : Item} :
    ∀ (xs : List Item) (m : Store F), y ∉ xs → (applyAll hardMode u xs m).st y = m.st y
  | [], _, _ => rfl
  | x :: xs, m, hy => by
    show (applyAll hardMode u xs (forgetOne hardMode u m x)).st y = m.st y
    rw [applyAll_frame xs _ (fun h => hy (List.mem_cons_of_mem _ h))]
    exact forgetOne_frame (fun h => hy (h ▸ List.mem_cons_self ..))

/-- **MEM-03: confirm changes only consented items.**  If confirm changes an item's state, the
    item was explicitly selected, a live token for this request's tenant, actor and scope names
    it, its content hash now equals the hash recorded at propose (TOCTOU), and it is not an
    unacknowledged high-impact item. -/
theorem confirm_only_consented (P : Params F) (u : Nat) (q : Req) (s : Sys F) (x : Item)
    (hx : (confirm P u q s).1.mem.st x ≠ s.mem.st x) :
    x ∈ q.sel ∧ ∃ t : Token Binding, s.tokens q.tid = some t ∧ t.status = .live ∧
      t.binding = ⟨q.tenant, q.actor, q.scope, q.cands⟩ ∧
      (x, P.hash s.mem x) ∈ t.binding.cands ∧ (P.highImpact s.mem x = false ∨ q.ack = true) := by
  unfold confirm at hx
  split at hx
  · exact absurd rfl hx
  · rename_i t ht
    split at hx
    · rename_i hok
      have hc := (applied_iff_cond _ _).mp hok
      simp only [redeem, Req.attempt, Bool.and_eq_true, beq_iff_eq] at hc
      obtain ⟨⟨hlive, -⟩, hbind⟩ := hc
      have hmem : x ∈ eligible P s.mem t.binding q :=
        Classical.byContradiction fun hn => hx (applyAll_frame _ _ hn)
      simp only [eligible, List.mem_filter, Bool.and_eq_true, decide_eq_true_eq, Bool.or_eq_true,
        Bool.not_eq_true'] at hmem
      exact ⟨hmem.1, t, ht, hlive, hbind.symm, hmem.2.1, hmem.2.2⟩
    · exact absurd rfl hx

/-- **An unacknowledged high-impact item is skipped.** -/
theorem unacked_high_impact_skipped (P : Params F) (u : Nat) (q : Req) (s : Sys F) (x : Item)
    (hh : P.highImpact s.mem x = true) (ha : q.ack = false) :
    (confirm P u q s).1.mem.st x = s.mem.st x := by
  apply Classical.byContradiction
  intro hx
  obtain ⟨-, -, -, -, -, -, h⟩ := confirm_only_consented P u q s x hx
  rcases h with h | h
  · rw [hh] at h; cases h
  · rw [ha] at h; cases h

/-- **TOCTOU across any edits**: if propose recorded hashes from store `m0` and arbitrary edits
    produced the store confirm sees, every item confirm changes has the same hash in both. -/
theorem toctou (P : Params F) (u : Nat) (q : Req) (s : Sys F) (m0 : Store F) (found : List Item)
    (hfound : ∀ t : Token Binding, s.tokens q.tid = some t →
      t.binding.cands = found.map fun x => (x, P.hash m0 x))
    (x : Item) (hx : (confirm P u q s).1.mem.st x ≠ s.mem.st x) :
    P.hash s.mem x = P.hash m0 x := by
  obtain ⟨-, t, ht, -, -, hc, -⟩ := confirm_only_consented P u q s x hx
  rw [hfound t ht] at hc
  simp only [List.mem_map, Prod.mk.injEq] at hc
  obtain ⟨y, -, rfl, h⟩ := hc
  exact h.symm

/-! ## Single use -/

/-- Run confirms in order (one linearization of concurrent and replayed requests). -/
def confirmAll (P : Params F) (u : Nat) : Sys F → List Req → Sys F × List Bool
  | s, [] => (s, [])
  | s, q :: qs =>
    let r := confirm P u q s
    let rest := confirmAll P u r.1 qs
    (rest.1, r.2 :: rest.2)

theorem confirm_token (P : Params F) (u : Nat) (q : Req) (s : Sys F) (t : Token Binding)
    (ht : s.tokens q.tid = some t) :
    (confirm P u q s).1.tokens q.tid = some ((redeem q.attempt).execute t).1 ∧
      (confirm P u q s).2 = ((redeem q.attempt).execute t).2 := by
  unfold confirm
  rw [ht]
  dsimp only
  split
  · rename_i hok; simp [hok]
  · rename_i hok
    have hf : ((redeem q.attempt).execute t).2 = false := by simpa using hok
    rw [not_applied_leaves_state _ _ hf, hf]
    exact ⟨ht, rfl⟩

/-- The flags of a confirm sequence on one token are the flags of F-04's redemption run. -/
theorem confirmAll_flags (P : Params F) (u tid : Nat) :
    ∀ (qs : List Req) (s : Sys F) (t : Token Binding), (∀ q ∈ qs, q.tid = tid) →
      s.tokens tid = some t →
      (confirmAll P u s qs).2 = (runAll t (qs.map fun q => redeem q.attempt)).2
  | [], _, _, _, _ => rfl
  | q :: qs, s, t, hq, ht => by
    have hqt : q.tid = tid := hq q (List.mem_cons_self ..)
    obtain ⟨h1, h2⟩ := confirm_token P u q s t (hqt ▸ ht)
    have ih := confirmAll_flags P u tid qs (confirm P u q s).1 ((redeem q.attempt).execute t).1
      (fun q' hq' => hq q' (List.mem_cons_of_mem _ hq')) (hqt ▸ h1)
    simp only [confirmAll, List.map_cons, runAll, h2, ih]

/-- **A forget token is redeemed at most once**: of any sequence of confirms that present one
    token, whatever they claim and whatever their order, at most one applies. -/
theorem confirm_at_most_once (P : Params F) (u tid : Nat) (qs : List Req) (s : Sys F)
    (t : Token Binding) (hq : ∀ q ∈ qs, q.tid = tid) (ht : s.tokens tid = some t) :
    applied (confirmAll P u s qs).2 ≤ 1 := by
  rw [confirmAll_flags P u tid qs s t hq ht]
  have := redeem_at_most_once (qs.map Req.attempt) t
  simpa [List.map_map, Function.comp_def] using this

/-! ## Non-vacuity -/

def P0 : Params Fam := ⟨fun _ x => x + 100, fun _ _ => false⟩

/-- Propose candidates 0 and 1 as tenant 7, actor 8, scope 9, token 1. -/
def s0 : Sys Fam := propose P0 1 7 8 9 [0, 1] ⟨ex0, fun _ => none⟩

def q0 : Req := ⟨1, 7, 8, 9, [(0, 100), (1, 101)], true, [0], false, false⟩

/-- The genuine confirm applies and retracts exactly item 0; its replay is refused. -/
example : (confirm P0 10 q0 s0).2 = true ∧ (confirm P0 10 q0 s0).1.mem.st 0 = .retracted 3 10 ∧
    (confirm P0 10 q0 s0).1.mem.st 1 = .live 3 ∧
    (confirm P0 10 q0 (confirm P0 10 q0 s0).1).2 = false := by
  decide

example : applied (confirmAll P0 10 s0 [q0, q0, q0]).2 ≤ 1 :=
  confirm_at_most_once P0 10 1 _ s0 _ (by decide) rfl

/-- A forged, an other-tenant and an other-actor confirm each change nothing. -/
example : (confirm P0 10 { q0 with verified := false } s0).2 = false ∧
    (confirm P0 10 { q0 with tenant := 3 } s0).2 = false ∧
    (confirm P0 10 { q0 with actor := 3 } s0).2 = false := by
  decide

/-! ## The code as fixed: one conditional insert spends the token (`fix/newuser-forget-durability`)

A transcription of `forget.rs` `confirm`, `decode`, `check_binding` and `redeem` (commit
441a77e5).  The code keeps no token table: the token is a signed payload carrying its tenant,
actor, scope hash, candidates and a nonce, and the only server-side state is the forget journal,
keyed by the nonce.  Confirm checks, in order: the format (`v2.`), HMAC and TTL (`decoded`);
the tenant and the actor against the authenticated context; that every selection is a
candidate.  Each refusal so far writes nothing, so it does not spend the token.  Then each
selection is screened (TOCTOU hash, high-impact acknowledgement) and the journal row is
inserted `IF NOT EXISTS` at the nonce: that one conditional write both spends the token and
commits the forget.  A row already there refuses the confirm.

The dispositions after the insert are MEM-02's (`fixedRoll`, `Forget.lean`): the journal row is
the commitment point, so a crash after it rolls forward.  Here they are applied in the same
step. -/

/-- A decoded forget token. -/
structure Tok where
  tenant : Nat
  actor : Nat
  scope : Nat
  cands : List (Item × Nat)
  nonce : Nat
  deriving DecidableEq, Repr

/-- A confirm request.  `decoded` is `decode`'s result: format, HMAC and TTL.  A token from
    before the fix has no `v2.` prefix and fails it.  `tenant` and `actor` are the
    authenticated context. -/
structure CReq where
  tok : Tok
  decoded : Bool
  tenant : Nat
  actor : Nat
  sel : List Item
  ack : Bool
  hardMode : Bool

/-- The memory store and the journal's keys. -/
structure CSysT (F : Type) where
  mem : Store F
  journal : List Nat

inductive Refused where
  | invalid | wrongTenant | wrongActor | notCandidate | alreadyUsed
  deriving DecidableEq, Repr

/-- `screen_candidate`: the selections whose hash is unchanged and that are acknowledged if
    high-impact.  The rest are skipped. -/
def screened (P : Params F) (m : Store F) (q : CReq) : List Item :=
  q.sel.filter fun x => decide ((x, P.hash m x) ∈ q.tok.cands) && (!P.highImpact m x || q.ack)

def fixedConfirm (P : Params F) (u : Nat) (q : CReq) (s : CSysT F) : Except Refused (CSysT F) :=
  if q.decoded = false then .error .invalid
  else if q.tok.tenant ≠ q.tenant then .error .wrongTenant
  else if q.tok.actor ≠ q.actor then .error .wrongActor
  else if (q.sel.all fun x => decide (x ∈ q.tok.cands.map Prod.fst)) = false then
    .error .notCandidate
  else if q.tok.nonce ∈ s.journal then .error .alreadyUsed
  else .ok ⟨applyAll q.hardMode u (screened P s.mem q) s.mem, q.tok.nonce :: s.journal⟩

/-- A confirm as a state transition: a refusal leaves the state as it was. -/
def fixedStep (P : Params F) (u : Nat) (q : CReq) (s : CSysT F) : CSysT F × Bool :=
  match fixedConfirm P u q s with
  | .ok s' => (s', true)
  | .error _ => (s, false)

theorem fixedConfirm_ok {P : Params F} {u : Nat} {q : CReq} {s s' : CSysT F}
    (h : fixedConfirm P u q s = .ok s') :
    q.decoded = true ∧ q.tok.tenant = q.tenant ∧ q.tok.actor = q.actor ∧
      q.tok.nonce ∉ s.journal ∧
      s' = ⟨applyAll q.hardMode u (screened P s.mem q) s.mem, q.tok.nonce :: s.journal⟩ := by
  unfold fixedConfirm at h
  split at h
  · cases h
  · split at h
    · cases h
    · split at h
      · cases h
      · split at h
        · cases h
        · split at h
          · cases h
          · next hd ht ha _ hn =>
            cases h
            exact ⟨by simpa using hd, by simpa using ht, by simpa using ha, hn, rfl⟩

/-- **A refused confirm changes nothing and spends nothing.** -/
theorem fixed_refusal_mutates_nothing (P : Params F) (u : Nat) (q : CReq) (s : CSysT F)
    (h : (fixedStep P u q s).2 = false) : (fixedStep P u q s).1 = s := by
  unfold fixedStep at *
  split at h
  · cases h
  · rfl

/-- **Another tenant's or another actor's confirm does not spend the token**: the owner's
    confirm afterwards is decided exactly as if it had not happened. -/
theorem fixed_wrong_principal_does_not_spend (P : Params F) (u : Nat) (q q' : CReq)
    (s : CSysT F) (hb : q.tok.tenant ≠ q.tenant ∨ q.tok.actor ≠ q.actor) :
    fixedStep P u q' (fixedStep P u q s).1 = fixedStep P u q' s := by
  have hr : (fixedStep P u q s).2 = false := by
    unfold fixedStep
    split
    · next s' hs =>
      obtain ⟨-, ht, ha, -⟩ := fixedConfirm_ok hs
      rcases hb with hb | hb
      · exact absurd ht hb
      · exact absurd ha hb
    · rfl
  rw [fixed_refusal_mutates_nothing P u q s hr]

/-- **MEM-03, fixed code: confirm changes only consented items.**  Every item whose state
    changes was selected, the token decoded, is bound to this tenant and actor and was not
    spent, the item's hash equals the one recorded at propose, and it is not an
    unacknowledged high-impact item. -/
theorem fixed_confirm_only_consented (P : Params F) (u : Nat) (q : CReq) (s : CSysT F) (x : Item)
    (hx : (fixedStep P u q s).1.mem.st x ≠ s.mem.st x) :
    x ∈ q.sel ∧ q.decoded = true ∧ q.tok.tenant = q.tenant ∧ q.tok.actor = q.actor ∧
      q.tok.nonce ∉ s.journal ∧ (x, P.hash s.mem x) ∈ q.tok.cands ∧
      (P.highImpact s.mem x = false ∨ q.ack = true) := by
  unfold fixedStep at hx
  split at hx
  · next s' hs =>
    obtain ⟨hd, ht, ha, hn, rfl⟩ := fixedConfirm_ok hs
    have hmem : x ∈ screened P s.mem q :=
      Classical.byContradiction fun hn' => hx (applyAll_frame _ _ hn')
    simp only [screened, List.mem_filter, Bool.and_eq_true, decide_eq_true_eq, Bool.or_eq_true,
      Bool.not_eq_true'] at hmem
    exact ⟨hmem.1, hd, ht, ha, hn, hmem.2.1, hmem.2.2⟩
  · exact absurd rfl hx

/-- Run confirms in order (one linearization of concurrent and replayed requests). -/
def fixedAll (P : Params F) (u : Nat) : CSysT F → List CReq → CSysT F × List Bool
  | s, [] => (s, [])
  | s, q :: qs =>
    let r := fixedStep P u q s
    let rest := fixedAll P u r.1 qs
    (rest.1, r.2 :: rest.2)

theorem fixedStep_journal_mono (P : Params F) (u : Nat) (q : CReq) (s : CSysT F) {n : Nat}
    (h : n ∈ s.journal) : n ∈ (fixedStep P u q s).1.journal := by
  unfold fixedStep
  split
  · next s' hs => rw [(fixedConfirm_ok hs).2.2.2.2]; exact List.mem_cons_of_mem _ h
  · exact h

theorem fixedStep_applied (P : Params F) (u : Nat) (q : CReq) (s : CSysT F)
    (h : (fixedStep P u q s).2 = true) :
    q.tok.nonce ∉ s.journal ∧ q.tok.nonce ∈ (fixedStep P u q s).1.journal := by
  unfold fixedStep at *
  split at h
  · next s' hs =>
    obtain ⟨-, -, -, hn, rfl⟩ := fixedConfirm_ok hs
    exact ⟨hn, List.mem_cons_self ..⟩
  · cases h

/-- Once the nonce is in the journal, no confirm of that token applies. -/
theorem fixedAll_spent (P : Params F) (u n : Nat) :
    ∀ (qs : List CReq) (s : CSysT F), (∀ q ∈ qs, q.tok.nonce = n) → n ∈ s.journal →
      applied (fixedAll P u s qs).2 = 0
  | [], _, _, _ => rfl
  | q :: qs, s, hq, hn => by
    have hqn := hq q (List.mem_cons_self ..)
    have h1 : (fixedStep P u q s).2 = false := by
      cases hb : (fixedStep P u q s).2
      · rfl
      · exact absurd (hqn ▸ hn) (fixedStep_applied P u q s hb).1
    have ih := fixedAll_spent P u n qs (fixedStep P u q s).1
      (fun q' hq' => hq q' (List.mem_cons_of_mem _ hq')) (fixedStep_journal_mono P u q s hn)
    simp only [fixedAll, applied, h1, ih]
    rfl

/-- **F-04, fixed code: a forget token applies at most once**: of any sequence of confirms that
    present one token, whatever they claim and in whatever order, at most one applies, a
    replay after a restore included. -/
theorem fixed_confirm_at_most_once (P : Params F) (u n : Nat) :
    ∀ (qs : List CReq) (s : CSysT F), (∀ q ∈ qs, q.tok.nonce = n) →
      applied (fixedAll P u s qs).2 ≤ 1
  | [], _, _ => Nat.zero_le _
  | q :: qs, s, hq => by
    have hqn := hq q (List.mem_cons_self ..)
    have hrest : ∀ q' ∈ qs, q'.tok.nonce = n := fun q' hq' => hq q' (List.mem_cons_of_mem _ hq')
    cases hb : (fixedStep P u q s).2
    · have ih := fixed_confirm_at_most_once P u n qs (fixedStep P u q s).1 hrest
      simp only [fixedAll, applied, hb]
      simpa using ih
    · have h0 := fixedAll_spent P u n qs (fixedStep P u q s).1 hrest
        (hqn ▸ (fixedStep_applied P u q s hb).2)
      simp only [fixedAll, applied, hb, h0]
      decide

/-- **A replay is refused whatever happened to the store in between**, a restore included. -/
theorem fixed_replay_refused (P : Params F) (u : Nat) (q : CReq) (s : CSysT F) (m : Store F)
    (h : (fixedStep P u q s).2 = true) :
    fixedConfirm P u q ⟨m, (fixedStep P u q s).1.journal⟩ = .error .alreadyUsed := by
  have hin := (fixedStep_applied P u q s h).2
  unfold fixedStep at h
  split at h
  · next s' hs =>
    obtain ⟨hd, ht, ha, -, -⟩ := fixedConfirm_ok hs
    unfold fixedConfirm
    have hsel : (q.sel.all fun x => decide (x ∈ q.tok.cands.map Prod.fst)) = true := by
      unfold fixedConfirm at hs
      revert hs
      split
      · intro hs; cases hs
      · split
        · intro hs; cases hs
        · split
          · intro hs; cases hs
          · split
            · intro hs; cases hs
            · next hc => intro _; simpa using hc
    simp [hd, ht, ha, hsel, hin]
  · cases h

/-! ### Non-vacuity -/

def tk : Tok := ⟨7, 8, 9, [(0, 100), (1, 101)], 42⟩
def cq : CReq := ⟨tk, true, 7, 8, [0], false, false⟩
def cs0 : CSysT Fam := ⟨ex0, []⟩

/-- The genuine confirm retracts exactly item 0; its replay after a restore is refused, and the
    item stays restored. -/
example : (fixedStep P0 10 cq cs0).2 = true ∧ (fixedStep P0 10 cq cs0).1.mem.st 0 = .retracted 3 10 ∧
    (fixedStep P0 10 cq cs0).1.mem.st 1 = .live 3 ∧
    (fixedStep P0 10 cq ⟨restore 0 5 (fixedStep P0 10 cq cs0).1.mem,
      (fixedStep P0 10 cq cs0).1.journal⟩).2 = false := by
  decide

/-- Another actor's confirm is refused and leaves the owner's token unspent. -/
example : (fixedStep P0 10 { cq with actor := 3 } cs0).2 = false ∧
    (fixedStep P0 10 cq (fixedStep P0 10 { cq with actor := 3 } cs0).1).2 = true := by
  decide

/-- A pre-fix token (no `v2.` prefix, so it does not decode) is refused; re-propose. -/
example : (fixedStep P0 10 { cq with decoded := false } cs0).2 = false := by decide

/-- **A confirm whose selections are all skipped still spends the token**: item 0's hash
    changed since propose, so it is skipped, nothing is forgotten, and the token is gone. -/
example : let q := { cq with tok := { tk with cands := [(0, 999)] } }
    (fixedStep P0 10 q cs0).2 = true ∧ (fixedStep P0 10 q cs0).1.mem.st 0 = .live 3 ∧
      (fixedStep P0 10 q (fixedStep P0 10 q cs0).1).2 = false := by
  decide

example : applied (fixedAll P0 10 cs0 [cq, cq, { cq with actor := 3 }, cq]).2 ≤ 1 :=
  fixed_confirm_at_most_once P0 10 42 _ cs0 (by decide)

/-! ## Pre-fix counterexample: a stateless token replays -/

/-- The token as `feat-forget-memory.md` specifies it and as the code had it before the fix:
    stateless, checked by signature and TTL only. -/
def confirmStateless (u : Nat) (fresh : Bool) (q : Req) (b : Binding) (m : Store Fam) : Store Fam :=
  if q.verified && fresh && decide (q.attempt.presented = b) then
    applyAll q.hardMode u (eligible P0 m b q) m
  else m

/-- **Pre-fix (and spec finding)**: with the stateless token, the user confirms, restores the
    item, and a replay of the same confirm inside the TTL retracts it again.  The single-use
    token (Q-RET-06/07; `fixed_replay_refused`) refuses the replay and the item stays
    restored. -/
theorem prefix_stateless_token_replays :
    let b : Binding := ⟨7, 8, 9, [(0, 100), (1, 101)]⟩
    let m1 := restore 0 5 (confirmStateless 10 true q0 b ex0)
    (confirmStateless 10 true q0 b m1).st 0 = .retracted 3 10 ∧
    (confirm P0 10 q0 { (confirm P0 10 q0 s0).1 with
        mem := restore 0 5 (confirm P0 10 q0 s0).1.mem }).1.mem.st 0 = .live 3 := by
  decide

end FerrosaFormal.Memory.ForgetConsent
