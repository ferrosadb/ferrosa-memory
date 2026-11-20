/-!
# F-02 — Guarded k-hop reach

Source: `specs/formal-candidates/merged.md`, "Shared vocabulary / foundations", row F-02.

The rule shape this models is written twice in the suite, once per guard:

* the share floor, `specs/knowledge-tiers/decisions.md` D4 (with the seed guard the
  candidate X-15 states and `sharing.rs` generates):

      share_0(E)     :- seed(E), shareable(E).
      share_{i+1}(Y) :- share_i(X), edge(X, _, Y), shareable(Y).
      shared(E)      :- share_i(E).            for i ≤ hops

* tag access, `specs/knowledge-assist/adr-011-tag-based-subgraph-authorization.md` D11.2:

      reach(A, B) :- visible(A), edge(A, B), visible(B).
      reach(A, C) :- reach(A, B), edge(B, C), visible(C).

Both are "every vertex on the walk satisfies the guard", which is what makes a guarded-out
vertex a wall rather than a filtered row ("the path is the disclosure", D11.2).  This file
states that shape once, over an arbitrary vertex type, guard, edge relation and seed set:

* `greach_iff_path` — reach within `k` hops is exactly a walk of length ≤ `k` from a seed
  whose every vertex, seed and target included, satisfies the guard;
* `GReach.mono_hops`, `GReach.mono` — monotone in hops, in the guard, in edges and in seeds;
* `greach_congr` / `greach_ignores_invisible_node` — non-interference: changing anything
  about a vertex the guard excludes never changes reach;
* `boundedHops` — a hop count above the maximum is refused, never clamped
  (`specs/formal-candidates/answers.md` Q-IFLOW-07).

No finiteness is assumed: the statements hold for any graph, which is the point — they cover
every graph and every future tag, not the ones a test sampled.
-/
namespace FerrosaFormal.Foundations

universe u

variable {V : Type u}

/-- `GReach vis edge seed k y`: `y` is reachable from a seed within at most `k` hops, through
    vertices that all satisfy `vis`.  `base` is hop zero (`share_0`); `step` is one hop rule
    whose *target* must satisfy the guard. -/
inductive GReach (vis : V → Prop) (edge : V → V → Prop) (seed : V → Prop) : Nat → V → Prop where
  | base {k : Nat} {x : V} : seed x → vis x → GReach vis edge seed k x
  | step {k : Nat} {x y : V} :
      GReach vis edge seed k x → edge x y → vis y → GReach vis edge seed (k + 1) y

section
variable {vis : V → Prop} {edge : V → V → Prop} {seed : V → Prop}

/-- Everything reached satisfies the guard: nothing below the floor, nothing invisible, is
    ever emitted. -/
theorem GReach.vis_of {k : Nat} {x : V} (h : GReach vis edge seed k x) : vis x := by
  cases h with
  | base _ hv => exact hv
  | step _ _ hv => exact hv

/-- Monotone in the hop count. -/
theorem GReach.mono_hops {k k' : Nat} {x : V} (h : GReach vis edge seed k x) (hk : k ≤ k') :
    GReach vis edge seed k' x := by
  induction h generalizing k' with
  | base hs hv => exact .base hs hv
  | @step k _ _ _ he hv ih =>
      obtain ⟨j, rfl⟩ : ∃ j, k' = j + 1 := ⟨k' - 1, by omega⟩
      exact .step (ih (by omega)) he hv

/-- Monotone in the guard, the edges and the seeds together. -/
theorem GReach.mono {vis' : V → Prop} {edge' : V → V → Prop} {seed' : V → Prop}
    (hv : ∀ v, vis v → vis' v) (he : ∀ a b, edge a b → edge' a b) (hs : ∀ v, seed v → seed' v)
    {k : Nat} {x : V} (h : GReach vis edge seed k x) : GReach vis' edge' seed' k x := by
  induction h with
  | base h1 h2 => exact .base (hs _ h1) (hv _ h2)
  | step _ h1 h2 ih => exact .step ih (he _ _ h1) (hv _ h2)

end

/-! ## Path characterisation -/

/-- A walk `f 0, f 1, …, f n` of `n` hops from a seed, every vertex of which satisfies the
    guard. -/
structure GPath (vis : V → Prop) (edge : V → V → Prop) (seed : V → Prop) (n : Nat)
    (f : Nat → V) : Prop where
  seed0 : seed (f 0)
  edges : ∀ i, i < n → edge (f i) (f (i + 1))
  guarded : ∀ i, i ≤ n → vis (f i)

section
variable {vis : V → Prop} {edge : V → V → Prop} {seed : V → Prop}

private theorem GPath.prefix_reach {n : Nat} {f : Nat → V} (hp : GPath vis edge seed n f) :
    ∀ m, m ≤ n → GReach vis edge seed m (f m) := by
  intro m
  induction m with
  | zero => intro _; exact .base hp.seed0 (hp.guarded 0 (Nat.zero_le _))
  | succ m ih =>
      intro hm
      exact .step (ih (by omega)) (hp.edges m (by omega)) (hp.guarded (m + 1) hm)

/-- **Path characterisation.**  `y` is reached within `k` hops iff some guarded walk of at most
    `k` hops leads from a seed to `y`. -/
theorem greach_iff_path {k : Nat} {y : V} :
    GReach vis edge seed k y ↔
      ∃ n f, n ≤ k ∧ f n = y ∧ GPath vis edge seed n f := by
  constructor
  · intro h
    induction h with
    | @base k x hs hv =>
        exact ⟨0, fun _ => x, Nat.zero_le _, rfl,
          ⟨hs, fun _ hi => absurd hi (Nat.not_lt_zero _), fun _ _ => hv⟩⟩
    | @step k x y _ he hv ih =>
        obtain ⟨n, f, hn, hfx, hp⟩ := ih
        refine ⟨n + 1, fun i => if i ≤ n then f i else y, by omega,
          by simp [show ¬ (n + 1 ≤ n) by omega], ⟨?_, ?_, ?_⟩⟩
        · simpa using hp.seed0
        · intro i hi
          by_cases hin : i < n
          · have h1 : i ≤ n := by omega
            have h2 : i + 1 ≤ n := by omega
            simpa [h1, h2] using hp.edges i hin
          · have hi' : i = n := by omega
            subst hi'
            simpa [hfx, show ¬ (i + 1 ≤ i) by omega] using he
        · intro i hi
          by_cases hin : i ≤ n
          · simpa [hin] using hp.guarded i hin
          · simpa [hin] using hv
  · rintro ⟨n, f, hn, rfl, hp⟩
    exact (hp.prefix_reach n (Nat.le_refl _)).mono_hops hn

/-- **No bridge.**  A vertex the guard excludes is on no witnessing walk — not as the target,
    not as an interior vertex, not as the seed. -/
theorem excluded_never_on_a_path {n : Nat} {f : Nat → V} (hp : GPath vis edge seed n f)
    {d : V} (hd : ¬ vis d) : ∀ i, i ≤ n → f i ≠ d := by
  intro i hi heq
  exact hd (heq ▸ hp.guarded i hi)

end

/-! ## Non-interference -/

private theorem greach_transfer {vis₁ vis₂ : V → Prop} {edge₁ edge₂ : V → V → Prop}
    {seed₁ seed₂ : V → Prop}
    (hv : ∀ v, vis₁ v → vis₂ v) (hs : ∀ v, vis₁ v → seed₁ v → seed₂ v)
    (he : ∀ a b, vis₁ a → vis₁ b → edge₁ a b → edge₂ a b)
    {k : Nat} {x : V} (h : GReach vis₁ edge₁ seed₁ k x) : GReach vis₂ edge₂ seed₂ k x := by
  induction h with
  | base h1 h2 => exact .base (hs _ h2 h1) (hv _ h2)
  | step hr h1 h2 ih => exact .step ih (he _ _ hr.vis_of h2 h1) (hv _ h2)

/-- **Non-interference.**  Two graphs that agree on the guard, on which visible vertices are
    seeds, and on the edges between visible vertices have the same reach at every depth.
    Nothing about an excluded vertex — its edges, its seed status — can be observed. -/
theorem greach_congr {vis₁ vis₂ : V → Prop} {edge₁ edge₂ : V → V → Prop} {seed₁ seed₂ : V → Prop}
    (hv : ∀ v, vis₁ v ↔ vis₂ v) (hs : ∀ v, vis₁ v → (seed₁ v ↔ seed₂ v))
    (he : ∀ a b, vis₁ a → vis₁ b → (edge₁ a b ↔ edge₂ a b)) {k : Nat} {x : V} :
    GReach vis₁ edge₁ seed₁ k x ↔ GReach vis₂ edge₂ seed₂ k x := by
  constructor
  · exact greach_transfer (fun v h => (hv v).mp h) (fun v h1 h2 => (hs v h1).mp h2)
      (fun a b ha hb h => (he a b ha hb).mp h)
  · exact greach_transfer (fun v h => (hv v).mpr h)
      (fun v h1 h2 => (hs v ((hv v).mpr h1)).mpr h2)
      (fun a b ha hb h => (he a b ((hv a).mpr ha) ((hv b).mpr hb)).mpr h)

/-- **Changing a non-visible node never changes reach** (F-02's corollary).  `edge'` and
    `seed'` may differ from `edge` and `seed` arbitrarily at `d` and nowhere else; as long as
    `d` stays excluded, reach is unchanged. -/
theorem greach_ignores_invisible_node {vis : V → Prop} {edge edge' : V → V → Prop}
    {seed seed' : V → Prop} {d : V} (hd : ¬ vis d)
    (hs : ∀ v, v ≠ d → (seed v ↔ seed' v))
    (he : ∀ a b, a ≠ d → b ≠ d → (edge a b ↔ edge' a b)) {k : Nat} {x : V} :
    GReach vis edge seed k x ↔ GReach vis edge' seed' k x :=
  greach_congr (fun _ => Iff.rfl)
    (fun v hv => hs v (fun h => hd (h ▸ hv)))
    (fun a b ha hb => he a b (fun h => hd (h ▸ ha)) (fun h => hd (h ▸ hb)))

/-! ## Hop bounds are refused, never clamped (Q-IFLOW-07) -/

/-- Why a grant was not built. -/
inductive HopRefusal where
  | tooManyHops (asked max : Nat)
  deriving DecidableEq, Repr

/-- Accept a requested hop count only if it is within `max`; never substitute a smaller one. -/
def boundedHops (max asked : Nat) : Except HopRefusal Nat :=
  if asked ≤ max then .ok asked else .error (.tooManyHops asked max)

/-- The hop count a grant is built with is the one that was asked for. -/
theorem boundedHops_never_clamps {max asked h : Nat} (hk : boundedHops max asked = .ok h) :
    h = asked ∧ asked ≤ max := by
  unfold boundedHops at hk
  split at hk
  · cases hk; exact ⟨rfl, by assumption⟩
  · cases hk

/-- A request above the maximum is refused, naming what was asked. -/
theorem boundedHops_refuses {max asked : Nat} (hk : max < asked) :
    boundedHops max asked = .error (.tooManyHops asked max) := by
  unfold boundedHops
  simp [Nat.not_le.mpr hk]

/-! ## Non-vacuity -/

/-- A three-vertex line `0 → 1 → 2` with `1` excluded. -/
private def lineEdge (a b : Nat) : Prop := b = a + 1
private def notOne (v : Nat) : Prop := v ≠ 1

/-- The hypotheses hold: from seed `0`, vertex `0` itself is reached. -/
example : GReach notOne lineEdge (· = 0) 2 0 := .base rfl (by simp [notOne])

/-- The guard bites: `2` is two hops from the seed, but only through the excluded `1`, so it is
    not reached at any depth, although without the guard it is. -/
example : ¬ GReach notOne lineEdge (· = 0) 5 2 := by
  intro h
  obtain ⟨n, f, _, hf, hp⟩ := greach_iff_path.mp h
  have hval : ∀ i, i ≤ n → f i = i := by
    intro i
    induction i with
    | zero => intro _; exact hp.seed0
    | succ i ih =>
        intro hi
        have he : f (i + 1) = f i + 1 := hp.edges i (by omega)
        rw [he, ih (by omega)]
  have hn : 2 ≤ n := by
    have := hval n (Nat.le_refl _); omega
  exact hp.guarded 1 (by omega) (hval 1 (by omega))

example : GReach (fun _ => True) lineEdge (· = 0) 2 2 :=
  .step (.step (.base rfl trivial) rfl trivial) rfl trivial

/-- A refused hop count, and an accepted one. -/
example : boundedHops 3 5 = .error (.tooManyHops 5 3) := rfl
example : boundedHops 3 2 = .ok 2 := rfl

end FerrosaFormal.Foundations
