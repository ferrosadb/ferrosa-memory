import FerrosaAuth
import FerrosaFormal.Foundations.GuardedReach

/-!
# X-10 — Tag access is default-deny and a denied node is never a bridge

Sources:
* `specs/knowledge-assist/adr-011-tag-based-subgraph-authorization.md` D11.1 (default deny; a
  grant is positive), D11.2 (visibility constrains traversal), D11.4 (the `TAGGED_AS` /
  `PARENT_TAG` edge graph is authoritative), D11.5 (ancestor closure; a `PARENT_TAG` edge is a
  policy change; denies inherit too);
* `specs/formal-candidates/answers.md`:
  - Q-IFLOW-01 — default-deny applies now;
  - Q-IFLOW-02 / -03 — `grant_tag` / `deny_tag` attach to roles and reach a caller through the
    role closure (`FerrosaAuth.Spec.Reach`, foundation F-01); a deny on any tag in the ancestor
    closure beats every grant, at any depth;
  - Q-IFLOW-04 — an untagged entity carries the tenant's implicit default tag, granted to every
    tenant member unless denied;
  - Q-IFLOW-06 — a denied region looks absent (non-interference).
  (Q-IFLOW-05, derived facts carry the union over all derivations, is X-11 and not modelled
  here.)

The model reads the edge graph directly (D11.4): `taggedAs` is `TAGGED_AS`, `parent` is
`PARENT_TAG`, and coverage is their reflexive-transitive closure `Anc`.  No acyclicity or
finiteness is assumed, so the theorems cover every tag hierarchy, including tags not yet
created.  Tenant membership is a parameter (`tenantMember`) because the tenant boundary is above
this model: everything here is inside one tenant.

`reach` is the F-02 guarded k-hop reach with guard `Visible`.
-/
namespace FerrosaFormal.Memory.TagAccess

open FerrosaFormal.Foundations
open FerrosaAuth.Spec (Reach MemberGrant)

universe u v

/-- `Anc parent t a`: `a` is `t` or an ancestor of `t` along `PARENT_TAG` (child → parent).  A
    grant or deny on `a` covers `t`. -/
inductive Anc {Tag : Type v} (parent : Tag → Tag → Prop) : Tag → Tag → Prop where
  | refl (t : Tag) : Anc parent t t
  | step {t w a : Tag} : parent t w → Anc parent w a → Anc parent t a

section Anc
variable {Tag : Type v} {parent : Tag → Tag → Prop}

theorem Anc.trans {t w a : Tag} (h1 : Anc parent t w) (h2 : Anc parent w a) : Anc parent t a := by
  induction h1 with
  | refl => exact h2
  | step hp _ ih => exact .step hp (ih h2)

theorem Anc.mono {parent' : Tag → Tag → Prop} (hsub : ∀ a b, parent a b → parent' a b)
    {t a : Tag} (h : Anc parent t a) : Anc parent' t a := by
  induction h with
  | refl => exact .refl _
  | step hp _ ih => exact .step (hsub _ _ hp) ih

/-- A walk up a hierarchy with one added edge `c → p` either avoids it, or reaches `c` in the
    old hierarchy and continues from `p` (in the new one). -/
theorem Anc.add_edge {c p t a : Tag}
    (h : Anc (fun x y => parent x y ∨ (x = c ∧ y = p)) t a) :
    Anc parent t a ∨ (Anc parent t c ∧ Anc (fun x y => parent x y ∨ (x = c ∧ y = p)) p a) := by
  induction h with
  | refl => exact .inl (.refl _)
  | @step t w a hp hw ih =>
      rcases hp with hold | ⟨rfl, rfl⟩
      · rcases ih with h | ⟨h1, h2⟩
        · exact .inl (.step hold h)
        · exact .inr ⟨.step hold h1, h2⟩
      · exact .inr ⟨.refl _, hw⟩

end Anc

/-- One tenant's access state, as the edge graph and the role model hold it. -/
structure World (V : Type u) (Tag : Type v) where
  /-- `PARENT_TAG` edges, child → parent. -/
  parent : Tag → Tag → Prop
  /-- `TAGGED_AS` edges: the authoritative tags (D11.4). -/
  taggedAs : V → Tag → Prop
  /-- The data edges a walk follows. -/
  edge : V → V → Prop
  /-- The tenant's implicit default tag (Q-IFLOW-04). -/
  defaultTag : Tag
  /-- Role membership, as in the RBAC model (F-01). -/
  members : List MemberGrant
  /-- `grant_tag` / `deny_tag`, held by roles (Q-IFLOW-02). -/
  grantTag : Nat → Tag → Prop
  denyTag : Nat → Tag → Prop
  /-- Who belongs to the tenant (receives the default tag). -/
  tenantMember : Nat → Prop

variable {V : Type u} {Tag : Type v}

def Untagged (W : World V Tag) (e : V) : Prop := ∀ t, ¬ W.taggedAs e t

/-- The tags an entity carries: its `TAGGED_AS` tags, or the default tag if it has none. -/
def ETag (W : World V Tag) (e : V) (t : Tag) : Prop :=
  W.taggedAs e t ∨ (Untagged W e ∧ t = W.defaultTag)

/-- Caller `c` holds a grant on tag `a`: through some role in its closure, or the default tag
    as a tenant member. -/
def GrantedTag (W : World V Tag) (c : Nat) (a : Tag) : Prop :=
  (∃ r, Reach W.members c r ∧ W.grantTag r a) ∨ (a = W.defaultTag ∧ W.tenantMember c)

def DeniedTag (W : World V Tag) (c : Nat) (a : Tag) : Prop :=
  ∃ r, Reach W.members c r ∧ W.denyTag r a

/-- D11.1 `denied(X) :- deny_tag(T), tag(X, T)`, with `tag` closed under ancestors (D11.5). -/
def Denied (W : World V Tag) (c : Nat) (e : V) : Prop :=
  ∃ t a, ETag W e t ∧ Anc W.parent t a ∧ DeniedTag W c a

/-- D11.1 `visible(X) :- grant_tag(T), tag(X, T), not denied(X)`. -/
def Visible (W : World V Tag) (c : Nat) (e : V) : Prop :=
  (∃ t a, ETag W e t ∧ Anc W.parent t a ∧ GrantedTag W c a) ∧ ¬ Denied W c e

/-- D11.2 `reach`, bounded by hops: the F-02 guarded reach with guard `Visible`. -/
def Reachable (W : World V Tag) (c : Nat) (seeds : V → Prop) (hops : Nat) (e : V) : Prop :=
  GReach (Visible W c) W.edge seeds hops e

/-! ## Default deny (D11.1, Q-IFLOW-01) -/

/-- **Visibility needs a positive grant** covering one of the entity's tags. -/
theorem visible_needs_a_grant {W : World V Tag} {c : Nat} {e : V} (h : Visible W c e) :
    ∃ t a, ETag W e t ∧ Anc W.parent t a ∧ GrantedTag W c a :=
  h.1

/-- **A caller holding no grant at all sees nothing.** -/
theorem no_grant_sees_nothing {W : World V Tag} {c : Nat} (h : ∀ a, ¬ GrantedTag W c a) (e : V) :
    ¬ Visible W c e := by
  rintro ⟨⟨_, a, _, _, hg⟩, _⟩
  exact h a hg

/-- A caller outside the tenant whose roles hold no grant sees nothing — not even untagged
    entities. -/
theorem outsider_without_grants_sees_nothing {W : World V Tag} {c : Nat}
    (hm : ¬ W.tenantMember c) (hr : ∀ r a, Reach W.members c r → ¬ W.grantTag r a) (e : V) :
    ¬ Visible W c e :=
  no_grant_sees_nothing (fun a h => by
    rcases h with ⟨r, hrr, hg⟩ | ⟨_, hmem⟩
    · exact hr r a hrr hg
    · exact hm hmem) e

/-! ## Deny wins anywhere in the closure (Q-IFLOW-03) -/

/-- **A deny on any ancestor of any of the entity's tags beats every grant.** -/
theorem deny_anywhere_wins {W : World V Tag} {c : Nat} {e : V} {t a : Tag} (ht : ETag W e t)
    (ha : Anc W.parent t a) (hd : DeniedTag W c a) : ¬ Visible W c e :=
  fun h => h.2 ⟨t, a, ht, ha, hd⟩

/-! ## Untagged entities (Q-IFLOW-04) -/

/-- **An untagged entity is visible to a tenant member unless the default tag is denied.** -/
theorem member_sees_untagged {W : World V Tag} {c : Nat} {e : V} (hu : Untagged W e)
    (hm : W.tenantMember c) (hnd : ∀ a, Anc W.parent W.defaultTag a → ¬ DeniedTag W c a) :
    Visible W c e := by
  refine ⟨⟨W.defaultTag, W.defaultTag, .inr ⟨hu, rfl⟩, .refl _, .inr ⟨rfl, hm⟩⟩, ?_⟩
  rintro ⟨t, a, ht, hta, hd⟩
  rcases ht with ht | ⟨_, rfl⟩
  · exact hu t ht
  · exact hnd a hta hd

/-- …and invisible as soon as the default tag (or an ancestor of it) is denied. -/
theorem denied_default_hides_untagged {W : World V Tag} {c : Nat} {e : V} (hu : Untagged W e)
    {a : Tag} (ha : Anc W.parent W.defaultTag a) (hd : DeniedTag W c a) : ¬ Visible W c e :=
  deny_anywhere_wins (.inr ⟨hu, rfl⟩) ha hd

/-! ## No bridge (D11.2) and non-interference (Q-IFLOW-06) -/

/-- **A denied node is never on a reach path** — neither endpoint nor interior vertex. -/
theorem denied_never_on_a_path {W : World V Tag} {c : Nat} {seeds : V → Prop} {n : Nat}
    {f : Nat → V} (hp : GPath (Visible W c) W.edge seeds n f) {d : V} (hd : Denied W c d) :
    ∀ i, i ≤ n → f i ≠ d :=
  excluded_never_on_a_path hp (fun h => h.2 hd)

/-- Reach is exactly a guarded walk (F-02 path characterisation, instantiated). -/
theorem reachable_iff_path {W : World V Tag} {c : Nat} {seeds : V → Prop} {hops : Nat} {y : V} :
    Reachable W c seeds hops y ↔
      ∃ (n : Nat) (f : Nat → V), n ≤ hops ∧ f n = y ∧ GPath (Visible W c) W.edge seeds n f :=
  greach_iff_path

/-- **Changing an invisible node never changes reach.**  Its data edges may be rewired and its
    seed status changed; while it stays invisible, `reach` is the same. -/
theorem invisible_node_is_unobservable {W : World V Tag} {c : Nat} {d : V}
    (hd : ¬ Visible W c d) (edge' : V → V → Prop)
    (he : ∀ a b, a ≠ d → b ≠ d → (W.edge a b ↔ edge' a b))
    {seeds seeds' : V → Prop} (hs : ∀ x, x ≠ d → (seeds x ↔ seeds' x)) {hops : Nat} {y : V} :
    Reachable W c seeds hops y ↔ Reachable { W with edge := edge' } c seeds' hops y :=
  greach_ignores_invisible_node hd hs he

/-! ## Monotonicity of policy edits (D11.5) -/

/-- **A grant only widens.** -/
theorem grant_widens {W : World V Tag} {grant' : Nat → Tag → Prop}
    (hg : ∀ r a, W.grantTag r a → grant' r a) {c : Nat} {e : V} (h : Visible W c e) :
    Visible { W with grantTag := grant' } c e := by
  obtain ⟨⟨t, a, ht, ha, hga⟩, hnd⟩ := h
  refine ⟨⟨t, a, ht, ha, ?_⟩, hnd⟩
  rcases hga with ⟨r, hr, hgr⟩ | hdef
  · exact .inl ⟨r, hr, hg r a hgr⟩
  · exact .inr hdef

/-- **A deny only narrows.** -/
theorem deny_narrows {W : World V Tag} {deny' : Nat → Tag → Prop}
    (hd : ∀ r a, W.denyTag r a → deny' r a) {c : Nat} {e : V}
    (h : Visible { W with denyTag := deny' } c e) : Visible W c e := by
  obtain ⟨hg, hnd⟩ := h
  refine ⟨hg, ?_⟩
  rintro ⟨t, a, ht, ha, r, hr, hdr⟩
  exact hnd ⟨t, a, ht, ha, r, hr, hd r a hdr⟩

/-- Reach inherits both: more grants reach at least as far. -/
theorem grant_widens_reach {W : World V Tag} {grant' : Nat → Tag → Prop}
    (hg : ∀ r a, W.grantTag r a → grant' r a) {c : Nat} {seeds : V → Prop} {hops : Nat} {y : V}
    (h : Reachable W c seeds hops y) : Reachable { W with grantTag := grant' } c seeds hops y :=
  GReach.mono (fun _ hv => grant_widens hg hv) (fun _ _ h => h) (fun _ h => h) h

/-- **Tagging an entity with a fresh tag that no grant covers never widens anything.**  (It may
    narrow: an untagged entity loses its default tag.) -/
theorem fresh_tag_never_widens {W : World V Tag} {c : Nat} {e₀ : V} {f : Tag}
    (hf : ∀ a, Anc W.parent f a → ¬ GrantedTag W c a) {x : V}
    (h : Visible { W with taggedAs := fun y t => W.taggedAs y t ∨ (y = e₀ ∧ t = f) } c x) :
    Visible W c x := by
  obtain ⟨⟨t, a, ht, ha, hg⟩, hnd⟩ := h
  -- the covering tag is an old `TAGGED_AS` tag, or the default tag of a still-untagged entity
  have hold : ETag W x t := by
    rcases ht with (ht | ⟨_, rfl⟩) | ⟨hu, rfl⟩
    · exact .inl ht
    · exact absurd hg (hf a ha)
    · exact .inr ⟨fun t' h' => hu t' (.inl h'), rfl⟩
  refine ⟨⟨t, a, hold, ha, hg⟩, ?_⟩
  rintro ⟨t', a', ht', ha', hd⟩
  apply hnd
  refine ⟨t', a', ?_, ha', hd⟩
  rcases ht' with ht' | ⟨hu, rfl⟩
  · exact .inl (.inl ht')
  · -- `x` was untagged; it still is, since the grant above came through the default tag
    rcases ht with (ht | ⟨rfl, rfl⟩) | ⟨hu', _⟩
    · exact absurd ht (hu _)
    · exact absurd hg (hf a ha)
    · exact .inr ⟨hu', rfl⟩

/-- **A `PARENT_TAG` edge `c₀ → p` never narrows when nothing at or above `p` is denied**; with a
    grant above `p` it can widen (`new_child_under_grant_widens`), which is why D11.5 makes tag
    creation a governed operation. -/
theorem parent_edge_without_deny_only_widens {W : World V Tag} {c : Nat} {c₀ p : Tag}
    (hnd : ∀ a, Anc (fun x y => W.parent x y ∨ (x = c₀ ∧ y = p)) p a → ¬ DeniedTag W c a)
    {e : V} (h : Visible W c e) :
    Visible { W with parent := fun x y => W.parent x y ∨ (x = c₀ ∧ y = p) } c e := by
  obtain ⟨⟨t, a, ht, ha, hg⟩, hnot⟩ := h
  refine ⟨⟨t, a, ht, ha.mono (fun _ _ h => .inl h), hg⟩, ?_⟩
  rintro ⟨t', a', ht', ha', hd⟩
  rcases Anc.add_edge ha' with hold | ⟨_, hp⟩
  · exact hnot ⟨t', a', ht', hold, hd⟩
  · exact hnd a' hp hd

/-! ## Non-vacuity

Tags: `0` engineering, `1` team-x (child of engineering), `2` hr, `3` the default tag.
Entities: `0` and `3` tagged team-x, `1` tagged hr, `2` untagged.  Data edges `0 → 1 → 3`.
Caller `7` is a tenant member and a member of role `9`, which holds a grant on engineering and a
deny on hr.
-/

def exampleWorld : World Nat Nat where
  parent t w := t = 1 ∧ w = 0
  taggedAs e t := (e = 0 ∧ t = 1) ∨ (e = 3 ∧ t = 1) ∨ (e = 1 ∧ t = 2)
  edge a b := (a, b) ∈ [(0, 1), (1, 3)]
  defaultTag := 3
  members := [⟨7, 9, none, false⟩]
  grantTag r a := r = 9 ∧ a = 0
  denyTag r a := r = 9 ∧ a = 2
  tenantMember c := c = 7

theorem seven_in_nine : Reach exampleWorld.members 7 9 :=
  .step ⟨7, 9, none, false⟩ (by simp [exampleWorld]) rfl (.refl 9)

/-- Reach in the example's membership list starts at 7 and can only stay or go to 9. -/
theorem example_reach {r : Nat} (h : Reach exampleWorld.members 7 r) : r = 7 ∨ r = 9 := by
  cases h with
  | refl => exact .inl rfl
  | step m hm ha hr =>
      simp [exampleWorld] at hm
      subst hm
      cases hr with
      | refl => exact .inr rfl
      | step m' hm' ha' _ =>
          simp [exampleWorld] at hm'
          subst hm'
          simp at ha'

theorem example_hr_has_no_parents {a : Nat} (h : Anc exampleWorld.parent 2 a) : a = 2 := by
  cases h with
  | refl => rfl
  | step hp _ => simp [exampleWorld] at hp

/-- The caller is not denied team-x or anything above it. -/
theorem example_not_denied_teamx {e : Nat} (he : e = 0 ∨ e = 3) : ¬ Denied exampleWorld 7 e := by
  rintro ⟨t, a, ht, ha, r, hr, hd⟩
  simp [exampleWorld] at hd
  obtain ⟨rfl, rfl⟩ := hd
  rcases ht with ht | ⟨hu, _⟩
  · simp [exampleWorld] at ht
    rcases ht with ⟨_, rfl⟩ | ⟨_, rfl⟩ | ⟨rfl, rfl⟩
    · cases ha with
      | step hp ha' =>
          simp [exampleWorld] at hp
          obtain ⟨_, rfl⟩ := hp
          cases ha' with
          | step hp' _ => simp [exampleWorld] at hp'
    · cases ha with
      | step hp ha' =>
          simp [exampleWorld] at hp
          obtain ⟨_, rfl⟩ := hp
          cases ha' with
          | step hp' _ => simp [exampleWorld] at hp'
    · omega
  · rcases he with rfl | rfl
    · exact hu 1 (.inl ⟨rfl, rfl⟩)
    · exact hu 1 (.inr (.inl ⟨rfl, rfl⟩))

/-- The hypotheses hold: entity 0 (team-x) is visible through the grant on its parent tag. -/
theorem example_teamx_visible : Visible exampleWorld 7 0 :=
  ⟨⟨1, 0, .inl (.inl ⟨rfl, rfl⟩), .step ⟨rfl, rfl⟩ (.refl 0), .inl ⟨9, seven_in_nine, rfl, rfl⟩⟩,
    example_not_denied_teamx (.inl rfl)⟩

theorem example_three_visible : Visible exampleWorld 7 3 :=
  ⟨⟨1, 0, .inl (.inr (.inl ⟨rfl, rfl⟩)), .step ⟨rfl, rfl⟩ (.refl 0), .inl ⟨9, seven_in_nine, rfl, rfl⟩⟩,
    example_not_denied_teamx (.inr rfl)⟩

/-- The untagged entity 2 is visible to the member through the default tag. -/
theorem example_untagged_visible : Visible exampleWorld 7 2 :=
  member_sees_untagged (fun t h => by simp [exampleWorld] at h) rfl (by
    rintro a ha ⟨r, hr, hd⟩
    simp [exampleWorld] at hd
    obtain ⟨_, rfl⟩ := hd
    cases ha with
    | step hp _ => simp [exampleWorld] at hp)

/-- The deny bites: the hr entity 1 is not visible. -/
theorem example_hr_hidden : ¬ Visible exampleWorld 7 1 :=
  deny_anywhere_wins (t := 2) (.inl (.inr (.inr ⟨rfl, rfl⟩))) (.refl 2)
    ⟨9, seven_in_nine, rfl, rfl⟩

/-- The walk bites: entity 3 is visible and two hops from seed 0, but only through the hr node,
    so it is not reachable. -/
theorem example_no_bridge : ¬ Reachable exampleWorld 7 (· = 0) 2 3 := by
  intro h
  cases h with
  | base hs _ => cases hs
  | @step k x _ hx he _ =>
      have : x = 1 := by simp [exampleWorld] at he; exact he
      subst this
      exact example_hr_hidden hx.vis_of

/-- Without the guard, entity 3 is reached: the guard is what stops it. -/
example : GReach (fun _ => True) exampleWorld.edge (· = 0) 2 3 :=
  .step (x := 1) (.step (x := 0) (.base rfl trivial) (by simp [exampleWorld]) trivial)
    (by simp [exampleWorld]) trivial

/-- An outsider (caller 5: not a member, no roles) sees nothing, not even the untagged entity. -/
example (e : Nat) : ¬ Visible exampleWorld 5 e :=
  outsider_without_grants_sees_nothing (by simp [exampleWorld]) (by
    intro r a hr hg
    simp [exampleWorld] at hg
    obtain ⟨rfl, _⟩ := hg
    cases hr with
    | step m hm ha _ =>
        simp [exampleWorld] at hm
        subst hm
        simp at ha) e

/-- D11.5: a new tag `4` placed under engineering is covered by the existing grant, without
    touching the grant — the reason a `PARENT_TAG` edge is a governed operation. -/
theorem new_child_under_grant_widens :
    let W' : World Nat Nat :=
      { exampleWorld with
        parent := fun x y => exampleWorld.parent x y ∨ (x = 4 ∧ y = 0),
        taggedAs := fun e t => exampleWorld.taggedAs e t ∨ (e = 5 ∧ t = 4) }
    Visible W' 7 5 := by
  intro W'
  refine ⟨⟨4, 0, .inl (.inr ⟨rfl, rfl⟩), .step (.inr ⟨rfl, rfl⟩) (.refl 0),
    .inl ⟨9, seven_in_nine, rfl, rfl⟩⟩, ?_⟩
  rintro ⟨t, a, ht, ha, r, hr, hd⟩
  simp [W', exampleWorld] at hd
  obtain ⟨_, rfl⟩ := hd
  rcases ht with ht | ⟨hu, _⟩
  · simp [W', exampleWorld] at ht
    subst ht
    cases ha with
    | step hp ha' =>
        simp [W', exampleWorld] at hp
        obtain ⟨_, rfl⟩ := hp
        cases ha' with
        | step hp' _ => simp [W', exampleWorld] at hp'
  · exact hu 4 (.inr ⟨rfl, rfl⟩)

end FerrosaFormal.Memory.TagAccess
