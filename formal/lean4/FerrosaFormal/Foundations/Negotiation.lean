/-!
# F-07 — the version-negotiation lattice

Source: `specs/formal-candidates/merged.md` foundation F-07; binding answers in
`specs/formal-candidates/answers.md`:

* **Q-VER-01** — the binding `protocol_version` must match *exactly*; the protocol
  generation and the vocabulary are negotiated *upward*.
* **Q-VER-02** — the supported set is a telemetry-gated window; theorems quantify over a
  finite supported set (here: a list of builds).
* **Q-VER-04** — with unequal vocabulary digests, only verbs both sides define with the same
  `(effect, capability)` run; everything else is refused with a typed `unsupported`.
* Ben's standing rule (auto-memory `mixed-version-must-work-during-deploy`): *negotiate up,
  never require it*.

A declared feature set is a list; negotiation is the meet (intersection).  The headline
facts are that a feature is used iff both sides declare it (`mem_meet`), that declaring more
never takes a feature away (`meet_mono_left`, "negotiate up"), and that a window whose oldest
build speaks a generation guarantees every pair of builds in it a common generation
(`window_pairs_negotiate`).
-/

namespace FerrosaFormal.Negotiation

/-! ## Declared feature sets and their meet -/

/-- The features both sides declared: the meet of two declarations. -/
def meet {α : Type} [DecidableEq α] (mine peer : List α) : List α :=
  mine.filter (fun x => decide (x ∈ peer))

/-- **A feature is used iff both sides declare it.** -/
theorem mem_meet {α : Type} [DecidableEq α] {mine peer : List α} {x : α} :
    x ∈ meet mine peer ↔ x ∈ mine ∧ x ∈ peer := by
  simp [meet]

/-- The meet is symmetric up to membership: both ends compute the same usable set. -/
theorem meet_comm {α : Type} [DecidableEq α] (a b : List α) (x : α) :
    x ∈ meet a b ↔ x ∈ meet b a := by
  simp [mem_meet, And.comm]

/-- **Negotiate up.** Declaring more on either side never removes a negotiated feature. -/
theorem meet_mono_left {α : Type} [DecidableEq α] {a a' b : List α} (h : ∀ x ∈ a, x ∈ a')
    {x : α} (hx : x ∈ meet a b) : x ∈ meet a' b := by
  rw [mem_meet] at *
  exact ⟨h x hx.1, hx.2⟩

theorem meet_mono_right {α : Type} [DecidableEq α] {a b b' : List α} (h : ∀ x ∈ b, x ∈ b')
    {x : α} (hx : x ∈ meet a b) : x ∈ meet a b' := by
  rw [mem_meet] at *
  exact ⟨hx.1, h x hx.2⟩

/-- **Never require.** A peer that declares nothing is never assumed to support anything. -/
theorem meet_nil_right {α : Type} [DecidableEq α] (a : List α) (x : α) : x ∉ meet a [] := by
  simp [mem_meet]

/-! ## Generations: the highest common one -/

/-- The largest element of a list of generations, if any. -/
def maxOf : List Nat → Option Nat
  | [] => none
  | x :: xs => some ((maxOf xs).elim x (max x))

theorem maxOf_mem : ∀ {l : List Nat} {g : Nat}, maxOf l = some g → g ∈ l
  | [], _, h => by simp [maxOf] at h
  | x :: xs, g, h => by
      simp only [maxOf, Option.some.injEq] at h
      cases hm : maxOf xs with
      | none => simp [hm] at h; simp [h]
      | some m =>
          simp [hm] at h
          rcases Nat.le_total x m with hle | hle
          · rw [Nat.max_eq_right hle] at h
            subst h
            exact List.mem_cons_of_mem _ (maxOf_mem hm)
          · rw [Nat.max_eq_left hle] at h
            subst h
            exact List.mem_cons_self

theorem le_maxOf : ∀ {l : List Nat} {x : Nat}, x ∈ l → ∃ g, maxOf l = some g ∧ x ≤ g
  | [], _, h => by simp at h
  | y :: ys, x, h => by
      cases hm : maxOf ys with
      | none =>
          refine ⟨y, by simp [maxOf, hm], ?_⟩
          rcases List.mem_cons.mp h with rfl | hx
          · exact Nat.le_refl _
          · obtain ⟨g, hg, _⟩ := le_maxOf hx
            rw [hm] at hg
            exact absurd hg (by simp)
      | some m =>
          refine ⟨max y m, by simp [maxOf, hm], ?_⟩
          rcases List.mem_cons.mp h with rfl | hx
          · exact Nat.le_max_left _ _
          · obtain ⟨g, hg, hle⟩ := le_maxOf hx
            rw [hm] at hg
            cases hg
            exact Nat.le_trans hle (Nat.le_max_right _ _)

/-- The negotiated generation: the highest one both sides support (Q-VER-01, "upward"). -/
def negotiateGen (mine peer : List Nat) : Option Nat := maxOf (meet mine peer)

theorem negotiateGen_supported {mine peer : List Nat} {g : Nat}
    (h : negotiateGen mine peer = some g) : g ∈ mine ∧ g ∈ peer :=
  mem_meet.mp (maxOf_mem h)

/-- The negotiated generation is at least every commonly supported one: it negotiates *up*. -/
theorem negotiateGen_upward {mine peer : List Nat} {x : Nat} (hm : x ∈ mine) (hp : x ∈ peer) :
    ∃ g, negotiateGen mine peer = some g ∧ x ≤ g :=
  le_maxOf (mem_meet.mpr ⟨hm, hp⟩)

/-- Upgrading a side (supporting more generations) never lowers the negotiated generation. -/
theorem negotiateGen_mono {a a' b : List Nat} (h : ∀ x ∈ a, x ∈ a') {g : Nat}
    (hg : negotiateGen a b = some g) : ∃ g', negotiateGen a' b = some g' ∧ g ≤ g' := by
  obtain ⟨ha, hb⟩ := negotiateGen_supported hg
  exact negotiateGen_upward (h g ha) hb

/-! ## Binding version and the supported window -/

/-- What a build declares at the handshake. -/
structure Build where
  /-- The binding protocol version: must match exactly (Q-VER-01). -/
  protocolVersion : Nat
  /-- Protocol generations this build speaks. -/
  generations : List Nat

/-- Two builds bind iff the binding version is equal and some generation is common. -/
def binds (a b : Build) : Prop :=
  a.protocolVersion = b.protocolVersion ∧ (negotiateGen a.generations b.generations).isSome

/-- A supported window (Q-VER-02): a finite set of builds that all share one binding version,
    and a base generation spoken by the oldest supported build and kept by every newer one. -/
structure Window where
  builds : List Build
  binding : Nat
  base : Nat
  sameBinding : ∀ b ∈ builds, b.protocolVersion = binding
  speaksBase : ∀ b ∈ builds, base ∈ b.generations

/-- **Every pair in a supported window binds, at a generation no lower than the base.** -/
theorem window_pairs_negotiate (w : Window) {a b : Build} (ha : a ∈ w.builds)
    (hb : b ∈ w.builds) :
    binds a b ∧ ∃ g, negotiateGen a.generations b.generations = some g ∧ w.base ≤ g := by
  obtain ⟨g, hg, hle⟩ := negotiateGen_upward (w.speaksBase a ha) (w.speaksBase b hb)
  exact ⟨⟨(w.sameBinding a ha).trans (w.sameBinding b hb).symm, by simp [hg]⟩, g, hg, hle⟩

/-- Exactness of the binding version: unequal binding versions never bind, whatever
    generations are shared. -/
theorem binding_is_exact {a b : Build} (h : a.protocolVersion ≠ b.protocolVersion) :
    ¬ binds a b := fun hb => h hb.1

/-! ## Vocabulary: honour the intersection (Q-VER-04) -/

/-- A registered verb: name, effect and governing capability (all abstract). -/
structure Verb where
  name : Nat
  effect : Nat
  cap : Nat
  deriving DecidableEq

inductive VerbOutcome where
  | honoured (v : Verb)
  /-- The typed refusal naming the verb. -/
  | unsupported (name : Nat)
  deriving DecidableEq

/-- A verb runs only when both sides define the same name with the same effect and
    capability; everything else is refused by name.  Never a silent wait. -/
def vocabOutcome (mine peer : List Verb) (name : Nat) : VerbOutcome :=
  match (meet mine peer).find? (fun v => v.name == name) with
  | some v => .honoured v
  | none => .unsupported name

/-- **Honoured verbs agree on both sides**: same name, same effect, same capability. -/
theorem honoured_in_both {mine peer : List Verb} {name : Nat} {v : Verb}
    (h : vocabOutcome mine peer name = .honoured v) : v ∈ mine ∧ v ∈ peer ∧ v.name = name := by
  unfold vocabOutcome at h
  split at h
  · rename_i w hw
    cases h
    have hmem := List.mem_of_find?_eq_some hw
    have hname := List.find?_some hw
    exact ⟨(mem_meet.mp hmem).1, (mem_meet.mp hmem).2, by simpa using hname⟩
  · cases h

/-- **Never silent**: every request is honoured or refused naming the verb. -/
theorem vocab_total (mine peer : List Verb) (name : Nat) :
    (∃ v, vocabOutcome mine peer name = .honoured v) ∨
      vocabOutcome mine peer name = .unsupported name := by
  unfold vocabOutcome
  split
  · exact .inl ⟨_, rfl⟩
  · exact .inr rfl

/-- A verb whose effect or capability differs between the sides is refused, even when the
    name matches (the peer defines no entry equal to ours). -/
theorem mismatched_verb_refused {mine peer : List Verb} {name : Nat}
    (h : ∀ v ∈ mine, v.name = name → v ∉ peer) :
    vocabOutcome mine peer name = .unsupported name := by
  rcases vocab_total mine peer name with ⟨v, hv⟩ | hr
  · obtain ⟨hm, hp, hn⟩ := honoured_in_both hv
    exact absurd hp (h v hm hn)
  · exact hr

/-! ## Non-vacuity -/

/-- A window of three builds (oldest speaks generation 1, newest adds 2 and 3). -/
def demoWindow : Window where
  builds := [⟨7, [1]⟩, ⟨7, [1, 2]⟩, ⟨7, [1, 2, 3]⟩]
  binding := 7
  base := 1
  sameBinding := by decide
  speaksBase := by decide

/-- The two newest negotiate generation 2 — upward, not the base. -/
example : negotiateGen [1, 2] [1, 2, 3] = some 2 := by decide

/-- A build outside the window's binding version does not bind. -/
example : ¬ binds ⟨7, [1]⟩ ⟨8, [1]⟩ := binding_is_exact (by decide)

/-- A verb defined on both sides with the same capability is honoured; one whose capability
    differs is refused by name. -/
example : vocabOutcome [⟨1, 0, 5⟩, ⟨2, 0, 5⟩] [⟨1, 0, 5⟩, ⟨2, 0, 6⟩] 1 = .honoured ⟨1, 0, 5⟩ := by
  decide
example : vocabOutcome [⟨1, 0, 5⟩, ⟨2, 0, 5⟩] [⟨1, 0, 5⟩, ⟨2, 0, 6⟩] 2 = .unsupported 2 := by
  decide

end FerrosaFormal.Negotiation
