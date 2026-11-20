/-!
# F-12 — symbolic signatures, hashes and canonical encodings (minimal)

Source: `specs/formal-candidates/merged.md` foundation F-12; D29 §2
(`specs/trust/d29-device-signed-memory-plane.md`); answers Q-TRUST-08 / Q-TRUST-09
(`specs/formal-candidates/answers.md`, round 7): *length-prefix every canonical field, so
the encoding is injective by construction*.

Cryptography is symbolic.  Unforgeability and collision resistance are **hypotheses**
(`Unforgeable`, `CollisionFree`) that a theorem takes as premises; nothing here is an axiom.

* `lpFields_injective` — a length-prefixed field list is injective for *any* self-delimiting
  length code (`LenCode`), so one signature authenticates exactly one field list.
* `colon_join_not_injective` — the v1/v2 `:`-joined form is not, as soon as a field may
  contain `:` (RFC 3986 allows it in a path and a query).  This is why Q-TRUST-08 is needed.
* `canonV2_injective` — X-04's first half: the length-prefixed D29 v2 canonical request
  determines method, audience, path, body hash, timestamp, nonce and fingerprint exactly,
  and the query up to permutation, given that the query canonicaliser identifies exactly
  the permutations of a parameter list (a stated premise, `QueryCanon`).
-/

namespace FerrosaFormal.Crypto

/-- Bytes over an abstract alphabet. -/
abbrev Bytes := List Nat

def Injective {α β : Type} (f : α → β) : Prop := ∀ a b, f a = f b → a = b

/-! ## Signatures and hashes -/

/-- A signature scheme, symbolically: only `verify` is observable. -/
structure SigScheme (Key Sig : Type) where
  verify : Key → Bytes → Sig → Bool

/-- **Unforgeability (a hypothesis).** A signature verifies under `k` only for bytes the
    holder of `k` signed.  `signed k m` is that holder's signing log. -/
def Unforgeable {Key Sig : Type} (S : SigScheme Key Sig) (signed : Key → Bytes → Prop) : Prop :=
  ∀ k m s, S.verify k m s = true → signed k m

/-- **Collision resistance (a hypothesis),** stated symbolically as injectivity. -/
def CollisionFree {D : Type} (h : Bytes → D) : Prop := Injective h

/-- The ideal scheme: a signature is the pair (key, message) and verifies only on it.
    It is unforgeable with respect to "someone produced this pair", and is used to build
    concrete witnesses and counterexamples. -/
def ideal : SigScheme Nat (Nat × Bytes) where
  verify k m s := decide (s = (k, m))

theorem ideal_unforgeable : Unforgeable ideal (fun k m => ∃ s, s = (k, m)) :=
  fun k m _ _ => ⟨(k, m), rfl⟩

theorem ideal_verify_iff {k : Nat} {m : Bytes} {s : Nat × Bytes} :
    ideal.verify k m s = true ↔ s = (k, m) := by
  simp [ideal]

/-! ## Length-prefixed fields -/

/-- A self-delimiting length code: varint, fixed width, or one abstract symbol. -/
structure LenCode where
  enc : Nat → Bytes
  dec : Bytes → Option (Nat × Bytes)
  dec_enc : ∀ n rest, dec (enc n ++ rest) = some (n, rest)
  enc_ne_nil : ∀ n, enc n ≠ []

def lpField (L : LenCode) (f : Bytes) : Bytes := L.enc f.length ++ f

def lpFields (L : LenCode) : List Bytes → Bytes
  | [] => []
  | f :: fs => lpField L f ++ lpFields L fs

/-- **Length-prefixing makes the field list injective** (Q-TRUST-08). -/
theorem lpFields_injective (L : LenCode) : Injective (lpFields L) := by
  intro a
  induction a with
  | nil =>
      intro b h
      cases b with
      | nil => rfl
      | cons g gs =>
          simp only [lpFields, lpField] at h
          have := L.enc_ne_nil g.length
          cases hx : L.enc g.length with
          | nil => exact absurd hx this
          | cons _ _ => simp [hx] at h
  | cons f fs ih =>
      intro b h
      cases b with
      | nil =>
          simp only [lpFields, lpField] at h
          have := L.enc_ne_nil f.length
          cases hx : L.enc f.length with
          | nil => exact absurd hx this
          | cons _ _ => simp [hx] at h
      | cons g gs =>
          simp only [lpFields, lpField, List.append_assoc] at h
          have hd := congrArg L.dec h
          rw [L.dec_enc, L.dec_enc] at hd
          simp only [Option.some.injEq, Prod.mk.injEq] at hd
          obtain ⟨hlen, hrest⟩ := hd
          obtain ⟨hfg, htl⟩ := List.append_inj hrest hlen
          rw [hfg, ih gs htl]

/-- One abstract symbol per length: the simplest instance. -/
def symbolLen : LenCode where
  enc n := [n]
  dec
    | [] => none
    | n :: rest => some (n, rest)
  dec_enc _ _ := rfl
  enc_ne_nil _ := by simp

/-! ## The `:`-joined form is not injective -/

def colon : Nat := 58

/-- `a:b:c`, the v1 and draft-v2 canonical form. -/
def colonJoin (fs : List Bytes) : Bytes := List.intercalate [colon] fs

/-- **Counterexample.** `path = "/a:b", query = "c"` and `path = "/a", query = "b:c"`
    encode identically; a signature over one authenticates the other. -/
theorem colon_join_not_injective : ¬ Injective colonJoin := by
  intro h
  have := h [[47, 97, colon, 98], [99]] [[47, 97], [98, colon, 99]] (by decide)
  simp at this

/-! ## X-04 (first half): the D29 v2 canonical request -/

/-- The signed request (D29 §2). Every field is bytes; the query is a parameter list. -/
structure Request where
  method : Bytes
  audience : Bytes
  path : Bytes
  query : List (Bytes × Bytes)
  bodyHash : Bytes
  ts : Bytes
  nonce : Bytes
  fingerprint : Bytes

/-- The premise on the query canonicaliser: equal output iff the parameter lists are
    permutations of each other (sorted by key then value, percent-encoded).  Only the
    "only if" half is needed for injectivity. -/
def QueryCanon (cq : List (Bytes × Bytes) → Bytes) : Prop :=
  ∀ q₁ q₂, cq q₁ = cq q₂ → q₁.Perm q₂

/-- The domain-separation tag `maas-device-request:v2`, abstract. -/
def v2Tag : Bytes := [2]

/-- D29 v2 with every field length-prefixed (Q-TRUST-08). -/
def canonV2 (L : LenCode) (cq : List (Bytes × Bytes) → Bytes) (r : Request) : Bytes :=
  lpFields L [v2Tag, r.method, r.audience, r.path, cq r.query, r.bodyHash, r.ts, r.nonce,
    r.fingerprint]

/-- Two requests are the same request: equal fields, query up to permutation. -/
def SameRequest (a b : Request) : Prop :=
  a.method = b.method ∧ a.audience = b.audience ∧ a.path = b.path ∧ a.query.Perm b.query ∧
    a.bodyHash = b.bodyHash ∧ a.ts = b.ts ∧ a.nonce = b.nonce ∧ a.fingerprint = b.fingerprint

/-- **The D29 v2 canonical encoding is injective** on (method, audience, path, query multiset,
    body hash, ts, nonce, fingerprint): one signature authenticates exactly one request. -/
theorem canonV2_injective (L : LenCode) {cq : List (Bytes × Bytes) → Bytes} (hq : QueryCanon cq)
    {a b : Request} (h : canonV2 L cq a = canonV2 L cq b) : SameRequest a b := by
  have := lpFields_injective L _ _ h
  simp only [List.cons.injEq] at this
  obtain ⟨_, h1, h2, h3, h4, h5, h6, h7, h8, _⟩ := this
  exact ⟨h1, h2, h3, hq _ _ h4, h5, h6, h7, h8⟩

/-- A request for audience `A` and one for `B ≠ A` never share a canonical form, so a
    signature for one server is never accepted by another (X-04, audience binding). -/
theorem canonV2_binds_audience (L : LenCode) {cq : List (Bytes × Bytes) → Bytes}
    (hq : QueryCanon cq) {a b : Request} (hab : a.audience ≠ b.audience) :
    canonV2 L cq a ≠ canonV2 L cq b :=
  fun h => hab (canonV2_injective L hq h).2.1

/-! ## Non-vacuity -/

/-- Under length prefixes the colliding pair above is told apart. -/
example : lpFields symbolLen [[47, 97, colon, 98], [99]] ≠
    lpFields symbolLen [[47, 97], [98, colon, 99]] := by decide

def flatPairs : List (Bytes × Bytes) → List Bytes
  | [] => []
  | p :: ps => p.1 :: p.2 :: flatPairs ps

theorem flatPairs_injective : Injective flatPairs := by
  intro a
  induction a with
  | nil => intro b h; cases b with
    | nil => rfl
    | cons _ _ => simp [flatPairs] at h
  | cons p ps ih => intro b h; cases b with
    | nil => simp [flatPairs] at h
    | cons q qs =>
        simp only [flatPairs, List.cons.injEq] at h
        obtain ⟨h1, h2, h3⟩ := h
        rw [ih qs h3]
        cases p; cases q; simp_all

/-- A canonicaliser satisfying the premise exists (one that is injective outright, for
    parameter lists the client already emits in sorted order), so `canonV2_injective` is
    not vacuous. -/
theorem queryCanon_exists : QueryCanon (fun q => lpFields symbolLen (flatPairs q)) := by
  intro q₁ q₂ h
  rw [flatPairs_injective _ _ (lpFields_injective symbolLen _ _ h)]

/-- The ideal scheme accepts exactly what was signed. -/
example : ideal.verify 1 [5] (1, [5]) = true ∧ ideal.verify 1 [5, 0] (1, [5]) = false := by
  decide

end FerrosaFormal.Crypto
