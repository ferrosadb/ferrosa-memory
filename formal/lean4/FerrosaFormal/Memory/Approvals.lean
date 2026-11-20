import FerrosaFoundations.ApprovalLedger

/-!
# X-14 — The approval ledger, memory instance

F-09 (`FerrosaFoundations.ApprovalLedger`) and the workspace policy
(`FerrosaFoundations.WorkspacePolicy`) are imported, not restated.  This file instantiates them
for the expert-system plane of `ferrosa-memory`.

Sources:

* `specs/expert-system-knowledge-plane.md` §4 (`ApprovalStore`, authorization modes) and the
  threat model (ES-S1, ES-R1, ES-E1, ES-T2);
* suite `specs/mcp-model-plane/command-surface.md`, §The four authority tiers (an agent proposes,
  a different principal decides) and §Where an agent's authority is deliberately absent;
* `specs/formal-candidates/answers.md` (binding): Q-LIFE-01..03 (only a person approves, rejects
  or sends back), Q-LIFE-06/07 and F-1 (two-person mode is a policy; humans only), Q-LIFE-08
  (claims are pinned to a version or content hash like rules; aliases need a human), Q-CONTRA-06
  (single-member tenant), F-8 and round 18 (the workspace policy).

What is modelled:

* **Artifacts.**  Rules, claims, aliases and skills are artifacts of one ledger.  An artifact id
  is `artifactId kind ref`, injective (`artifactId_injective`), so kinds never share a ledger
  key.  Every approval names a version: an exact rule version, or a claim's content hash
  (Q-LIFE-08).  There is no unpinned approval.
* **The MCP tool path is an agent path.**  Every MCP call carries an agent context
  (`mcpCtx`); the human channel is the control channel.  By F-09's single writer, the MCP path
  can only propose.
* **Mode selection.**  `enhanced_security_mode` selects the mode for the knowledge-promotion
  class of the workspace policy: enhanced forces `strict` with the submitter not counting
  (ES §4: two approvals besides the submitter); default leaves the workspace policy as is.
* **Resolution and install (GAP-09, GAP-10).**  No answer row settles how the environment
  variable and the config file combine.  The model takes the fail-loud principle as the
  decided rule: the resolved mode is never weaker than any source that names it, an
  unparseable value refuses startup, and reading the mode before it is installed refuses.
  `NeverWeakens`, `RefusesGarbage` and `FailsClosed` state these.  The code as fixed on
  `fix/newuser-approvals-mode` (`fixedResolve`, `fixedInstall`, `fixedSettings`, `fixedGate`)
  satisfies each one, and agrees with `resolve` (`fixed_resolve_agrees`).  The code before
  the fix (`prefixResolve`, `prefixSettings`) is kept as the counterexample it was.
-/

namespace FerrosaFormal.Memory.Approvals

open FerrosaFoundations.WorkspacePolicy
open FerrosaFoundations.ApprovalLedger

/-! ## Artifacts and pinning -/

/-- The governed artifact kinds (command-surface, "Governed artifact kinds"). -/
inductive Kind where
  | rule | claim | alias | skill
  deriving DecidableEq, Repr

def Kind.code : Kind → Nat
  | .rule => 0
  | .claim => 1
  | .alias => 2
  | .skill => 3

/-- The ledger key of an artifact: kind and reference, injectively. -/
def artifactId (k : Kind) (ref : Nat) : Nat := 4 * ref + k.code

theorem artifactId_injective {k k' : Kind} {r r' : Nat} (h : artifactId k r = artifactId k' r') :
    k = k' ∧ r = r' := by
  cases k <;> cases k' <;> simp only [artifactId, Kind.code] at h <;>
    first | exact ⟨rfl, by omega⟩ | (exfalso; omega)

/-- **Pinned**: entries for any other artifact or version never change whether `(a, v)` is
    authorized, however many there are (Q-LIFE-08). -/
theorem approvals_of_other_versions_irrelevant (L : Ledger) (a v : Nat) (m : Mode) :
    ∀ es : List Entry, (∀ e ∈ es, e.artifact ≠ a ∨ e.version ≠ v) →
      authorized (L ++ es) a v m = authorized L a v m
  | [], _ => by simp
  | e :: es, h => by
    have h1 := other_version_irrelevant L e m (h e (by simp))
    have h2 := approvals_of_other_versions_irrelevant (L ++ [e]) a v m es
      (fun x hx => h x (by simp [hx]))
    rw [show L ++ e :: es = (L ++ [e]) ++ es by simp, h2, h1]

/-- **A claim edit voids its approvals** (Q-LIFE-08, GAP-07): a claim's version is the hash of
    its content, so approvals recorded for the old content never authorize the new. -/
theorem claim_edit_voids_approvals {Content : Type} (hash : Content → Nat) (L : Ledger)
    (ref : Nat) (c c' : Content) (m : Mode) (hne : hash c ≠ hash c') (es : List Entry)
    (hes : ∀ e ∈ es, e.version = hash c) :
    authorized (L ++ es) (artifactId .claim ref) (hash c') m =
      authorized L (artifactId .claim ref) (hash c') m :=
  approvals_of_other_versions_irrelevant L _ _ m es
    (fun e he => .inr (by rw [hes e he]; exact hne))

/-! ## The MCP tool path -/

/-- The context every MCP call carries: an agent, whatever person or device it acts for. -/
def mcpCtx (person device : Nat) : AuthCtx := ⟨person, device, .agent⟩

/-- `manage_rules` / `manage_claims` / `manage_aliases` / `manage_approvals` over MCP: the
    ledger write goes through F-09's single writer with the agent context. -/
def mcpRecord (L : Ledger) (person device : Nat) (k : Kind) (ref v : Nat) (c : Cmd) :
    Option Ledger :=
  append L (mcpCtx person device) (artifactId k ref) v c

/-- **No MCP path appends an approval**, for every kind, aliases included (Q-LIFE-08, ES-T2). -/
theorem mcp_never_approves (L : Ledger) (p d : Nat) (k : Kind) (ref v : Nat) :
    mcpRecord L p d k ref v .approve = none :=
  agent_cannot_decide L _ _ v .approve rfl (by decide)

/-- **No MCP path appends a rejection** (Q-LIFE-01..03: only a person rejects). -/
theorem mcp_never_rejects (L : Ledger) (p d : Nat) (k : Kind) (ref v : Nat) :
    mcpRecord L p d k ref v .reject = none :=
  agent_cannot_decide L _ _ v .reject rfl (by decide)

/-- Ledgers written by the MCP path alone. -/
inductive McpReach : Ledger → Prop
  | nil : McpReach []
  | app {L L' : Ledger} {p d : Nat} {k : Kind} {ref v : Nat} {c : Cmd} :
      McpReach L → mcpRecord L p d k ref v c = some L' → McpReach L'

/-- Every entry the MCP path wrote is an agent's proposal. -/
theorem mcpReach_entries {L : Ledger} (h : McpReach L) :
    ∀ e ∈ L, e.ctx.kind = .agent ∧ e.decision = .proposed := by
  induction h with
  | nil => intro e he; cases he
  | @app L L' p d k ref v c _ hs ih =>
    obtain ⟨e', rfl, hctx, _, _, hdec, _⟩ := append_only hs
    intro e he
    rcases List.mem_append.mp he with he | he
    · exact ih e he
    · simp only [List.mem_singleton] at he
      subst he
      have hc : c = .propose := by
        cases c with
        | propose => rfl
        | approve => rw [mcp_never_approves] at hs; cases hs
        | reject => rw [mcp_never_rejects] at hs; cases hs
      refine ⟨by rw [hctx]; rfl, by rw [hdec, hc]; rfl⟩

/-- **X-14 headline (agent half): whatever an agent does over MCP, nothing becomes active**,
    unless the workspace sets the class to `none` without needing a human (SF-06). -/
theorem mcp_ledger_never_authorizes {L : Ledger} (h : McpReach L) (a v : Nat) (m : Mode)
    (hl : m.policy.level m.cls ≠ .none ∨ m.policy.noneNeedsHuman = true) :
    authorized L a v m = false := by
  cases hA : authorized L a v m
  · rfl
  · obtain ⟨e, he, hk, _⟩ := authorized_needs_human L a v m hl hA
    simp only [relevant, List.mem_filter] at he
    have := (mcpReach_entries h e he.1).1
    rw [hk] at this
    cases this

/-- **An authorized alias names a human member** (Q-LIFE-08: aliases are gated). -/
theorem alias_approval_needs_a_person (L : Ledger) (ref v : Nat) (m : Mode)
    (hl : m.policy.level m.cls ≠ .none ∨ m.policy.noneNeedsHuman = true)
    (h : authorized L (artifactId .alias ref) v m = true) :
    ∃ e ∈ relevant L (artifactId .alias ref) v, e.ctx.kind = .human ∧
      e.ctx.person ∈ m.tenant.members :=
  authorized_needs_human L _ v m hl h

/-! ## The mode the enhanced-security configuration selects -/

/-- The workspace policy the expert-system plane runs under.  Enhanced: knowledge promotion is
    `strict`, the submitter does not count, a rejection resets (ES §4).  Default: the workspace
    policy unchanged. -/
def esPolicy (ws : Policy) (enhanced : Bool) : Policy :=
  if enhanced then
    { ws with
      level := fun c => if c = .knowledgePromotion then .strict else ws.level c
      twoPerson := ⟨false, true⟩ }
  else ws

/-- Rules, claims, aliases and skills are all knowledge-promotion acts. -/
def esMode (t : Tenant) (ws : Policy) (enhanced : Bool) : Mode :=
  ⟨t, esPolicy ws enhanced, .knowledgePromotion⟩

theorem esMode_enhanced_strict (t : Tenant) (ws : Policy) :
    (esMode t ws true).policy.level (esMode t ws true).cls = .strict := by
  simp [esMode, esPolicy]

/-- **X-14 headline (principal half), enhanced mode**: outside a single-member tenant, no single
    principal takes any artifact from proposed to active alone, under every workspace policy and
    whatever commands that principal ran from however many devices. -/
theorem enhanced_single_principal_cannot_activate (L : Ledger) (k : Kind) (ref v : Nat)
    (t : Tenant) (ws : Policy) (p : Nat) (hs : t.solo = false)
    (h : ∀ e ∈ relevant L (artifactId k ref) v, e.ctx.person = p) :
    authorized L (artifactId k ref) v (esMode t ws true) = false :=
  single_principal_cannot_activate L _ v _ p (esMode_enhanced_strict t ws) hs h

/-- **Default mode**: the same holds whenever the workspace keeps knowledge promotion `strict`
    (the F-8 default). -/
theorem default_single_principal_cannot_activate (L : Ledger) (k : Kind) (ref v : Nat)
    (t : Tenant) (ws : Policy) (p : Nat) (hs : t.solo = false)
    (hl : ws.level .knowledgePromotion = .strict)
    (h : ∀ e ∈ relevant L (artifactId k ref) v, e.ctx.person = p) :
    authorized L (artifactId k ref) v (esMode t ws false) = false :=
  single_principal_cannot_activate L _ v _ p (by simpa [esMode, esPolicy] using hl) hs h

/-- **Enhanced mode never counts the submitter**, by person or by device (ES §4). -/
theorem enhanced_excludes_submitter (t : Tenant) (ws : Policy) (es : List Entry)
    (sub x : AuthCtx) (hx : x ∈ approvers (esMode t ws true) es sub) :
    x.person ≠ sub.person ∧ x.device ≠ sub.device :=
  submitter_excluded (esMode t ws true) (by simp [esMode, esPolicy]) es sub x hx

/-! ## Resolving and installing the mode (GAP-09, GAP-10): the decided rule -/

/-- The two sources: `FERROSA_MEMORY_ENHANCED_SECURITY_MODE` and
    `security.enhanced_security_mode`. -/
structure ESConfig where
  env : Option String
  file : Option Bool

/-- The spellings a flag accepts.  Anything else is not a value. -/
def parseFlag : String → Option Bool
  | "true" | "TRUE" | "True" | "1" => some true
  | "false" | "FALSE" | "False" | "0" => some false
  | _ => none

inductive ResolveError where
  | unparseableEnv (raw : String)
  deriving DecidableEq, Repr

/-- The decided resolution (fail loud): an unparseable value refuses startup; otherwise the
    mode is the strictest any source names. -/
def resolve (c : ESConfig) : Except ResolveError Bool :=
  match c.env with
  | some raw =>
    match parseFlag raw with
    | some b => .ok (b || c.file.getD false)
    | none => .error (.unparseableEnv raw)
  | none => .ok (c.file.getD false)

/-- No source that names the strict mode is overridden by another. -/
def NeverWeakens {ε : Type} (r : ESConfig → Except ε Bool) : Prop :=
  ∀ c b, r c = .ok b →
    (c.file = some true → b = true) ∧ (∀ raw, c.env = some raw → parseFlag raw = some true → b = true)

/-- A value that is not a flag refuses rather than reading as off. -/
def RefusesGarbage {ε : Type} (r : ESConfig → Except ε Bool) : Prop :=
  ∀ c raw, c.env = some raw → parseFlag raw = none → ∀ b, r c ≠ .ok b

theorem resolve_never_weakens : NeverWeakens resolve := by
  intro ⟨env, file⟩ b h
  cases env with
  | none =>
    simp only [resolve, Except.ok.injEq] at h
    subst h
    exact ⟨fun (hf : file = some true) => by simp [hf], fun raw hr => by cases hr⟩
  | some raw =>
    cases hp : parseFlag raw with
    | none => simp [resolve, hp] at h
    | some b' =>
      simp only [resolve, hp, Except.ok.injEq] at h
      subst h
      refine ⟨fun (hf : file = some true) => by simp [hf], fun raw' hr hp' => ?_⟩
      simp only [Option.some.injEq] at hr
      subst hr
      rw [hp] at hp'
      cases hp'
      simp

theorem resolve_refuses_garbage : RefusesGarbage resolve := by
  intro c raw he hp b h
  simp [resolve, he, hp] at h

/-- Before `install` the mode is not known, and reading it refuses. -/
def FailsClosed {σ ε : Type} (f : Option σ → Except ε Bool) : Prop := ∀ b, f none ≠ .ok b

/-! ## The code as fixed (`fix/newuser-approvals-mode`, d0a1d155 and 9f85748a)

A transcription of `crates/ferrosa-memory-core/src/enhanced_security.rs` and of the mode gate in
`expert_system.rs` `record_human_approval`.  The code resolves the config key to a `bool`
before it gets here (an absent key is `false`), so the transcription takes `file.getD false`.
The refusal message shows `shown_value raw` (quoted, or only a length past 16 characters); the
model keeps `raw`, since no property here reads the message. -/

/-- `Source`: where the effective mode came from, for the startup log line. -/
inductive Source where
  | env | configFile | default | test
  deriving DecidableEq, Repr

/-- `Settings`. -/
structure Settings where
  enabled : Bool
  source : Source
  deriving DecidableEq, Repr

/-- `ModeError`: each one refuses startup, or refuses the read. -/
inductive ModeError where
  | unparseableEnv (raw : String)
  | nonUnicodeEnv
  | conflict (running asked : Bool)
  | notInstalled
  deriving DecidableEq, Repr

/-- What `std::env::var` returns. -/
inductive EnvVar where
  | notPresent
  | notUnicode
  | present (raw : String)
  deriving DecidableEq, Repr

/-- `read_env`: absent is `none`; a value that is not unicode refuses. -/
def fixedReadEnv : EnvVar → Except ModeError (Option String)
  | .notPresent => .ok none
  | .notUnicode => .error .nonUnicodeEnv
  | .present raw => .ok (some raw)

/-- `resolve_env_or_config`: the strictest source wins; garbage in the environment refuses. -/
def fixedResolve (envRaw : Option String) (configEnabled : Bool) : Except ModeError Settings :=
  match envRaw with
  | none => .ok ⟨configEnabled, if configEnabled then .configFile else .default⟩
  | some raw =>
    match parseFlag raw with
    | none => .error (.unparseableEnv raw)
    | some envEnabled =>
      .ok ⟨envEnabled || configEnabled,
        if envEnabled || !configEnabled then .env else .configFile⟩

/-- A server binary's startup: read the environment, then resolve. -/
def fixedStartup (ev : EnvVar) (configEnabled : Bool) : Except ModeError Settings :=
  fixedReadEnv ev >>= fun e => fixedResolve e configEnabled

/-- The fixed resolution seen through the decided rule's signature. -/
def fixedResolveCfg (c : ESConfig) : Except ModeError Bool :=
  (fixedResolve c.env (c.file.getD false)).map Settings.enabled

/-- **GAP-09 fixed: the code never weakens.** -/
theorem fixed_resolve_never_weakens : NeverWeakens fixedResolveCfg := by
  intro ⟨env, file⟩ b h
  cases env with
  | none =>
    simp only [fixedResolveCfg, fixedResolve, Except.map, Except.ok.injEq] at h
    subst h
    exact ⟨fun (hf : file = some true) => by simp [hf], fun raw hr => by cases hr⟩
  | some raw =>
    cases hp : parseFlag raw with
    | none => simp [fixedResolveCfg, fixedResolve, Except.map, hp] at h
    | some b' =>
      simp only [fixedResolveCfg, fixedResolve, hp, Except.map, Except.ok.injEq] at h
      subst h
      refine ⟨fun (hf : file = some true) => by simp [hf], fun raw' hr hp' => ?_⟩
      simp only [Option.some.injEq] at hr
      subst hr
      rw [hp] at hp'
      cases hp'
      simp

/-- **GAP-09 fixed: the code refuses garbage.** -/
theorem fixed_resolve_refuses_garbage : RefusesGarbage fixedResolveCfg := by
  intro c raw he hp b h
  simp [fixedResolveCfg, fixedResolve, Except.map, he, hp] at h

/-- The fixed code and the decided rule give the same mode, and refuse the same inputs. -/
theorem fixed_resolve_agrees (c : ESConfig) :
    (∀ b, fixedResolveCfg c = .ok b ↔ resolve c = .ok b) ∧
      (∀ raw, fixedResolveCfg c = .error (.unparseableEnv raw) ↔
        resolve c = .error (.unparseableEnv raw)) := by
  rcases c with ⟨env, file⟩
  cases env with
  | none => simp [fixedResolveCfg, fixedResolve, resolve, Except.map]
  | some raw =>
    cases hp : parseFlag raw <;> simp [fixedResolveCfg, fixedResolve, resolve, Except.map, hp]

/-- **A non-unicode environment value refuses startup**, whatever the config file says. -/
theorem fixed_startup_refuses_non_unicode (configEnabled : Bool) :
    fixedStartup .notUnicode configEnabled = .error .nonUnicodeEnv := rfl

/-- `install`: compare-and-swap into an empty slot.  An install that agrees with the installed
    mode keeps the slot; one that disagrees is refused and the slot is unchanged. -/
def fixedInstall : Option Settings → Settings → Except ModeError (Option Settings)
  | none, s => .ok (some s)
  | some r, s => if r.enabled = s.enabled then .ok (some r) else .error (.conflict r.enabled s.enabled)

/-- `settings`: before install the mode is unknown and the read refuses `not_installed`. -/
def fixedSettings : Option Settings → Except ModeError Settings
  | none => .error .notInstalled
  | some s => .ok s

/-- `enabled`. -/
def fixedEnabled (slot : Option Settings) : Except ModeError Bool :=
  (fixedSettings slot).map Settings.enabled

/-- **GAP-10 fixed: an uninstalled read refuses**, with `not_installed`. -/
theorem fixed_settings_fails_closed : FailsClosed fixedEnabled := by
  intro b h
  cases h

theorem fixed_uninstalled_read_is_not_installed : fixedEnabled none = .error .notInstalled := rfl

theorem fixed_settings_after_install (s : Settings) :
    (fixedInstall none s >>= fixedSettings) = .ok s := rfl

/-- **Install is set-once**: a second install never changes the running mode; a conflicting
    one is an error. -/
theorem fixed_install_never_flips (r s : Settings) :
    (r.enabled ≠ s.enabled → fixedInstall (some r) s = .error (.conflict r.enabled s.enabled)) ∧
      (r.enabled = s.enabled → fixedInstall (some r) s = .ok (some r)) := by
  refine ⟨fun h => ?_, fun h => ?_⟩ <;> simp [fixedInstall, h]

/-- `ApprovalRefused`, the two variants the mode gate produces. -/
inductive GateRefused where
  | notADecision
  | modeUnknown (e : ModeError)
  deriving DecidableEq, Repr

/-- The mode gate at the top of `record_human_approval`: a proposal is not a decision; an
    approval needs the mode (it can authorize); a rejection never authorizes and is recorded
    whatever the mode, so it reads as "not enhanced" without consulting the slot. -/
def fixedGate (slot : Option Settings) : Cmd → Except GateRefused Bool
  | .propose => .error .notADecision
  | .approve =>
    match fixedEnabled slot with
    | .ok b => .ok b
    | .error e => .error (.modeUnknown e)
  | .reject => .ok false

/-- **Before install, every approval is refused `ModeUnknown not_installed`**, and every
    rejection is still recorded. -/
theorem fixed_uninstalled_refuses_approval :
    fixedGate none .approve = .error (.modeUnknown .notInstalled) ∧
      fixedGate none .reject = .ok false := ⟨rfl, rfl⟩

/-- After install the gate reads the installed mode. -/
theorem fixed_gate_after_install (s : Settings) : fixedGate (some s) .approve = .ok s.enabled :=
  rfl

/-! ## Pre-fix counterexamples (GAP-09, GAP-10)

The code before `fix/newuser-approvals-mode`, kept only to record what the fix closed. -/

/-- Pre-fix `enhanced_security.rs:69,78`: the environment won outright, and any value other
    than a true spelling read as off. -/
def prefixResolve (c : ESConfig) : Except ResolveError Bool :=
  match c.env with
  | some raw => .ok (parseFlag raw == some true)
  | none => .ok (c.file.getD false)

/-- **Pre-fix GAP-09**: `=yes` in the environment and `true` in the config file resolved to
    single-approver mode. -/
theorem prefix_gap09_weakens : ¬ NeverWeakens prefixResolve := by
  intro h
  have := (h ⟨some "yes", some true⟩ false rfl).1 rfl
  cases this

theorem prefix_gap09_accepts_garbage : ¬ RefusesGarbage prefixResolve :=
  fun h => h ⟨some "yes", none⟩ "yes" rfl rfl false rfl

/-- Pre-fix `enhanced_security.rs:122`: `unwrap_or(DEFAULT)`. -/
def prefixSettings (p : Option Bool) : Except ModeError Bool := .ok (p.getD false)

/-- **Pre-fix GAP-10**: an uninstalled process read single-approver mode. -/
theorem prefix_gap10_defaults_silently : ¬ FailsClosed prefixSettings :=
  fun h => h false rfl

/-! ## Non-vacuity -/

def bot : AuthCtx := mcpCtx 9 90
def rid : Nat := artifactId .rule 3

def authAt (m : Mode) (steps : List (AuthCtx × Nat × Nat × Cmd)) : Option Bool :=
  (appendAll [] steps).map (fun L => authorized L rid 1 m)

example : artifactId .rule 3 ≠ artifactId .claim 3 := by decide

/-- The MCP path may propose; a proposal by an agent is in the ledger. -/
example : (mcpRecord [] 9 90 .rule 3 1 .propose).isSome = true := by decide

example : McpReach [⟨rid, 1, .proposed, bot, 0⟩] := .app (p := 9) (d := 90) (k := .rule)
  (ref := 3) (v := 1) (c := .propose) .nil rfl

/-- Enhanced mode: A submits, B approves — not enough; B and C approve — active. -/
example : authAt (esMode org defaultPolicy true) [(pA, rid, 1, .propose), (pB, rid, 1, .approve)] =
    some false := by decide
example : authAt (esMode org defaultPolicy true)
    [(pA, rid, 1, .propose), (pB, rid, 1, .approve), (pC, rid, 1, .approve)] = some true := by
  decide

/-- The principal headline's hypotheses are satisfiable: A on two devices. -/
example : ∃ L, Reach L ∧ (∀ e ∈ relevant L rid 1, e.ctx.person = 1) ∧
    authorized L rid 1 (esMode org defaultPolicy true) = false := by
  refine ⟨[⟨rid, 1, .proposed, pA, 0⟩, ⟨rid, 1, .approved, pA2, 1⟩], ?_, by decide, by decide⟩
  exact .app (ctx := pA2) (a := rid) (v := 1) (c := .approve)
    (.app (ctx := pA) (a := rid) (v := 1) (c := .propose) .nil rfl) rfl

/-- Resolution: both sources agree; the env strengthens the file; garbage refuses. -/
example : resolve ⟨some "1", some false⟩ = .ok true := rfl
example : resolve ⟨none, some true⟩ = .ok true := rfl
example : resolve ⟨some "false", some true⟩ = .ok true := rfl
example : resolve ⟨some "yes", some true⟩ = .error (.unparseableEnv "yes") := rfl
/-- The fixed code: each source, both, a disagreement, and the refusals. -/
example : fixedStartup .notPresent false = .ok ⟨false, .default⟩ := rfl
example : fixedStartup .notPresent true = .ok ⟨true, .configFile⟩ := rfl
example : fixedStartup (.present "TRUE") false = .ok ⟨true, .env⟩ := rfl
example : fixedStartup (.present "0") false = .ok ⟨false, .env⟩ := rfl
example : fixedStartup (.present "on") false = .error (.unparseableEnv "on") := rfl
example : fixedInstall (some ⟨false, .default⟩) ⟨true, .env⟩ = .error (.conflict false true) := rfl

/-! ## Spec findings -/

/-- **GAP-09 end to end**: config `true` plus env `yes` ran single-approver mode in the pre-fix
    code, where A submits and B's one approval activates a rule; the fixed code refuses to
    start, and the mode the config asked for keeps the rule inactive. -/
theorem gap09_end_to_end :
    prefixResolve ⟨some "yes", some true⟩ = .ok false ∧
      fixedStartup (.present "yes") true = .error (.unparseableEnv "yes") ∧
      fixedStartup (.present "false") true = .ok ⟨true, .configFile⟩ ∧
      authAt (esMode org defaultPolicy false) [(pA, rid, 1, .propose), (pB, rid, 1, .approve)] =
        some true ∧
      authAt (esMode org defaultPolicy true) [(pA, rid, 1, .propose), (pB, rid, 1, .approve)] =
        some false :=
  ⟨rfl, rfl, rfl, by decide, by decide⟩

/-- **Finding (ES §4 "single-approver" vs the F-1 floor)**: every MCP proposal comes from an
    agent context, which never counts, so in the default mode an MCP-proposed rule needs TWO
    human approvals, not one.  ES §4's "one approval from a device other than the submitter"
    holds only for a human submitter. -/
theorem finding_agent_proposal_needs_two_humans :
    authAt (esMode org defaultPolicy false) [(bot, rid, 1, .propose), (pB, rid, 1, .approve)] =
        some false ∧
      authAt (esMode org defaultPolicy false)
        [(bot, rid, 1, .propose), (pB, rid, 1, .approve), (pC, rid, 1, .approve)] = some true ∧
      authAt (esMode org defaultPolicy false) [(pA, rid, 1, .propose), (pB, rid, 1, .approve)] =
        some true := by
  decide

end FerrosaFormal.Memory.Approvals
