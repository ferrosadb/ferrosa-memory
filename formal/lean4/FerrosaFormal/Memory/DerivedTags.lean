import FerrosaFormal.Memory.TagAccess

/-!
# X-11 — A derived fact carries the tag union of all its derivations

Sources:
* `specs/knowledge-assist/adr-011-tag-based-subgraph-authorization.md` D11.3 (a derived fact
  carries the union of its provenance tags; "a caller must hold both to see it"; without the
  rule derived facts are untagged and visible to nobody), and FMEA F1 via ADR-011 Consequences
  (the fixture: two differently-tagged readable facts whose join is visible to neither caller
  alone);
* `specs/formal-candidates/answers.md` Q-IFLOW-05 (union over ALL derivations; a caller sees the
  fact only if it can see all of them; chosen over "some derivation fully visible" as the
  strictest rule).

A derivation is a tree whose leaves are base entities (`ProvenanceStep` chains bottom out at base
facts).  Which trees derive a fact is a parameter, `derivs`: any set, finite or not, so a
recursive program's infinitely many derivations are covered.

Visibility of a base entity is `TagAccess.Visible`, reused unchanged (default deny, role grants,
ancestor closure, deny wins, the default tag).  A caller sees a derived fact when it has a
derivation and every leaf of every derivation is visible to the caller.

Headline theorems:

* `dtags_node`, `dtags_comm`, `union_*` — the tag labelling is a semilattice homomorphism into
  (tag sets, ∪); the union is order-independent (`listTags_perm`);
* `visible_derived_needs_every_leaf` — a caller who sees a derived fact sees every leaf of every
  derivation;
* `no_composed_disclosure` — **headline**: two facts readable by different callers never compose
  into a fact that either caller alone could not see;
* `deny_on_any_tag_hides` — a deny covering any tag in the union hides the derived fact;
* `conjunctive_union_sound` — reading D11.3 conjunctively on the union (every tag granted, none
  denied) implies leaf-wise visibility;
* `union_some_tag_leaks` — **finding**: reading the union with D11.1's existential rule (some
  tag granted, none denied) discloses the join of a finance and an engineering fact to an
  engineering-only caller (Q-CONTRA-01 must not be resolved that way for derived facts);
* `all_derivations_strictly_stricter` — the Q-IFLOW-05 choice is strictly stricter than "some
  derivation fully visible".
-/
namespace FerrosaFormal.Memory.DerivedTags

open FerrosaFormal.Memory.TagAccess

universe u v w

/-- A derivation tree: base entities at the leaves, rule applications above. -/
inductive Deriv (V : Type u) where
  | leaf (e : V)
  | step (rule : Nat) (premise : Deriv V)
  | join (rule : Nat) (l r : Deriv V)

variable {V : Type u} {Tag : Type v}

def leaves : Deriv V → List V
  | .leaf e => [e]
  | .step _ t => leaves t
  | .join _ l r => leaves l ++ leaves r

/-- A tag set. -/
abbrev TagSet (Tag : Type v) := Tag → Prop

def union (A B : TagSet Tag) : TagSet Tag := fun t => A t ∨ B t

/-- The empty tag set, the unit of the union. -/
def none : TagSet Tag := fun _ => False

theorem union_comm (A B : TagSet Tag) : union A B = union B A :=
  funext fun _ => propext ⟨Or.symm, Or.symm⟩

theorem union_assoc (A B C : TagSet Tag) : union (union A B) C = union A (union B C) :=
  funext fun _ => propext or_assoc

theorem union_idem (A : TagSet Tag) : union A A = A :=
  funext fun _ => propext or_self_iff

theorem union_none (A : TagSet Tag) : union A none = A :=
  funext fun _ => propext ⟨fun h => h.elim id False.elim, .inl⟩

/-- The tags of a derivation: the tags (default tag included) of its leaves. -/
def dtags (W : World V Tag) (t : Deriv V) : TagSet Tag :=
  fun tag => ∃ e ∈ leaves t, ETag W e tag

/-- **The labelling is a homomorphism** from rule application to union. -/
theorem dtags_node (W : World V Tag) (n : Nat) (l r : Deriv V) :
    dtags W (.join n l r) = union (dtags W l) (dtags W r) := by
  funext tag
  apply propext
  simp only [dtags, leaves, union, List.mem_append]
  constructor
  · rintro ⟨e, he | he, ht⟩
    · exact .inl ⟨e, he, ht⟩
    · exact .inr ⟨e, he, ht⟩
  · rintro (⟨e, he, ht⟩ | ⟨e, he, ht⟩)
    · exact ⟨e, .inl he, ht⟩
    · exact ⟨e, .inr he, ht⟩

/-- **Order-independence of premises.** -/
theorem dtags_comm (W : World V Tag) (n m : Nat) (l r : Deriv V) :
    dtags W (.join n l r) = dtags W (.join m r l) := by
  rw [dtags_node, dtags_node, union_comm]

/-- The union over a finite list of derivations, as a fold. -/
def listTags (W : World V Tag) : List (Deriv V) → TagSet Tag
  | [] => none
  | t :: ts => union (dtags W t) (listTags W ts)

theorem listTags_iff (W : World V Tag) :
    ∀ (ts : List (Deriv V)) (tag : Tag), listTags W ts tag ↔ ∃ t ∈ ts, dtags W t tag
  | [], _ => by simp [listTags, none]
  | t :: ts, tag => by
      simp only [listTags, union, listTags_iff W ts tag, List.mem_cons]
      constructor
      · rintro (h | ⟨t', ht', h⟩)
        · exact ⟨t, .inl rfl, h⟩
        · exact ⟨t', .inr ht', h⟩
      · rintro ⟨t', rfl | ht', h⟩
        · exact .inl h
        · exact .inr ⟨t', ht', h⟩

/-- **The union does not depend on the order derivations are found in.** -/
theorem listTags_perm (W : World V Tag) {ts ts' : List (Deriv V)} (hp : ts.Perm ts') :
    listTags W ts = listTags W ts' := by
  funext tag
  apply propext
  rw [listTags_iff, listTags_iff]
  exact ⟨fun ⟨t, ht, h⟩ => ⟨t, hp.mem_iff.mp ht, h⟩, fun ⟨t, ht, h⟩ => ⟨t, hp.mem_iff.mpr ht, h⟩⟩

/-! ## The derived fact's tags and visibility -/

variable {D : Type w}

/-- D11.3 + Q-IFLOW-05: a derived fact's tags are the union over ALL its derivations. -/
def DerivTags (W : World V Tag) (derivs : D → Deriv V → Prop) (d : D) : TagSet Tag :=
  fun tag => ∃ t, derivs d t ∧ dtags W t tag

/-- On a finite set of derivations, `DerivTags` is the fold. -/
theorem derivTags_eq_listTags (W : World V Tag) (derivs : D → Deriv V → Prop) (d : D)
    (ts : List (Deriv V)) (hts : ∀ t, derivs d t ↔ t ∈ ts) :
    DerivTags W derivs d = listTags W ts := by
  funext tag
  apply propext
  rw [listTags_iff]
  exact ⟨fun ⟨t, ht, h⟩ => ⟨t, (hts t).mp ht, h⟩, fun ⟨t, ht, h⟩ => ⟨t, (hts t).mpr ht, h⟩⟩

/-- A caller sees a derived fact when it has a derivation and every leaf of every derivation is
    visible to the caller under the tag-access rules. -/
def VisibleDerived (W : World V Tag) (derivs : D → Deriv V → Prop) (c : Nat) (d : D) : Prop :=
  (∃ t, derivs d t) ∧ ∀ t, derivs d t → ∀ e ∈ leaves t, Visible W c e

/-- **A caller who sees a derived fact sees every leaf of every derivation.** -/
theorem visible_derived_needs_every_leaf {W : World V Tag} {derivs : D → Deriv V → Prop} {c : Nat}
    {d : D} (h : VisibleDerived W derivs c d) {t : Deriv V} (ht : derivs d t) {e : V}
    (he : e ∈ leaves t) : Visible W c e :=
  h.2 t ht e he

/-- **No composed disclosure.**  If a derivation of `d` uses a leaf `e₁` that caller `c₂` cannot
    see and a leaf `e₂` that caller `c₁` cannot see, neither caller sees `d` — whatever each could
    read on its own. -/
theorem no_composed_disclosure {W : World V Tag} {derivs : D → Deriv V → Prop} {d : D}
    {t : Deriv V} (ht : derivs d t) {e₁ e₂ : V} (h₁ : e₁ ∈ leaves t) (h₂ : e₂ ∈ leaves t)
    {c₁ c₂ : Nat} (hc₁ : ¬ Visible W c₁ e₂) (hc₂ : ¬ Visible W c₂ e₁) :
    ¬ VisibleDerived W derivs c₁ d ∧ ¬ VisibleDerived W derivs c₂ d :=
  ⟨fun h => hc₁ (h.2 t ht e₂ h₂), fun h => hc₂ (h.2 t ht e₁ h₁)⟩

/-- **A deny on any tag in the union hides the derived fact.** -/
theorem deny_on_any_tag_hides {W : World V Tag} {derivs : D → Deriv V → Prop} {c : Nat} {d : D}
    {tag a : Tag} (ht : DerivTags W derivs d tag) (ha : Anc W.parent tag a) (hd : DeniedTag W c a) :
    ¬ VisibleDerived W derivs c d := by
  obtain ⟨t, hdt, e, he, het⟩ := ht
  intro h
  exact deny_anywhere_wins het ha hd (h.2 t hdt e he)

/-- D11.3 read conjunctively on the union: every tag is covered by a grant, and none by a deny. -/
def ConjVisible (W : World V Tag) (derivs : D → Deriv V → Prop) (c : Nat) (d : D) : Prop :=
  (∃ t, derivs d t) ∧ ∀ tag, DerivTags W derivs d tag →
    (∃ a, Anc W.parent tag a ∧ GrantedTag W c a) ∧ ∀ a, Anc W.parent tag a → ¬ DeniedTag W c a

/-- Every entity carries at least one tag (its own, or the default tag). -/
theorem etag_exists (W : World V Tag) (e : V) : ∃ t, ETag W e t := by
  classical
  by_cases hu : Untagged W e
  · exact ⟨W.defaultTag, .inr ⟨hu, rfl⟩⟩
  · simp only [Untagged, Classical.not_forall, Classical.not_not] at hu
    obtain ⟨t, ht⟩ := hu
    exact ⟨t, .inl ht⟩

/-- **The conjunctive reading of the union is sound**: it implies leaf-wise visibility. -/
theorem conjunctive_union_sound {W : World V Tag} {derivs : D → Deriv V → Prop} {c : Nat} {d : D}
    (h : ConjVisible W derivs c d) : VisibleDerived W derivs c d := by
  refine ⟨h.1, fun t ht e he => ?_⟩
  obtain ⟨tag, htag⟩ := etag_exists W e
  have hin : DerivTags W derivs d tag := ⟨t, ht, e, he, htag⟩
  obtain ⟨⟨a, ha, hg⟩, _⟩ := h.2 tag hin
  refine ⟨⟨tag, a, htag, ha, hg⟩, ?_⟩
  rintro ⟨t', a', ht', ha', hd⟩
  exact (h.2 t' ⟨t, ht, e, he, ht'⟩).2 a' ha' hd

/-- D11.1's existential rule applied to the union: some tag granted, none denied. -/
def SomeTagVisible (W : World V Tag) (derivs : D → Deriv V → Prop) (c : Nat) (d : D) : Prop :=
  (∃ tag a, DerivTags W derivs d tag ∧ Anc W.parent tag a ∧ GrantedTag W c a) ∧
    ¬ ∃ tag a, DerivTags W derivs d tag ∧ Anc W.parent tag a ∧ DeniedTag W c a

/-- "Some derivation fully visible" — the rule Q-IFLOW-05 rejected. -/
def SomeDerivVisible (W : World V Tag) (derivs : D → Deriv V → Prop) (c : Nat) (d : D) : Prop :=
  ∃ t, derivs d t ∧ ∀ e ∈ leaves t, Visible W c e

theorem visible_derived_some_deriv {W : World V Tag} {derivs : D → Deriv V → Prop} {c : Nat}
    {d : D} (h : VisibleDerived W derivs c d) : SomeDerivVisible W derivs c d :=
  let ⟨t, ht⟩ := h.1
  ⟨t, ht, h.2 t ht⟩

/-! ## The finance/engineering fixture (FMEA F1)

Tags `0` finance, `1` engineering, `2` the default tag, no hierarchy.  Entity `0` is tagged
finance, entity `1` engineering.  Caller `7` holds a grant on finance, caller `8` on engineering,
caller `9` on both; nobody is a tenant member and there are no denies.  The derived fact `()`
has one derivation, the join of the two entities. -/

def fixture : World Nat Nat where
  parent _ _ := False
  taggedAs e t := (e = 0 ∧ t = 0) ∨ (e = 1 ∧ t = 1)
  edge _ _ := False
  defaultTag := 2
  members := []
  grantTag r a := (r = 7 ∧ a = 0) ∨ (r = 8 ∧ a = 1) ∨ (r = 9 ∧ (a = 0 ∨ a = 1))
  denyTag _ _ := False
  tenantMember _ := False

theorem fixture_reach {c r : Nat} (h : FerrosaAuth.Spec.Reach fixture.members c r) : r = c := by
  cases h with
  | refl => rfl
  | step m hm _ _ => simp [fixture] at hm

theorem fixture_anc {t a : Nat} (h : Anc fixture.parent t a) : a = t := by
  cases h with
  | refl => rfl
  | step hp _ => exact hp.elim

theorem fixture_not_denied (c e : Nat) : ¬ Denied fixture c e := by
  rintro ⟨_, _, _, _, _, _, hd⟩
  exact hd

theorem fixture_visible_iff (c e : Nat) :
    Visible fixture c e ↔ ∃ t, fixture.taggedAs e t ∧ fixture.grantTag c t := by
  constructor
  · rintro ⟨⟨t, a, ht, ha, hg⟩, _⟩
    have := fixture_anc ha
    subst a
    rcases hg with ⟨r, hr, hgr⟩ | ⟨_, hm⟩
    · have := fixture_reach hr
      subst this
      rcases ht with ht | ⟨hu, rfl⟩
      · exact ⟨t, ht, hgr⟩
      · simp [fixture] at hgr
    · exact hm.elim
  · rintro ⟨t, ht, hg⟩
    exact ⟨⟨t, t, .inl ht, .refl _, .inl ⟨c, .refl _, hg⟩⟩, fixture_not_denied c e⟩

/-- The one derivation of the derived fact: finance ⋈ engineering. -/
def joinDeriv : Deriv Nat := .join 0 (.leaf 0) (.leaf 1)

def joinDerivs : Unit → Deriv Nat → Prop := fun _ t => t = joinDeriv

theorem seven_sees_finance : Visible fixture 7 0 := (fixture_visible_iff 7 0).mpr ⟨0, by simp [fixture]⟩
theorem seven_not_eng : ¬ Visible fixture 7 1 := by
  rw [fixture_visible_iff]; rintro ⟨t, ht, hg⟩; simp [fixture] at ht hg; omega
theorem eight_sees_eng : Visible fixture 8 1 := (fixture_visible_iff 8 1).mpr ⟨1, by simp [fixture]⟩
theorem eight_not_finance : ¬ Visible fixture 8 0 := by
  rw [fixture_visible_iff]; rintro ⟨t, ht, hg⟩; simp [fixture] at ht hg; omega

/-- **F1 fixture: the join is visible to neither caller alone** — though each reads one input. -/
theorem join_hidden_from_each :
    ¬ VisibleDerived fixture joinDerivs 7 () ∧ ¬ VisibleDerived fixture joinDerivs 8 () :=
  no_composed_disclosure (derivs := joinDerivs) (d := ()) (t := joinDeriv) rfl (e₁ := 0) (e₂ := 1) (by simp [joinDeriv, leaves])
    (by simp [joinDeriv, leaves]) seven_not_eng eight_not_finance

/-- Non-vacuity: a caller entitled to every input sees the join. -/
theorem join_visible_to_both : VisibleDerived fixture joinDerivs 9 () := by
  refine ⟨⟨joinDeriv, rfl⟩, ?_⟩
  rintro t rfl e he
  simp only [joinDeriv, leaves, List.mem_append, List.mem_singleton] at he
  rcases he with rfl | rfl
  · exact (fixture_visible_iff 9 0).mpr ⟨0, by simp [fixture]⟩
  · exact (fixture_visible_iff 9 1).mpr ⟨1, by simp [fixture]⟩

/-- **Finding.**  Read with D11.1's existential rule, the union `{finance, engineering}` has a
    granted tag (engineering) and no denied one, so the engineering-only caller would see the
    join — exactly the composed disclosure D11.3 exists to stop.  D11.3's union has to be read
    conjunctively (or leaf-wise); D11.1's "some granted tag" cannot be applied to it. -/
theorem union_some_tag_leaks :
    SomeTagVisible fixture joinDerivs 8 () ∧ ¬ VisibleDerived fixture joinDerivs 8 () := by
  refine ⟨⟨⟨1, 1, ⟨joinDeriv, rfl, 1, by simp [joinDeriv, leaves], .inl (by simp [fixture])⟩,
    .refl _, .inl ⟨8, .refl _, by simp [fixture]⟩⟩, ?_⟩, join_hidden_from_each.2⟩
  rintro ⟨_, _, _, _, _, _, hd⟩
  exact hd

/-- The conjunctive reading refuses it, as `conjunctive_union_sound` requires. -/
theorem conjunctive_refuses_eight : ¬ ConjVisible fixture joinDerivs 8 () := fun h =>
  join_hidden_from_each.2 (conjunctive_union_sound h)

/-- **Q-IFLOW-05 is strictly stricter than "some derivation fully visible".**  A fact derived
    once from engineering alone and once from finance alone: the engineering caller has a fully
    visible derivation, but not every derivation is visible. -/
def twoDerivs : Unit → Deriv Nat → Prop := fun _ t => t = .step 0 (.leaf 1) ∨ t = .step 1 (.leaf 0)

theorem all_derivations_strictly_stricter :
    SomeDerivVisible fixture twoDerivs 8 () ∧ ¬ VisibleDerived fixture twoDerivs 8 () := by
  refine ⟨⟨.step 0 (.leaf 1), .inl rfl, fun e he => ?_⟩, fun h => ?_⟩
  · simp only [leaves, List.mem_singleton] at he
    subst he
    exact eight_sees_eng
  · exact eight_not_finance (h.2 (.step 1 (.leaf 0)) (.inr rfl) 0 (by simp [leaves]))

/-- The union tag set of the two-derivation fact is the fold over either enumeration order. -/
example : DerivTags fixture twoDerivs () = listTags fixture [.step 1 (.leaf 0), .step 0 (.leaf 1)] :=
  derivTags_eq_listTags _ _ _ _ (fun t => by simp [twoDerivs]; exact Or.comm)

end FerrosaFormal.Memory.DerivedTags
