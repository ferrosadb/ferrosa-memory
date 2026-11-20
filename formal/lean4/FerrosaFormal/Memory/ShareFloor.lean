import FerrosaFormal.Foundations.GuardedReach
import FerrosaFormal.Memory.TruncationRefuses

/-!
# X-15 — A share crosses no below-floor bridge and exposes only approved versions

Sources, `specs/knowledge-tiers/decisions.md` unless noted:

* D4 — a share is a seed set, a hop depth and a tier floor; the walk goes only *through* items
  at or above the floor, one rule per hop.  D4's text says the engine has no negation; that is
  stale (`specs/formal-candidates/answers.md` Q-CONTRA-02) and nothing here depends on it.
  D4 writes `share_0(E) :- seed(E)` without a floor check; the candidate X-15 ("a seed below the
  floor shares nothing") and `sharing.rs` add `shareable(E)`.  This file follows the candidate:
  the seed is guarded like every other vertex.
* D6 and Q-IFLOW-08 — Personal and Team get full content; Partner, Public and Archive get a
  stub (title, summary, provenance, hash).
* D8, D15 — a share is live or a snapshot; a recipient may not downgrade a live share.
* D9 — imported items sit on their own shelf and never count as the importer's Wisdom.
* D17, D29, D30, D33 and F-5 — versions.  A share without the browse permission resolves to the
  current approved version (D33).  With browse, D29 said "the versions approved as of share
  time"; F-5 amends that for browse shares to follow the current approved version.  Which
  cut-off a browse share uses is modelled as the parameter `BrowsePolicy`
  (`asOfShareTime` = D29, `followsCurrent` = F-5); every theorem below says which it needs.
* Q-IFLOW-07 — `ShareGrant` refuses `hops > MAX_HOPS` (never clamps); an entity may carry
  several tiers (`tier/2` is not functional).  `MAX_HOPS` is a parameter (`maxHops`).
* Q-DLOG-01 / Q-CONTRA-08 — a share is a decision: a truncated evaluation shares nothing.

Reach is the F-02 guarded k-hop reach (`FerrosaFormal.Foundations.GReach`) with the guard
"has some tier at or above the floor".

**A finding, not a weakening.**  The candidate also says "a later redaction is never undone by
fetching an older version".  That holds for a share without browse
(`default_share_never_undoes_a_redaction`), but under *both* browse policies a browse share
exposes an approved version that a later approved redaction superseded
(`browse_exposes_a_superseded_version`).  The spec text (D29) claims the share-time cut-off
prevents this; it prevents only versions approved *after* the share.  Recorded as a gap rather
than modelled away.
-/
namespace FerrosaFormal.Memory.Share

open FerrosaFormal.Foundations
open FerrosaFormal.Memory.Truncation

/-! ## Tiers and the floor (D1, D4) -/

inductive Tier where
  | data
  | information
  | knowledge
  | wisdom
  deriving DecidableEq, Repr

def Tier.rank : Tier → Nat
  | .data => 0
  | .information => 1
  | .knowledge => 2
  | .wisdom => 3

universe u

/-- The graph a share is evaluated over.  `tier` is a relation: an entity may carry several
    tiers (Q-IFLOW-07). -/
structure Graph (V : Type u) where
  tier : V → Tier → Prop
  edge : V → V → Prop

variable {V : Type u}

/-- `shareable(E) :- tier(E, t)` for each `t` at or above the floor (D4). -/
def Shareable (G : Graph V) (floor : Tier) (v : V) : Prop :=
  ∃ t, G.tier v t ∧ floor.rank ≤ t.rank

structure ShareGrant (V : Type u) where
  seeds : V → Prop
  hops : Nat
  floor : Tier

/-- `ShareGrant::new`, as Q-IFLOW-07 decides it: refuse above `maxHops`, never clamp. -/
def mkShareGrant (maxHops : Nat) (seeds : V → Prop) (hops : Nat) (floor : Tier) :
    Except HopRefusal (ShareGrant V) :=
  (boundedHops maxHops hops).map fun h => ⟨seeds, h, floor⟩

/-- What the grant reaches: D4's `shared(E)`. -/
def Shared (G : Graph V) (g : ShareGrant V) (v : V) : Prop :=
  GReach (Shareable G g.floor) G.edge g.seeds g.hops v

/-! ## The floor -/

/-- **No below-floor bridge.**  Everything shared is reached by a walk of at most `hops` hops
    from a seed, every vertex of which — seed, interior and target — is at or above the floor. -/
theorem shared_only_through_the_floor {G : Graph V} {g : ShareGrant V} {y : V}
    (h : Shared G g y) :
    ∃ (n : Nat) (f : Nat → V), n ≤ g.hops ∧ f n = y ∧ g.seeds (f 0) ∧ (∀ i, i < n → G.edge (f i) (f (i + 1))) ∧
      ∀ i, i ≤ n → Shareable G g.floor (f i) := by
  obtain ⟨n, f, hn, hy, hp⟩ := greach_iff_path.mp h
  exact ⟨n, f, hn, hy, hp.seed0, hp.edges, hp.guarded⟩

/-- Nothing below the floor is ever emitted. -/
theorem shared_is_at_or_above_floor {G : Graph V} {g : ShareGrant V} {y : V} (h : Shared G g y) :
    Shareable G g.floor y :=
  GReach.vis_of h

/-- **A seed below the floor shares nothing.** -/
theorem seed_below_floor_shares_nothing {G : Graph V} {g : ShareGrant V}
    (hs : ∀ s, g.seeds s → ¬ Shareable G g.floor s) (y : V) : ¬ Shared G g y := by
  intro h
  obtain ⟨_, f, _, _, hp⟩ := greach_iff_path.mp h
  exact hs _ hp.seed0 (hp.guarded 0 (Nat.zero_le _))

/-- **Monotone in hops.** -/
theorem shared_mono_hops {G : Graph V} {g : ShareGrant V} {k : Nat} (hk : g.hops ≤ k) {y : V}
    (h : Shared G g y) : Shared G { g with hops := k } y :=
  GReach.mono_hops h hk

/-- **Antitone in the floor.**  Lowering the floor never removes anything. -/
theorem shared_antitone_floor {G : Graph V} {g : ShareGrant V} {f : Tier}
    (hf : f.rank ≤ g.floor.rank) {y : V} (h : Shared G g y) : Shared G { g with floor := f } y :=
  GReach.mono (fun _ ⟨t, ht, hr⟩ => ⟨t, ht, Nat.le_trans hf hr⟩) (fun _ _ h => h) (fun _ h => h) h

/-- **Changing a below-floor item never changes a share.**  Its edges may be rewired
    arbitrarily; as long as it stays below the floor, the share is the same. -/
theorem below_floor_item_is_unobservable {G : Graph V} {g : ShareGrant V} {d : V}
    (hd : ¬ Shareable G g.floor d) (edge' : V → V → Prop)
    (he : ∀ a b, a ≠ d → b ≠ d → (G.edge a b ↔ edge' a b)) {y : V} :
    Shared G g y ↔ Shared { G with edge := edge' } g y :=
  greach_ignores_invisible_node hd (fun _ _ => Iff.rfl) he

/-- The hop count is never clamped. -/
theorem share_grant_hops_exact {maxHops hops : Nat} {seeds : V → Prop} {floor : Tier}
    {g : ShareGrant V} (h : mkShareGrant maxHops seeds hops floor = .ok g) :
    g.hops = hops ∧ hops ≤ maxHops := by
  unfold mkShareGrant at h
  cases hb : boundedHops maxHops hops with
  | error e => rw [hb] at h; cases h
  | ok k =>
      rw [hb] at h
      cases h
      exact boundedHops_never_clamps hb

theorem share_grant_refuses_too_many_hops {maxHops hops : Nat} {seeds : V → Prop} {floor : Tier}
    (h : maxHops < hops) :
    mkShareGrant maxHops seeds hops floor = .error (.tooManyHops hops maxHops) := by
  unfold mkShareGrant
  rw [boundedHops_refuses h]
  rfl

/-! ## A share is a decision: a truncated evaluation shares nothing -/

/-- The evaluator's result for a share: `some` only when it settled. -/
def resolveShare {α : Type u} (r : Facts α × Completeness) : Option (Facts α) :=
  match r.2 with
  | .settled => some r.1
  | .truncated => none

/-- A share resolves only from a settled evaluation, and then to the perfect model. -/
theorem resolveShare_sound {α : Type u} (ss : List (Stratum α)) (fuel : Nat) (L F : Facts α)
    (h : resolveShare (evaluate ss fuel L) = some F) : F = perfect ss L := by
  rcases hr : evaluate ss fuel L with ⟨F', _ | _⟩ <;> rw [hr] at h <;> simp [resolveShare] at h
  subst h
  exact settled_is_perfect ss fuel L _ hr

theorem resolveShare_truncated {α : Type u} (r : Facts α × Completeness)
    (h : r.2 = .truncated) : resolveShare r = none := by
  simp [resolveShare, h]

/-! ## Projection by trust class (D6, Q-IFLOW-08) -/

inductive TrustClass where
  | personal
  | team
  | partner
  | «public»
  | archive
  deriving DecidableEq, Repr

/-- The classes that receive full content. -/
def TrustClass.full : TrustClass → Bool
  | .personal | .team => true
  | .partner | .«public» | .archive => false

structure Item where
  title : String
  summary : String
  provenance : String
  hash : String
  body : String

inductive View where
  | full (i : Item)
  | stub (title summary provenance hash : String)

def View.level : View → Nat
  | .full _ => 1
  | .stub .. => 0

/-- What a recipient of class `c` is sent. -/
def project (c : TrustClass) (i : Item) : View :=
  if c.full then .full i else .stub i.title i.summary i.provenance i.hash

/-- **Projection is monotone in trust class**, for every ranking of the classes in which the
    full-content classes outrank the stub classes.  The relative order of Partner, Public and
    Archive is not decided anywhere and does not matter: they receive the same projection. -/
theorem project_monotone (rank : TrustClass → Nat)
    (hrank : ∀ a b, a.full = true → b.full = false → rank b < rank a)
    {a b : TrustClass} (hab : rank a ≤ rank b) (i : Item) :
    (project a i).level ≤ (project b i).level := by
  unfold project
  cases ha : a.full <;> cases hb : b.full <;> simp [View.level]
  have := hrank a b ha hb
  omega

/-- **A stub reveals no body.**  Two items that agree on the stub fields project identically to
    a stub-class recipient, whatever their bodies. -/
theorem stub_hides_the_body {c : TrustClass} (hc : c.full = false) {i j : Item}
    (ht : i.title = j.title) (hs : i.summary = j.summary) (hp : i.provenance = j.provenance)
    (hh : i.hash = j.hash) : project c i = project c j := by
  simp [project, hc, ht, hs, hp, hh]

/-! ## Versions (D17, D29, D30, D33, F-5) -/

structure Version where
  id : Nat
  approvedAt : Option Nat

/-- Approved at or before `t`. -/
def ApprovedBy (v : Version) (t : Nat) : Prop := ∃ a, v.approvedAt = some a ∧ a ≤ t

/-- The current approved version at `t`: approved by `t`, and no version of the item was
    approved later (approval supersedes automatically, D30). -/
def Current (vs : List Version) (t : Nat) (v : Version) : Prop :=
  v ∈ vs ∧ ApprovedBy v t ∧
    ∀ w ∈ vs, ∀ a b, w.approvedAt = some a → a ≤ t → v.approvedAt = some b → a ≤ b

/-- The browse cut-off: D29 (share time) or F-5 (follows the current approval). -/
inductive BrowsePolicy where
  | asOfShareTime
  | followsCurrent
  deriving DecidableEq, Repr

structure VersionShare where
  sharedAt : Nat
  browse : Bool

def cutoff : BrowsePolicy → VersionShare → Nat → Nat
  | .asOfShareTime, sh, _ => sh.sharedAt
  | .followsCurrent, _, now => now

/-- What a recipient may fetch at `now`. -/
def Exposed (pol : BrowsePolicy) (vs : List Version) (sh : VersionShare) (now : Nat)
    (v : Version) : Prop :=
  if sh.browse then v ∈ vs ∧ ApprovedBy v (cutoff pol sh now) else Current vs now v

/-- **Only approved versions are ever exposed** — never a draft, a proposal or a rejected
    version — under either browse policy (for a share made in the past). -/
theorem exposed_only_approved {pol : BrowsePolicy} {vs : List Version} {sh : VersionShare}
    {now : Nat} (hnow : sh.sharedAt ≤ now) {v : Version} (h : Exposed pol vs sh now v) :
    v ∈ vs ∧ ApprovedBy v now := by
  unfold Exposed at h
  cases hb : sh.browse
  · rw [hb] at h; exact ⟨h.1, h.2.1⟩
  · rw [hb] at h
    obtain ⟨hv, a, ha, hle⟩ := h
    refine ⟨hv, a, ha, ?_⟩
    cases pol
    · exact Nat.le_trans hle hnow
    · exact hle

/-- **Without browse, a share follows the current approved version** (D33). -/
theorem default_share_is_current {pol : BrowsePolicy} {vs : List Version} {sh : VersionShare}
    (hb : sh.browse = false) {now : Nat} {v : Version} :
    Exposed pol vs sh now v ↔ Current vs now v := by
  simp [Exposed, hb]

/-- **Without browse, a later redaction is never undone.**  Once a newer version is approved, an
    older one is no longer exposed. -/
theorem default_share_never_undoes_a_redaction {pol : BrowsePolicy} {vs : List Version}
    {sh : VersionShare} (hb : sh.browse = false) {old new : Version} (hnew : new ∈ vs)
    {a b now : Nat} (ho : old.approvedAt = some a) (hn : new.approvedAt = some b) (hab : a < b)
    (hbn : b ≤ now) : ¬ Exposed pol vs sh now old := by
  rw [default_share_is_current hb]
  rintro ⟨_, _, hmax⟩
  have := hmax new hnew b a hn hbn ho
  omega

/-- **D29's share-time cut-off** bounds a browse share by the versions approved when it was
    made. -/
theorem browse_as_of_share_time {vs : List Version} {sh : VersionShare} (hb : sh.browse = true)
    {now : Nat} {v : Version} (h : Exposed .asOfShareTime vs sh now v) :
    ApprovedBy v sh.sharedAt := by
  simp [Exposed, hb, cutoff] at h
  exact h.2

/-- **F-5: a browse share follows the current approved version.** -/
theorem browse_follows_current {vs : List Version} {sh : VersionShare} (hb : sh.browse = true)
    {now : Nat} {v : Version} (h : Current vs now v) : Exposed .followsCurrent vs sh now v := by
  simp only [Exposed, hb, cutoff, ↓reduceIte]
  exact ⟨h.1, h.2.1⟩

/-- The finding: a browse share, under either policy, exposes a version that a later approved
    redaction superseded.  Version 0 is approved at 1, the redacting version 1 at 2; the share
    is made at 2 and read at 3. -/
theorem browse_exposes_a_superseded_version (pol : BrowsePolicy) :
    let vs := [⟨0, some 1⟩, ⟨1, some 2⟩]
    Exposed pol vs ⟨2, true⟩ 3 ⟨0, some 1⟩ ∧ ¬ Current vs 3 ⟨0, some 1⟩ := by
  refine ⟨?_, ?_⟩
  · cases pol <;> simp [Exposed, cutoff, ApprovedBy]
  · rintro ⟨_, _, hmax⟩
    have := hmax ⟨1, some 2⟩ (by simp) 2 1 rfl (by decide) rfl
    omega

/-! ## No downgrade (D15) and imports never become your Wisdom (D9) -/

inductive Mode where
  | live
  | snapshot
  deriving DecidableEq, Repr

inductive RecipientOp where
  | read
  | downgrade
  deriving DecidableEq, Repr

inductive RecipientRefusal where
  | downgradeRefused
  deriving DecidableEq, Repr

/-- What a recipient's signed client does with a share. -/
def recipientStep (m : Mode) : RecipientOp → Except RecipientRefusal Mode
  | .read => .ok m
  | .downgrade => .error .downgradeRefused

/-- **No recipient operation changes a share's mode.** -/
theorem recipient_never_changes_mode {m m' : Mode} {op : RecipientOp}
    (h : recipientStep m op = .ok m') : m' = m := by
  cases op <;> simp [recipientStep] at h
  · cases h; rfl

inductive Shelf where
  | own (t : Tier)
  | imported (sender : Nat)
  deriving DecidableEq, Repr

/-- A person's promotion acts on their own shelf; an import stays on the import shelf. -/
def promote : Shelf → Tier → Shelf
  | .own _, t => .own t
  | .imported s, _ => .imported s

def IsOwnWisdom : Shelf → Prop
  | .own .wisdom => True
  | _ => False

/-- **An import is never the importer's Wisdom**, after any sequence of promotions. -/
theorem import_never_own_wisdom (sender : Nat) :
    ∀ ts : List Tier, ¬ IsOwnWisdom (ts.foldl promote (.imported sender)) := by
  intro ts
  have : ∀ ts : List Tier, ts.foldl promote (.imported sender) = .imported sender := by
    intro ts
    induction ts with
    | nil => rfl
    | cons t ts ih => simpa [List.foldl, promote] using ih
  rw [this ts]
  simp [IsOwnWisdom]

/-! ## Non-vacuity: the `sharing.rs` example graph

```text
  0 rust-skill (W)
    ├─▶ 1 streaming-pattern (K) ─▶ 2 deep-scene (K)
    ├─▶ 4 corpus-doc (I) ────────▶ 3 hidden-scene (K)
    └─▶ 5 session-log (D)
```
-/

def tierOf : Nat → Tier
  | 0 => .wisdom
  | 1 => .knowledge
  | 2 => .knowledge
  | 3 => .knowledge
  | 4 => .information
  | _ => .data

def exampleEdges : List (Nat × Nat) := [(0, 1), (0, 4), (0, 5), (1, 2), (4, 3)]

def example_graph : Graph Nat where
  tier v t := t = tierOf v
  edge a b := (a, b) ∈ exampleEdges

def skillGrant : ShareGrant Nat := ⟨(· = 0), 2, .knowledge⟩

/-- The hypotheses hold: two hops at the knowledge floor reach `deep-scene`. -/
theorem example_reaches_deep : Shared example_graph skillGrant 2 :=
  .step (x := 1) (.step (x := 0) (.base rfl ⟨.wisdom, rfl, by decide⟩) (by simp [example_graph, exampleEdges])
    ⟨.knowledge, rfl, by decide⟩) (by simp [example_graph, exampleEdges]) ⟨.knowledge, rfl, by decide⟩

/-- The floor bites: `hidden-scene` is two hops away and at the knowledge tier, but its only
    way in is through the corpus document, so it is not shared. -/
theorem example_no_bridge_to_hidden : ¬ Shared example_graph skillGrant 3 := by
  intro h
  cases h with
  | base hs _ => cases hs
  | @step k x _ hx he _ =>
      have hx4 : x = 4 := by
        simp [example_graph, exampleEdges] at he
        exact he
      subst hx4
      obtain ⟨t, ht, hr⟩ := GReach.vis_of hx
      simp [example_graph] at ht
      subst ht
      simp [tierOf, Tier.rank, skillGrant] at hr

/-- Without the floor (floor `data`) the same item is reached: the guard is what excludes it. -/
theorem example_hidden_without_floor : Shared example_graph { skillGrant with floor := .data } 3 :=
  .step (x := 4) (.step (x := 0) (.base rfl ⟨.wisdom, rfl, by decide⟩) (by simp [example_graph, exampleEdges])
    ⟨.information, rfl, by decide⟩) (by simp [example_graph, exampleEdges]) ⟨.knowledge, rfl, by decide⟩

/-- A seed below the floor (the session log, Data) shares nothing at the knowledge floor. -/
example (y : Nat) : ¬ Shared example_graph ⟨(· = 5), 3, .knowledge⟩ y :=
  seed_below_floor_shares_nothing (by
    rintro s rfl ⟨t, ht, hr⟩
    simp [example_graph] at ht
    subst ht
    simp [tierOf, Tier.rank] at hr) y

/-- Projection examples: a Team recipient gets the body, a Partner a stub. -/
example : (project TrustClass.team ⟨"t", "s", "p", "h", "body"⟩).level = 1 := rfl
example : (project TrustClass.partner ⟨"t", "s", "p", "h", "body"⟩).level = 0 := rfl

/-- Version examples: without browse, the redacted version 0 is not exposed at 3. -/
example : ¬ Exposed .asOfShareTime [⟨0, some 1⟩, ⟨1, some 2⟩] ⟨2, false⟩ 3 ⟨0, some 1⟩ :=
  default_share_never_undoes_a_redaction (new := ⟨1, some 2⟩) (a := 1) (b := 2) rfl (by simp) rfl
    rfl (by decide) (by decide)

/-- …and the current version 1 is. -/
example : Exposed .asOfShareTime [⟨0, some 1⟩, ⟨1, some 2⟩] ⟨2, false⟩ 3 ⟨1, some 2⟩ := by
  simp only [Exposed, Bool.false_eq_true, ↓reduceIte]
  refine ⟨by simp, ⟨2, rfl, by decide⟩, ?_⟩
  intro w hw a b hwa _ hb
  simp at hw
  rcases hw with rfl | rfl <;> simp at hwa hb <;> omega

end FerrosaFormal.Memory.Share
