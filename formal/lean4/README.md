# ferrosa-memory formal specs (Lean 4)

Spec-first Lean 4 models of the memory server and the foundations they build on. They state the decided rules,
not what the code does today; where the code diverges, that is a gap filed on
the board. Lean core only (no Mathlib), toolchain in `lean-toolchain`.

```sh
lake build
```

`lake build` fetches the suite packages `ferrosaAuthSpecs` and
`ferrosaFoundations` from `ferrosadb/ferrosa-suite` at the revisions pinned in
`lakefile.toml`. That repository is not public today, so the build needs read
access to it; without it, `lake` fails at the fetch.

Rules: no `sorry`, no `native_decide`, no new axioms (only `propext`,
`Classical.choice`, `Quot.sound`). Every headline theorem has non-vacuity
examples.

Decisions, the candidate catalogue and the gap list are suite-level and live
in `ferrosa-suite/specs/formal-candidates/` (`answers.md` is binding).
Suite-level formalisation (the RBAC model, cross-repo properties) stays in
`ferrosa-suite/specs/`.

## Memory

Modules: `FerrosaFormal/Foundations/GuardedReach.lean` (F-02),
`FerrosaFormal/Foundations/Datalog.lean` (F-03 / MEM-08),
`FerrosaFormal/Memory/{TruncationRefuses,ShareFloor,TagAccess,RetentionSweep,DerivedTags,Kleene}.lean`,
`FerrosaFormal/Memory/{Approvals,Lifecycle,EffectiveRules}.lean` and
`FerrosaFormal/Memory/{Forget,ForgetConsent,Retention,LearnerIngest}.lean` (third wave, on the
suite foundations package `ferrosaFoundations`: F-04 `SingleUse`, F-05 `Crash` with X-08
`AtomicPublish`, F-09 `ApprovalLedger`, F-10 `Noninterference` and `WorkspacePolicy`, imported
by pinned rev, not restated), area root `FerrosaFormal/Memory.lean`.

The third wave imports the suite foundations package `ferrosaFoundations`
(`ferrosa-suite/specs/lean4-foundations`, pinned in `lakefile.toml`): F-04
`SingleUse` (conditional writes, one-time tokens) and F-05 `Crash` with X-08
`AtomicPublish` (the POSIX crash model and write-fsync-rename-fsyncdir).

### F-02 guarded k-hop reach (`FerrosaFormal.Foundations`)

| Theorem | Decision | Claim |
|---|---|---|
| `greach_iff_path` | KT D4, ADR-011 D11.2 | Reach within k hops ⇔ a walk of ≤ k hops from a seed whose every vertex (seed, interior, target) passes the guard |
| `GReach.mono_hops`, `GReach.mono` | — | Monotone in hops, guard, edges, seeds |
| `excluded_never_on_a_path` | D11.2 | A guarded-out vertex is on no witnessing walk |
| `greach_congr`, `greach_ignores_invisible_node` | Q-IFLOW-06 | Changing anything about a non-visible vertex never changes reach |
| `boundedHops_never_clamps`, `boundedHops_refuses` | Q-IFLOW-07 | A hop count above the maximum is refused, never clamped |

### F-03 / MEM-08 stratified-negation perfect model (`FerrosaFormal.Foundations.Datalog`)

A finite Datalog core: predicates and constants are finite (`Enum`), so the Herbrand base is.
Body literals are positive, negated, or aggregate; an aggregate reads a whole relation through
an arbitrary function, so it is non-monotone and stratified like negation. `load` decides
safety and stratification; `evalOp` runs each stratum as one naive round and then semi-naive
rounds, from one shared round budget, returning `settled` or `truncated`.

| Theorem | Decision | Claim |
|---|---|---|
| `safe_iff`, `run_rejects_unsafe` | negation spec §2 | Safety is range restriction plus safe negation (every negated or grouped variable is bound by a positive literal; every head variable is bound). An unsafe program is rejected at load, naming a rule and its unbound variables |
| `stratifiable_iff` | §5, Implementation Notes | A stratification exists iff there is no recursion through negation or aggregation. The witness counts the predicates below `p` through a settling edge |
| `findStrat_none_iff`, `load_ok_iff`, `run_rejects_unstratifiable` | §5, t_c16aac9a | The loader accepts exactly the safe, stratifiable programs. Recursion through negation or aggregation is a typed error, never an empty answer |
| `semi_naive_step`, `seminaive_complete` | soundness argument | Under the semi-naive invariant, a semi-naive round adds exactly what a naive round adds |
| `evalOp_refines` | X-12 | **X-12 connection:** on the compiled strata, the operational evaluator returns the same facts, remaining budget and completeness as `Truncation.evaluate`, so every X-12 theorem applies to it |
| `run_settled_is_perfect`, `evalOp_settled_is_perfect` | D11.6, Q-CONTRA-02 | A `settled` result is the perfect model: each stratum's least fixpoint over the strata below it |
| `run_truncated_is_sound`, `evalOp_sound` | Q-DLOG-01 | Any result, including a `truncated` one, is a subset of the perfect model |
| `run_settles`, `evalOp_settles` | finiteness, P-1 | A budget of `nStrata · (\|head instances\| + 1)` settles every safe, stratifiable program. Each non-settling round derives a new head instance from a finite list |
| `perfect_is_model` | soundness argument | The perfect model satisfies every rule, with negation and aggregation read against the final model. The relation each negated literal read was already settled |
| `settled_is_the_semantics` | Q-DLOG-04 | MEM-08 over a semantics parameter: a settled result is the model of every semantics that agrees with the perfect model on the programs the loader accepts (WFS does) |
| `unsafe_rule_ranges_over_the_universe` | §2 | Why safety matters: evaluated anyway, `visible(X) :- not denied(X)` derives `visible(2)`, though `2` occurs in no fact and no rule |

Non-vacuity examples (`Example`, checked by `decide +kernel`) evaluate D11.1's access program:
it settles, node 0 is visible and the denied node 1 is not, and a one-round budget truncates it.
The unsafe rule, `p :- not p` and `p :- count(p)` are each rejected with the expected error.

### X-11 derived-fact-tag-union (`FerrosaFormal.Memory.DerivedTags`)

| Theorem | Decision | Claim |
|---|---|---|
| `dtags_node`, `dtags_comm`, `union_comm/assoc/idem/none` | D11.3 | The tag labelling of a derivation tree is a semilattice homomorphism into (tag sets, ∪). Premise order does not matter |
| `listTags_perm`, `derivTags_eq_listTags` | Q-IFLOW-05 | The union over all derivations does not depend on the order they are found in |
| `visible_derived_needs_every_leaf` | Q-IFLOW-05 | A caller who sees a derived fact sees every leaf of every derivation, under X-10's `Visible` (reused, not restated) |
| `no_composed_disclosure`, `join_hidden_from_each` | D11.3, FMEA F1 | **Headline:** two facts readable by different callers never compose into a fact that either caller alone could not see. Fixture: finance ⋈ engineering is hidden from the finance-only caller and the engineering-only caller, and visible to a caller holding both (`join_visible_to_both`) |
| `deny_on_any_tag_hides` | D11.3, Q-IFLOW-03 | A deny covering any tag in the union hides the derived fact |
| `conjunctive_union_sound` | D11.3 | Reading the union conjunctively (every tag granted, none denied) implies leaf-wise visibility |
| `union_some_tag_leaks` | Q-CONTRA-01 | **Finding:** D11.1's existential rule ("some tag granted, none denied") applied to the union lets the engineering-only caller see finance ⋈ engineering |
| `all_derivations_strictly_stricter` | Q-IFLOW-05 | "Every derivation visible" implies "some derivation visible", but not the converse |

### MEM-10 kleene-verdict-lattice (`FerrosaFormal.Memory.Kleene`)

| Theorem | Decision | Claim |
|---|---|---|
| `kleene_closed_*`, `kleene_absorb`, `kleene_distrib`, `kleene_units`, `unknown_or_not_unknown` | null spec, design table | On `{True, False, Unknown}`, `&&`, `\|\|` and `!` are Kleene's strong tables: closed, absorptive and distributive, with units, and no excluded middle |
| `and_comm/assoc/idem`, `or_*`, `de_morgan_*`, `not_not` | Implementation Notes tables | Commutative, associative, idempotent, De Morgan and involutive on all five verdicts |
| `undefined_absorbs_and/or/not`, `error_poisons_beside_true`, `not_never_rescues` | design table ("poisons, unchanged") | `Undefined` absorbs both connectives and `!`. An error beside a true branch refuses, and `!` never turns an error or a null into a pass |
| `true_or_unknown_is_true`, `false_and_unknown_negates_to_true` | discriminating tests | `true \|\| unknown = true`, and `false && unknown` is `False`, which is observable only through `!` |
| `isNull_never_unknown`, `isNull_two_valued` | checklist 3 | `is_null` is never `Unknown`. On a defined, bound expression it is `True` or `False` |
| `cmp_null_unknown`, `null_propagates` | checklist 1–2 | A comparison to null is `Unknown`, and `null` propagates through operations instead of becoming an error |
| `filterPasses_iff`, `unknown_fails` | Implementation Notes | `filterPasses v ↔ v = True ∨ v = Unbound`, so `Unknown` does not pass |
| `loaded_filter_never_unbound`, `loaded_passes_iff_true` | Q-DLOG-05 | Under load-time rejection of unbound filter variables, no loaded filter is `Unbound`, so a filter passes iff it is `True` |
| `collapsing_unbound_breaks_not` | design table | **Finding:** an `&&` that turns `Unbound && True` into `True` makes `!X` pass and `!(X && true)` fail |

### X-12 authz-refuses-on-truncation (`FerrosaFormal.Memory.Truncation`)

| Theorem | Decision | Claim |
|---|---|---|
| `settled_is_perfect` | D11.6, Q-CONTRA-02 | A `settled` evaluation equals the stratified perfect model (strata may negate lower strata; any rule shape) |
| `truncated_refuses` | D11.6, Q-DLOG-01, Q-CONTRA-08 | Any non-`settled` result makes every decision `refuse` |
| `allow_iff`, `allow_sound` | D11.6 | A decision allows iff settled and the query holds in the perfect model, for every query |
| `truncated_is_a_sound_prefix`, `incomplete_answer_is_prefix`, `complete_answer_is_perfect` | Q-DLOG-01 | A labelled partial answer contains only perfect-model facts |
| `budget_suffices` | D11.6, `sharing.rs` budget comment | A budget of Σ(kᵢ + 1) settles; the +1 per stratum is the round that sees it settle |
| `truncated_denied_widens`, `guarded_decision_refuses` | D11.6 | Counterexample: a `denied` closure cut after one round, read by `grant ∧ ¬denied`, allows a node the perfect model denies; the guard refuses it |

The abstraction is instantiated by F-03: `Datalog.evalOp_refines` shows that the operational
Datalog evaluator is `Truncation.evaluate` on its compiled strata (`Datalog.stratumOf`). This
file is unchanged.

### X-15 share-floor-and-version-exposure (`FerrosaFormal.Memory.Share`)

| Theorem | Decision | Claim |
|---|---|---|
| `shared_only_through_the_floor`, `shared_is_at_or_above_floor` | KT D4 | Everything shared is reached through items at or above the floor; no below-floor bridge |
| `seed_below_floor_shares_nothing` | X-15, `sharing.rs` | A seed below the floor shares nothing |
| `shared_mono_hops`, `shared_antitone_floor` | D4 | Monotone in hops, antitone in floor |
| `below_floor_item_is_unobservable` | D4, Q-IFLOW-06 | Rewiring a below-floor item never changes a share |
| `share_grant_hops_exact`, `share_grant_refuses_too_many_hops` | Q-IFLOW-07 | `ShareGrant` refuses hops > MAX_HOPS |
| `resolveShare_sound`, `resolveShare_truncated` | Q-IFLOW-06 | A share is a decision: a truncated evaluation shares nothing |
| `project_monotone`, `stub_hides_the_body` | D6, Q-IFLOW-08 | Projection is monotone in trust class; Partner/Public/Archive stubs reveal no body |
| `exposed_only_approved` | D29, D33, F-5 | Only approved versions are ever exposed |
| `default_share_is_current`, `default_share_never_undoes_a_redaction` | D33, D30 | Without browse, a share is the current approved version; a later approval hides older ones |
| `browse_as_of_share_time`, `browse_follows_current` | D29 / F-5 (parameter `BrowsePolicy`) | Each browse cut-off does what its decision says |
| `browse_exposes_a_superseded_version` | D29, F-5 | **Finding:** under either browse policy, a browse share exposes a version a later approved redaction superseded |
| `recipient_never_changes_mode` | D15 | A recipient cannot downgrade a live share |
| `import_never_own_wisdom` | D9 | An import is never the importer's Wisdom |

### X-10 tag-access-default-deny-no-bridge (`FerrosaFormal.Memory.TagAccess`)

| Theorem | Decision | Claim |
|---|---|---|
| `visible_needs_a_grant`, `no_grant_sees_nothing`, `outsider_without_grants_sees_nothing` | D11.1, Q-IFLOW-01 | Default deny: visibility needs a positive grant |
| `deny_anywhere_wins` | Q-IFLOW-03, D11.5 | A deny on any ancestor of any of an entity's tags beats every grant |
| `member_sees_untagged`, `denied_default_hides_untagged` | Q-IFLOW-04 | Untagged entities carry the tenant default tag, granted to members unless denied |
| `denied_never_on_a_path`, `reachable_iff_path` | D11.2 | A denied node is never an endpoint or interior vertex of a reach path |
| `invisible_node_is_unobservable` | Q-IFLOW-06 | Changing an invisible node never changes reach |
| `grant_widens`, `grant_widens_reach`, `deny_narrows` | D11.5 | A grant only widens, a deny only narrows |
| `fresh_tag_never_widens` | D11.5 | Tagging with a tag no grant covers never widens |
| `parent_edge_without_deny_only_widens`, `new_child_under_grant_widens` | D11.5 | A `PARENT_TAG` edge widens through the closure; this is why tag creation is governed |

Grants and denies attach to roles and reach callers through `FerrosaAuth.Spec.Reach` (Q-IFLOW-02).

### MEM-25 retention-sweep-covers-every-tenant (`FerrosaFormal.Memory.Retention`)

| Theorem | Decision | Claim |
|---|---|---|
| `sweep_covers_every_registered_tenant` | Q-RET-08 | After one sweep, no registered tenant holds an expired retraction or an unfinished journal |
| `sweep_keeps_the_restore_window`, `sweep_keeps_journal_ids` | feat-forget purge policy, Q-RET-04/05 | Nothing still restorable is purged; no journal is lost |
| `exec_tenant_scoped`, `sweep_touches_only_registered` | F-4 | A unit changes only its own tenant; unregistered tenants are untouched |
| `sweep_plan_admissible`, `tenantless_cannot_touch_tenant_data` | F-4 | The sweep never runs tenantless; only the registrar does, on registry rows only |
| `sweep_runs` | Q-RET-08 | The sweep plan never refuses |
| `purged_within_one_period` | Q-RET-08 | With sweeps every P, a retraction is gone within P of expiry |
| `random_tenant_sweep_misses_everyone` | GAP-04 | A sweep under a fresh tenant id leaves every registered tenant untouched |

### X-14 approval ledger, memory instance (`FerrosaFormal.Memory.Approvals`)

F-09's ledger and the workspace policy, instantiated for the expert-system plane. Rules, claims,
aliases and skills are artifacts of one ledger; every approval names an exact version or
content hash.

| Theorem | Decision | Claim |
|---|---|---|
| `artifactId_injective` | Q-LIFE-08 | Artifact kinds never share a ledger key |
| `approvals_of_other_versions_irrelevant`, `claim_edit_voids_approvals` | Q-LIFE-08 | Approvals are pinned: an approval of one version (or content hash) never authorizes another; editing a claim's content voids its approvals |
| `mcp_never_approves`, `mcp_never_rejects` | Q-LIFE-01..03, command surface | The MCP tool path is an agent context, so it can only propose: it never appends `Approved` or `Rejected` |
| `mcp_ledger_never_authorizes` | F-1, Q-LIFE-06/07 | A ledger written only through MCP authorizes nothing (unless the level is `none` with `noneNeedsHuman` off) |
| `alias_approval_needs_a_person` | Q-LIFE-08 | Aliases are gated like rules: an authorized alias has a human tenant member among its entries |
| `esMode_enhanced_strict`, `enhanced_single_principal_cannot_activate`, `enhanced_excludes_submitter` | ES §4, F-1 | **Headline:** in enhanced mode no single principal takes an artifact from proposed to active, and the submitter's person and device never count |
| `default_single_principal_cannot_activate` | F-8, round 18 | The same in default mode whenever the workspace policy sets knowledge promotion to `strict` |
| `resolve_never_weakens`, `resolve_refuses_garbage` | fail loud (modelling choice) | The decided resolution of env and config: never weaker than any source that names the mode; an unparseable value refuses startup |
| `fixed_resolve_never_weakens`, `fixed_resolve_refuses_garbage`, `fixed_resolve_agrees`, `fixed_startup_refuses_non_unicode` | GAP-09, fixed on `fix/newuser-approvals-mode` (d0a1d155) | The fixed `resolve_env_or_config` satisfies both decided properties and gives the same mode and refusals as `resolve`: `env ∨ config`, only the eight flag spellings parse, anything else (and a non-unicode value) refuses startup |
| `fixed_settings_fails_closed`, `fixed_uninstalled_read_is_not_installed`, `fixed_settings_after_install`, `fixed_install_never_flips` | GAP-10, fixed on `fix/newuser-approvals-mode` (9f85748a) | Reading the mode before install refuses `not_installed`; install is set-once and a conflicting second install is an error |
| `fixed_uninstalled_refuses_approval`, `fixed_gate_after_install` | GAP-10 fixed | Before install every approval is refused `ModeUnknown`; a rejection is still recorded; after install the gate reads the installed mode |
| `prefix_gap09_weakens`, `prefix_gap09_accepts_garbage`, `gap09_end_to_end` | GAP-09 (pre-fix) | **Pre-fix counterexamples:** the old resolution let the env override the config and read `yes` as false, running single-approver mode where the config asked for two persons; the fixed startup refuses `yes` and keeps `env=false, config=true` enhanced |
| `prefix_gap10_defaults_silently` | GAP-10 (pre-fix) | **Pre-fix counterexample:** the old code read an uninstalled mode as the default |
| `finding_agent_proposal_needs_two_humans` | ES §4 vs F-1 | **Finding:** an MCP proposal never counts, so ES §4's "single approver" mode needs two humans for an agent-proposed rule |

### X-13 knowledge lifecycle (`FerrosaFormal.Memory.Lifecycle`)

One item's versions under an actor-checked step function. The approval step is F-09: the
approval is appended by `ApprovalLedger.append` with the actor's context, and the version
moves to `approved` only when `authorized` holds for its exact version.

| Theorem | Decision | Claim |
|---|---|---|
| `only_lifecycle_edges`, `localStep_edge`, `supersedeOne_edge` | D16, Q-LIFE-01..03, Round 27 | Every step either leaves a version's state alone or moves it along one `Edge`: D16, plus `proposed → approved` (Round 27), claim expiry (D44), `stale` (Q-CONTRA-04) and retract/restore (Q-CONTRA-31) |
| `person_approves_from_proposed`, `sendback_is_optional` | Round 27 | A person may approve a `proposed` version directly: the approval is always written to the ledger and the version is approved exactly when the ledger then authorizes it. A send-back is available but never required |
| `approved_only_by_a_person` | Q-LIFE-01 | `approved` is entered only by a person, through an approval or by restoring a version approved before its retraction |
| `approval_is_authorized` | F-09 | A version an approval made `approved` is `authorized` for that exact version in the ledger the step wrote |
| `at_most_one_approved` | D30 | **Headline:** in every reachable world at most one version is approved; approving v(n+1) supersedes v(n) in the same step |
| `only_rejection_enters_data`, `data_iff_rejected` | D34, D46 | Rejection by a person is the only way into Data (restore of a rejected version returns it there); Data is exactly the rejected versions |
| `time_demotes_to_information` | D34, D46 | Stale and expiry land in Information, never with reason `refused` |
| `knowledge_has_expiry`, `approved_wisdom_iff_no_expiry` | D27, D32 | Every Knowledge version has a finite expiry; an approved version is Wisdom iff it has none |
| `approval_resets_expiry` | D27, D44 | The version already carried an expiry as a claim; approval replaces it with the one the approver chose, never grants one from nothing |
| `wisdom_with_expiry_is_knowledge` | D32, Q-CONTRA-05 | Giving Wisdom an expiry makes it Knowledge |
| `terminal_stays`, `edge_terminal_stable` | Q-LIFE-04 | Expired, superseded and rejected never re-enter; retract and restore only wrap and unwrap them |
| `restore_undoes_retract` | Q-CONTRA-31 | Retract then restore leaves every version exactly as it was |
| `step_keeps_facts` | D2 (amended), D13 | No lifecycle step, tier promotion included, writes the fact store |
| `finding_restore_without_supersede_two_approved` | D30 × Q-CONTRA-31 | **Finding:** if supersession skips a retracted version, restoring it after a newer approval gives two approved versions |

`reachable_inv` carries the invariant (per-version tier/state agreement, at most one approved,
fresh numbering) under `Cfg.supersedeRetracted = true`.

### MEM-06 effective rule set (`FerrosaFormal.Memory.EffectiveRules`)

| Theorem | Decision | Claim |
|---|---|---|
| `evaluate` (definition), `non_preview_effective` | MEM-06 | Every entry point runs F-03's `run` on `builtins ++ authorized ++ (preview ? requestedDrafts : [])` |
| `entry_points_agree` | MEM-06 | All non-preview entry points evaluate the same program, whatever drafts they name |
| `drafts_are_preview_only` | Q-LIFE-10 | An effective rule is built in, authorized, or a draft the preview request named |
| `store_never_preview` | Q-LIFE-10 | The result cache never holds a preview |
| `noninterference`, `evaluate_cmd_ni` | MEM-06, F-10 | **Headline:** two registries that agree on their authorized rules give the same non-preview output (`NIFun`, and `NI` as a command) |
| `agent_draft_unobservable` | F-09, F-1 | An agent's proposal under a fresh id leaves the authorized term unchanged |
| `evaluate_settled_is_perfect`, `evaluate_is_sound` | F-03 | A settled result is the perfect model of the effective program; any result is sound for it |

Non-vacuity (`decide +kernel`) uses F-03's access program: a proposed draft is invisible to a
derived-fact query that names it, visible to a preview that names it, visible everywhere after
two people approve its exact version, and not activated by approvals of another version.
### MEM-01 forget-leaves-no-dangling-reference (`FerrosaFormal.Memory.Forget`)

Items are `live m`, `retracted prior restorableUntil` or `deleted`. Every row that names an item
is a `Ref` (any edge type and direction, a temporal link, a derived row) with its endpoints and
the retracted items that soft-mark it; a ref is live iff nothing marks it. Retract marks every
ref naming the item, then sets the item retracted; hard drops every ref, then deletes the item.

| Theorem | Decision | Claim |
|---|---|---|
| `retract_no_live_reference`, `hard_no_reference` | URS-FORGET-009, Q-RET-01 | After a confirmed forget no live ref names the item, and the invariant `Inv` (every non-live endpoint marks its ref; only retracted items mark) is preserved |
| `Inv.noDangling`, `Inv.no_deleted` | URS-FORGET-009 | Under `Inv`, no live ref names a non-live item and no ref names a deleted one |
| `retract_every_step`, `hard_every_step` | Q-RET-02 | No dangling live ref after EVERY step of the unit, not only at its end |
| `restore_inv` | Q-RET-01 | Restore preserves `Inv` |
| `item_first_dangles` | Q-RET-02 | **Finding (necessity):** dispositioning the item before its refs exposes a live ref to a retracted item between the two steps |
| `legacy_family_left_live_dangles` | Q-RET-01, GAP-01 | A retract that marks only typed edges leaves a live legacy-family edge naming the retracted item |

### MEM-02 forget-converges (`FerrosaFormal.Memory.Forget`, section `Journal`)

The journal path runs on F-05: the forget publishes its journal with X-08's five operations, runs
the unit against the store, then unlinks the journal and fsyncs its directory. A sweep that sees a
journal first fsyncs the directory, then rolls the unit forward and marks the journal done.

| Theorem | Decision | Claim |
|---|---|---|
| `accord_pre_or_post` | Q-RET-04 | The Accord path: one transaction, so the outcome is the pre- or the post-state (Accord atomicity is a premise) |
| `forget_converges` | Q-RET-04/05, T-FORGET-011/012 | **Headline:** a crash after any step of the forget, under any F-05 adversary, then any number of sweeps that each crash anywhere, then one completed sweep: the store is the pre- or the post-state and no journal is pending |
| `committed_rolls_forward` | Q-RET-05 | Once the journal's publication has returned (step 5), every outcome is the post-state: the journal row is the commitment point, and recovery always rolls forward |
| `sweep_idempotent`, `sweep_decodes` | Q-RET-05, GAP-02 | A second sweep changes nothing; a reachable journal always decodes, so the "undecodable" refusal branch is unreachable |
| `forget_completes` | — | Without a crash the forget ends in the post-state with no journal |
| `forget_journal_converges` | Q-RET-01/05 | The instance for a retract: the item is live and untouched, or retracted with every ref marked |
| `sweep_on_volatile_journal_diverges` | Q-RET-05 | **Finding (necessity):** a sweep that acts on a journal whose rename is not yet durable can leave a state that is neither pre nor post |
| `fixed_dispose_is_the_unit`, `fixed_recovery_rolls_forward` | Q-RET-02/04/05, Q-CONTRA-31; fixed on `fix/newuser-forget-durability` (0358338b, 91c92826) | The code as fixed: the journal records each target's prior state before the first write, and from every crash point of the retract unit recovery lands exactly on the post-state (edges and derived rows cleared, `Unavailable`, one retraction row with the journaled prior state), even where the retraction row already exists |
| `fixed_legacy_journal_never_records_unavailable` | Q-CONTRA-31 | A journal written before prior states were recorded: recovery uses the row while it still holds the prior state, and refuses (journal left pending, no row written) if the row is already `Unavailable` with no retraction row. It never records `Unavailable` |
| `fixed_roll_idempotent`, `fixed_roll_never_duplicates` | Q-RET-05 | A second recovery changes nothing; an existing retraction row is kept, never duplicated |
| `fixed_undecodable_stays_pending` | GAP-02 read side; fixed (43603919) | An undecodable journal is left `in_progress`, untouched, and reported; never read as empty |
| `prefix_recovery_records_unavailable_as_prior` | Q-CONTRA-31 (pre-fix) | **Pre-fix counterexample:** a crash between `apply_retraction`'s two writes, then recovery, recorded `Unavailable` as the prior state |
| `prefix_guarded_recovery_leaves_derived_live` | Q-RET-02 (pre-fix) | **Pre-fix counterexample:** recovery skipped a target whose retraction existed, so a crash before `invalidate_derived` left a live derived row naming the retracted item for good |
| `prefix_undecodable_marked_done` | GAP-02 (pre-fix) | **Pre-fix counterexample:** an undecodable journal was read as empty and marked completed with nothing applied |

Non-vacuity: `ex0` (a store with typed, legacy and derived refs) satisfies `Inv`; `flagHyp`
discharges `forget_converges`'s hypotheses for a two-write unit.

### MEM-03 forget-consent-and-toctou (`FerrosaFormal.Memory.ForgetConsent`)

The forget token is F-04's one-time token, bound to tenant, actor, scope hash and the candidate
list with each candidate's content hash at propose. Confirm redeems it and applies the forget in
one conditional write.

| Theorem | Decision | Claim |
|---|---|---|
| `propose_pure` | feat-forget "Propose" | Propose writes a token row and changes no item and no ref |
| `confirm_only_consented` | URS-FORGET-002/006, Q-RET-03/06 | **Headline:** every item confirm changes was selected, is named by a live token bound to this tenant, actor and scope, has the content hash recorded at propose, and is not an unacknowledged high-impact item |
| `toctou` | URS-FORGET-006, Q-RET-03 | Across arbitrary edits between propose and confirm, every item confirm changes has the same hash in both stores |
| `unacked_high_impact_skipped` | feat-forget "Guardrails" | An unacknowledged high-impact item is left alone |
| `forged_mutates_nothing`, `spent_mutates_nothing`, `wrong_principal_mutates_nothing`, `missing_token_mutates_nothing` | Q-RET-06/07, F-12 | A forged, expired, consumed, other-tenant, other-actor, other-scope or absent token changes nothing at all |
| `confirm_at_most_once` | Q-RET-07, F-04 | Of any sequence of confirms presenting one token, whatever they claim and in any order, at most one applies |
| `fixed_confirm_only_consented` | URS-FORGET-002/006, Q-RET-03/06; fixed on `fix/newuser-forget-durability` (441a77e5) | The code as fixed: every item confirm changes was selected, the token decoded (`v2.` format, HMAC, TTL), is bound to this tenant and actor, was not spent, the item's hash is the one recorded at propose, and it is not an unacknowledged high-impact item |
| `fixed_confirm_at_most_once`, `fixed_replay_refused` | Q-RET-07, F-04 | One conditional insert of the journal row keyed by the token's nonce both spends the token and commits the forget: of any sequence of confirms presenting one token at most one applies, and a replay is refused whatever happened to the store in between, a restore included |
| `fixed_refusal_mutates_nothing`, `fixed_wrong_principal_does_not_spend` | Q-RET-06 | A refused confirm changes nothing; a confirm refused for its tenant or actor does not spend the owner's token. A pre-fix token (no `v2.` prefix) is refused with re-propose |
| `prefix_stateless_token_replays` | Q-RET-07 vs feat-forget (pre-fix) | **Pre-fix counterexample and spec finding:** the stateless token (signature and TTL, no server-side state) lets a replay re-forget an item the user restored in between; the single-use token refuses it |

Behaviours of the fixed code, recorded rather than changed:
- **A confirm whose selections are all skipped still spends the token.** The journal row (with no
  targets) is inserted after screening, so a confirm that gets past the tenant, actor and
  candidate-set checks spends the token even when every selection fails the TOCTOU or
  high-impact check. The caller re-proposes. A non-vacuity example in `ForgetConsent.lean`
  shows it.
- **A restore races a confirm that is still running.** Since ad1f0e77 a restore first rolls
  forward and completes every pending journal naming the item, so a restore after a *crashed*
  forget survives recovery (`fixed_restore_while_pending_survives`). A confirm that is still
  *running* (not crashed) when the restore lands can retract the item after the restore. It
  writes a fresh retraction row as it does so, so the item stays restorable; the user's
  restore is undone, not lost silently. Not modelled: `orderedRestore` takes the pending journal
  as a snapshot, with no interleaving of a live confirm.

### MEM-04 retract-restore-and-purge-window (`FerrosaFormal.Memory.RetractRestore`, file `Retention.lean`)

| Theorem | Decision | Claim |
|---|---|---|
| `restore_retract` | Q-RET-01, Q-CONTRA-31 | **Headline:** `restore ∘ retract = id` on the whole store (item and every ref) before `restorable_until` |
| `retracted_invisible` | URS-FORGET-007 | A retracted item is in no recall result and no traversal reaches it |
| `window_boundary` | feat-forget purge policy, F-11 | Before the deadline restore works and purge leaves the item alone; from the deadline on restore refuses and purge deletes it. Never both, never neither |
| `purge_never_early` | feat-forget purge policy | Purge leaves an item whose window is open, a live item and a deleted item exactly as they are |
| `purge_deletes_expired`, `purged_within_one_period` | Q-RET-08 (with MEM-25) | Sweeping every `P`, an expired retraction is deleted by a sweep in `[restorable_until, restorable_until + P)` |
| `purge_inv` | Q-RET-02 | Purge is a hard forget and preserves MEM-01's invariant |
| `double_retract_breaks_restore` | Q-RET-01 | **Spec finding:** `restore ∘ retract = id` needs retract to refuse an item that is not live; retracting twice records `Unavailable` as the prior state |
| `edge_delete_breaks_restore` | GAP-01 | Retract that deletes typed edges cannot be undone by restore |
| `fixed_restore_after_any_crash`, `fixed_legacy_restore_after_any_crash` | Q-RET-01, Q-CONTRA-31; fixed on `fix/newuser-forget-durability` | The code as fixed: a crash at any write of the forget, recovery from its journal, then restore puts the entity row back at its prior rung with no retraction row left. Typed edges and derived rows are not restored (GAP-01 is still open), so this identity is on the entity row and its retraction rows |
| `fixed_restore_refuses_unparseable` | Q-CONTRA-31; fixed (d5cc67bf) | A restore whose recorded prior state does not parse refuses and keeps the row |
| `fixed_restore_while_pending_survives` | Q-RET-04/05; fixed (ad1f0e77) | `forget::restore` first rolls forward and completes the pending journal naming the item, then restores: for every crash point, crash → restore → recovery leaves the item at its prior rung, with no retraction row and no pending journal |
| `fixed_legacy_restore_while_pending` | Q-RET-04/05, Q-CONTRA-31 | With a journal that predates recorded prior states, at every crash point the restore either survives recovery the same way, or is refused with "retry" and changes nothing (the crash between `apply_retraction`'s two writes) |
| `fixed_restore_refused_while_unreadable_pending` | Q-RET-05 | A pending journal that cannot be read might name the item, so the restore is refused with "retry" and nothing changes |
| `prefix_restore_while_pending_is_rolled_forward` | Q-RET-04/05 (pre-fix) | **Pre-fix counterexample:** a restore ignored pending journals, so at every crash point recovery forgot the item again; before the retraction row existed the restore did nothing at all |
| `prefix_restore_defaults_unparseable` | Q-CONTRA-31 (pre-fix) | **Pre-fix counterexample:** an unreadable retraction row restored the default state and deleted the only record of the true one |

### MEM-22 learner-ingest-version-monotone (`FerrosaFormal.Memory.LearnerIngest`)

Per pack id: the last applied `(version, content)`, the visible pack, and the staged packs. An
ingest is read, stage, flip, and any scheduler may interleave any number of ingests. The flip is
F-04's conditional write: it applies iff `last_applied` still equals what the ingest read.

Round 28 makes the store the database, never files. Rows are staged under `(version, digest)` in
app-owned tables, the flip is one conditional write on an applied-pointer row, and readers read
the rows under the pointer's key. The database model (`DWorld`, `dstep`) adds row-level staging and
a recovery `clean` step; a crash is a stop after any prefix of events, since each acknowledged
write is atomic and durable.

| Theorem | Decision | Claim |
|---|---|---|
| `step_monotone`, `prefix_monotone` | MR-P2P-12, Q-SYNC-03 | **Headline:** `last_applied` never decreases, at any event of any interleaving |
| `flip_is_cas`, `at_most_one_flip_per_read` | Q-SYNC-03, F-04 | The flip applies iff `last_applied` is unchanged since the read; of the ingests that read the same value, at most one flips |
| `redelivery_noop`, `apply_twice_is_once` | MR-P2P-12 | Applying a pack twice equals applying it once |
| `older_refused` | MR-P2P-12 | An older version is refused and changes nothing |
| `equivocation_refused` | Q-SYNC-04 | The same version with other content is refused as equivocation and changes nothing |
| `visible_only_at_flip`, `visible_is_applied` | MR-P2P-11 | Nothing becomes visible except at a flip, and what is visible is the last applied version |
| `db_never_shows_a_partial_version` | Round 28, MR-P2P-11/13 | **Headline (database store):** over any interleaving of ingests and recoveries, stopped at any point, a reader sees nothing or the complete rows of exactly one version |
| `db_prefix_monotone` | Round 28, MR-P2P-12 | The applied pointer in the database never moves down, at any crash point |
| `inv_step`, `inv_runs` | Round 28 | The store invariant (rows match their key, the pointer's key is complete, an ingest's staged rows survive unless its flip can no longer apply) holds after every event, including `clean` |
| `row_by_row_flip_exposes_a_mix` | GAP-20 | **Code gap:** an apply that writes rows straight into the read table, stopped after one row, shows a mix of two versions |
| `check_then_blind_flip_regresses` | GAP-18 | **Code gap:** judged on an earlier read and written unconditionally, two concurrent ingests regress `last_applied` from 3 to 2; the CAS keeps 3 |
| `code_judge_hides_equivocation` | GAP-19 | **Code gap:** the code's version-only judgement calls a same-version, different-content pack a duplicate |
| `two_rename_flip_loses_pack` | GAP-20 | **Code gap (retired file store):** `DirPackApplyStore::flip` is two renames with no fsync; a crash can keep the `versions.json` rename and drop the pack's, so the version is recorded, the pack is absent, and a redelivery is judged a duplicate |

### Choices modelled as parameters

- `BrowsePolicy` (D29 share-time cut-off vs F-5 follows-current) for browse shares.
- `maxHops` for `ShareGrant`; the trust-class ranking in `project_monotone` (any ranking that puts Personal/Team above the stub classes).
- `tenantMember` (who receives the default tag); expiry is `restorableUntil ≤ now`.
- X-15 follows the candidate's seed guard (`share_0(E) :- seed(E), shareable(E)`); KT D4's text omits it.
- **F-03 universe.** Predicates and constants are finite types (`Enum`), and a default constant
  fills unused substitution slots. Termination is proved from that finiteness, not from a cap
  (P-1). The only budget modelled is rounds. The engine's second budget, `max_facts`, is
  another source of `truncated` and is not modelled.
- **F-03 aggregates.** An aggregate is `agg p groupBy out f`: any Boolean function of the whole
  relation `p`, the group-by values and the output values. Group-by variables must be bound by
  positive literals. Outputs bind head variables, but they do not bind negated variables.
- **F-03 safety.** This follows §2's text: every variable of a negated atom must be bound. The
  implementation note's exception for an anonymous `_` (existential under `not`) is not
  modelled. It is expressible as a projection rule plus a safe negation.
- **F-03 perfect model.** The perfect model is defined relative to the loader's
  stratification, which is the first valid candidate in a fixed enumeration, so it is a
  function of the program. That the perfect model does not depend on which stratification is
  chosen (Apt–Blair–Walker) is not proved here.
- **F-03 semantics parameter (Q-DLOG-04).** `Semantics.ExtendsPerfect` is the hypothesis that
  a semantics agrees with the perfect model on accepted programs. `perfect_semantics_extends`
  shows it is satisfiable.
- **X-11 derivations.** `derivs : D → Deriv V → Prop` is a parameter: any set of derivation
  trees, which may be infinite. A derivation's leaves are base entities, judged by X-10's
  `Visible`. Visibility of a derived fact is leaf-wise over every derivation (Q-IFLOW-05). The
  model does not settle whether D11.1 is existential or conjunctive for a base entity with
  several tags (Q-CONTRA-01, open). It reuses X-10's existential rule per leaf and shows that
  the union must not be read that way.
- **MEM-10 `Unbound` beside `Unknown`.** The spec says only that `Unbound` "passes" beside `&&`
  and `||`. The model keeps `Unbound` sticky, as `!` does, and lets `Unknown` outrank it. The
  precedence orders are `&&`: Undefined > False > Unknown > Unbound > True, and `||`:
  Undefined > True > Unknown > Unbound > False. Under Q-DLOG-05 no loaded filter is `Unbound`,
  so this choice cannot be observed in an accepted rule set.
- **MEM-10 expressions.** Values are any type, and an operation is any partial binary function
  (`none` is an error). An error outranks a null, and a null outranks unbound (`null + 1` is
  null).
- **X-14 env vs config (GAP-09).** No answer row settles how
  `FERROSA_MEMORY_ENHANCED_SECURITY_MODE` and the config file combine. The model takes
  fail-loud as the rule: the strictest source wins, an unparseable env value refuses startup
  (`true/TRUE/True/1`, `false/FALSE/False/0` parse), and reading the mode before install
  refuses (GAP-10). The fixed code is transcribed with the config key already resolved to a
  `bool` (absent is `false`); the refusal message's truncated rendering of the value is not
  modelled.
- **X-14 enhanced mode.** Enhanced forces knowledge promotion to `strict` with
  `submitterCounts = false` and `rejectionResets = true`; default leaves the workspace policy
  as is. The MCP context is an agent `AuthCtx`; the control channel is the human path.
- **X-14 claim pinning.** A claim's version is `hash content`, with `hash` a parameter;
  `claim_edit_voids_approvals` assumes the edit changes the hash.
- **X-13 one item.** Versions of one item; the ledger key is `Cfg.item`, the mode `Cfg.mode`.
  An approval that the ledger does not yet authorize is recorded and the version waits.
- **X-13 superseded tier.** A superseded version goes to Information with reason
  `superseded` (no decision names its tier; D46 forbids Data).
- **X-13 stale.** Reached from `approved` by any actor; a stale version can still expire.
- **X-13 retract and supersession (`Cfg.supersedeRetracted`).** Supersession reaches the prior
  state of a retracted approved version. The headline theorems assume it; the finding shows
  why.
- **MEM-06 registry.** An entry is an id, an exact version and its rule list; rule text and
  parsing are not modelled. Entry points are an enum; that each code path goes through the
  effective loader is a code question, not a model case.
- **MEM-01 families.** The ref family type `F` is a parameter, so every theorem holds for any set
  of edge, temporal and derived families, including ones added later. The example family type
  `Fam` lists typed, `CO_OCCURS`, `MENTIONED_IN`, `FOLDED_INTO`, `SUPERSEDES`, temporal and
  derived.
- **MEM-01 retract refuses a non-live item.** `retract` is a no-op unless the item is live. No
  decision says this; `double_retract_breaks_restore` shows `restore ∘ retract = id` needs it.
- **MEM-02 Accord.** There is no Accord model to import, so the Accord path is the premise
  `accordOutcome` (pre- or post-state). The journal path is the model.
- **MEM-02 store writes.** A store write is durable once it returns (an acknowledged Ferrosa
  write); only the journal file is subject to F-05's crash adversary. The unit must be
  `Absorbing` (redoing it from any prefix gives the post-state), which `forgetUnit_absorbing`
  proves for retract and hard.
- **MEM-02 journal record.** The record (`Rec`) carries the target, the mode, the prior state and
  the restore deadline, so the redo never re-reads the item's state.
- **MEM-02 sweep.** The sweep fsyncs the journal's directory before acting on it
  (`sweep_on_volatile_journal_diverges` shows this is needed). An undecodable journal would be
  refused and left in place; `sweep_decodes` shows the branch is unreachable.
- **MEM-03 hash and high impact.** `Params.hash` (content, tags and edges per Q-RET-03) and
  `Params.highImpact` are parameters, functions of the store when read. The HMAC check is F-04's
  `verified` bit (F-12).
- **MEM-03 selections outside the candidate set** are skipped, not a refusal of the whole
  request; either satisfies `confirm_only_consented`. The fixed code refuses the whole request
  (`fixedConfirm`, `notCandidate`) without spending the token.
- **MEM-02/03/04 fixed-code model (`CSys`, `fixedConfirm`).** One target of one journal, retract
  mode. The code's typed-edge teardown and derived-row invalidation are several deletes each;
  each collapses to one flag, so a crash inside one leaves the flag set and the redo clears it.
  The restore deadline recovery recomputes from its own `now` is not tracked. In
  `fixedConfirm` the dispositions after the journal insert are applied in the same step; a
  crash between them is MEM-02's `fixed_recovery_rolls_forward`.
- **MEM-04 boundary.** Restorable while `now < restorable_until`, purgeable once
  `restorable_until ≤ now` (F-11 convention).
- **MEM-22 version order.** `none` (never applied) is below every version. A pack's content is a
  digest; equality of digests is equality of content.
- **MEM-22 store.** The database executes each write atomically and an acknowledged write is
  durable; the model's events are those writes. An ingest flips only after staging every row of
  its pack (program order, `∀ n ∈ ids, n ∈ done`). `clean` deletes only a key that is neither the
  pointer's nor newer than it. Removing the staging condition breaks `inv_flip` (checked).

### Spec and code gaps noted

- **Spec:** a browse share can expose a pre-redaction version under both D29 and F-5 (`browse_exposes_a_superseded_version`). KT D4's "no negation" text is stale (Q-CONTRA-02), and D4 omits the seed guard.
- `ferrosa-memory-batch/src/main.rs:319-322`: decay-forget runs under `Uuid::new_v4()` (GAP-04); `:324-329` silently falls back to a random session id.
- `ferrosa-memory-core/src/sharing.rs:68`: `hops.min(MAX_HOPS)` clamps (GAP-14); `:112` takes a `max_facts` result cap (P-1).
- `ferrosa-memory-core/src/tag_access.rs:153,160-166`: grants and denies match `tag(E, T)` directly, with no ancestor closure (GAP-11), no per-role grants (Q-IFLOW-02), and no default tag for untagged entities (Q-IFLOW-04).
- **Spec (X-11):** `union_some_tag_leaks` shows that Q-CONTRA-01 cannot be resolved as "D11.1's
  existential rule, applied to the union" for derived facts. That reading discloses finance ⋈
  engineering to an engineering-only caller.
- **Spec (MEM-10):** the null spec's table leaves `Unbound` beside `&&`/`||` as "passes".
  `collapsing_unbound_breaks_not` shows that the reading which collapses it to `True` is not
  compositional under `!`. Q-DLOG-05 removes the question once the loader enforces it.
- `ferrosa-memory-core/src/datalog.rs:227-233` (read): `parse_rule` accepts a filter without
  checking that its variables are bound, and the test at `:7646-7654`
  (`an_unbound_variable_still_passes_the_filter`) asserts that `Unbound > 5` passes.
  Q-DLOG-05 says such a rule is rejected at load (MEM-10, `loaded_filter_never_unbound`).
- `datalog.rs:2477-2487` (read): `GreaterThan`/`LessThan` on a bound value that is not a float
  return `Unbound`, which passes. A type error should be `Undefined`, which poisons. Today it
  fails open.
- `datalog.rs:2529-2554` (read): `All` and `Any` treat `Unbound` as `True`, while `Not` keeps
  `Unbound` (`:2555-2559`). So `!(X > 5)` passes and `!(X > 5 && true)` does not
  (`collapsing_unbound_breaks_not`).
- `datalog.rs:201-376` and `:2564-2573` (inferred from reading, not run): `parse_rule`
  range-checks negated atoms, `:=` bindings and head expressions, but not plain head variables.
  For a rule such as `p(X, Y) :- q(X).`, `instantiate` leaves `Term::Var("Y")` in the derived
  fact, which makes it non-ground. F-03's `safe_iff` requires every head variable to be bound.
- `datalog.rs:1012-1013` vs `:1200-1201` (read): `evaluate` is documented as semi-naive, but
  `evaluate_stratum` re-evaluates every rule against all facts in every round, which is naive.
  This does not affect correctness (`semi_naive_step` shows the two agree), but it costs time
  on every round.
- `datalog.rs:1204` (read): a fact that is already present is skipped, so `DerivedFact`
  carries the provenance of the first derivation only. The union over ALL derivations
  (Q-IFLOW-05, X-11) cannot be computed from what is recorded, and this joins GAP-11
  (`tag_access.rs` has no provenance union).
- **Spec (X-14):** ES §4's default "single-approver" mode needs two humans for an MCP-proposed
  rule, because an agent submitter never counts under F-1
  (`finding_agent_proposal_needs_two_humans`). GAP-09 and GAP-10 are fixed on
  ferrosa-memory-private `fix/newuser-approvals-mode` (d0a1d155, 9f85748a); the transcribed fix
  satisfies the decided properties (`fixed_*`), and the pre-fix code stays as the
  counterexamples `prefix_gap09_*` and `prefix_gap10_defaults_silently`.
- **Spec (X-13):** D30 and Q-CONTRA-31 are consistent only if supersession reaches a retracted
  version's prior state (`finding_restore_without_supersede_two_approved`). D16 read literally
  forced a send-back before every approval; Round 27 (2026-10-30) resolved this by deciding
  that approval from `proposed` is an approved transition (`person_approves_from_proposed`).
- `crates/ferrosa-memory-core/src/expert_system.rs:149-170`, `:672-685` (read):
  `refuse_agent_approval` refuses only an agent `Approved`; the MCP path can append `Rejected`.
  Q-LIFE-01..03 says only a person rejects (`mcp_never_rejects`).
- `expert_system.rs:626-668` with `cql_storage.rs:7953-7958` (code read; behaviour inferred,
  not run): `approval_list` is newest-first, and in enhanced mode a rejection seen while no
  count is open does not reset anything. So a rejection newer than two approvals is skipped
  and the two older approvals still authorize. F-09's `newer_rejection_revokes` says it
  revokes.
- `expert_system.rs:614-669` (read) with `dispatch.rs:11091-11108` and `datalog.rs:2736-2749`
  (race inferred): the approval check never compares `reviewed_version` with the artifact's
  current version. In enhanced mode two v1 approvals authorize the v2 body after an update,
  because `Proposed` rows are skipped. In default mode v2 is authorized by the v1 approval
  between `rule_put` and the `Proposed` append, and permanently if that append fails. This
  breaks `approving_v_never_activates_v'` and MEM-06's `noninterference`.
- `crates/ferrosa-memory-core/src/knowledge.rs:153-181` (read): no `stale` state
  (Q-CONTRA-04) and no retract/restore carrying the prior state (Q-CONTRA-31).
  `:505-511`: `decide` always sets `now + 30d`, so an approver cannot choose the expiry (D27)
  or approve into Wisdom (D32), and there is no Wisdom→Knowledge edge (Q-CONTRA-05). The
  actor and edge gaps are GAP-05 and are not repeated here.
- `datalog.rs:2683-2688`, `:2690-2711` (read): built-in rules that fail to parse are dropped
  through `.ok()` / `filter_map` with no log, silently shrinking MEM-06's `builtins` term.
- **Spec (MEM-03):** `feat-forget-memory.md` makes the token stateless and HMAC-signed with no
  server-side storage. Q-RET-06/07 make it single-use, which needs server-side state.
  `prefix_stateless_token_replays` shows the stateless token re-forgets a restored item on
  replay. The code is fixed on `fix/newuser-forget-durability` (`fixed_confirm_at_most_once`).
- **Spec (MEM-02):** `feat-forget-memory.md` says the journal path "finishes or rolls back";
  Q-RET-05 decides roll-forward only, and `committed_rolls_forward` states it.
- **Spec (MEM-01/04):** retract must refuse an item that is not live
  (`double_retract_breaks_restore`), and the unit must disposition refs before the item
  (`item_first_dangles`). Neither is written in the spec.
- The next five forget items are fixed on ferrosa-memory-private `fix/newuser-forget-durability`
  (d5cc67bf, 43603919, 0358338b, 91c92826, 441a77e5); the line numbers are v0.54.1's, and each
  is kept in the model as a `prefix_*` counterexample beside the `fixed_*` theorem.
- `ferrosa-memory-core/src/entity.rs:444-465` with `forget.rs:812-841` (read): `retract_entity`
  sets `Unavailable`, then writes the retraction record in a second write. After a crash between
  them, recovery re-reads the prior state as `Unavailable`, and restore leaves the item
  unavailable (`prefix_recovery_records_unavailable_as_prior`).
- `forget.rs:812-819` (read): recovery skips any target that already has a retraction record,
  so `invalidate_derived` (`:842`) never runs after a crash between retract and invalidate.
  Derived rows stay live (`prefix_guarded_recovery_leaves_derived_live`).
- `forget.rs:769-778` (read): recovery reads `target_ids` with `unwrap_or_default`, `continue`s
  silently on an unparsable uuid, falls back to a nil session, and then marks the journal
  completed. This is the read side of GAP-02 (`prefix_undecodable_marked_done`).
- `forget.rs:168-184` (read): `entity_content_hash` covers name, description, snippet,
  properties and tags but not edges (Q-RET-03); `:171` uses `unwrap_or_default`.
- `forget.rs:706-717` (read; other call sites not searched): `invalidate_derived` clears
  confidence, temporal and `derived_cache` only. Materialised edges, warmth, PageRank and
  promoted predicates are not cleared (Q-RET-02).
- `forget.rs:23-28`, `:479` (read): the token is stateless and never consumed, so a replay within
  the TTL re-applies, including after a restore. `forget.rs:496-516` and `entity.rs:444-448`
  do not refuse an item that is already retracted, so a replay re-retracts it with prior
  `Unavailable` (`prefix_stateless_token_replays`, `double_retract_breaks_restore`). After the
  fix a replay is refused; an item whose retraction row exists keeps that row on roll-forward.
- `entity.rs:492-493` (read): `restore_entity` parses the prior state with `unwrap_or_default`,
  so a corrupt record silently restores a default state (`prefix_restore_defaults_unparseable`;
  fixed, `fixed_restore_refuses_unparseable`).
- `ferrosa-memory-sync/src/learner_ingest.rs:240-281` (read): `last_applied_version` is read,
  then `flip` (`:163`, no expected-version argument) writes unconditionally (GAP-18,
  `check_then_blind_flip_regresses`). `:245-256` treats an equal version as a no-op without
  comparing content (GAP-19, `code_judge_hides_equivocation`).
- `ferrosa-memory-sync/src/peer_cli.rs:178-216` (read): `DirPackApplyStore` never fsyncs a file
  or the directory in `stage`, `flip` or `write_versions`. The flip is two renames (staged to
  applied, then `versions.tmp` to `versions.json`), so a crash can keep the version and lose
  the pack (GAP-20, `two_rename_flip_loses_pack`). `versions.json` is read-modify-written with
  no CAS (GAP-18). Inferred, not run: the staged path is keyed by pack id only (`:186-188`) and
  `versions.tmp` is one shared name, so concurrent ingests overwrite each other's temp files.

## Shared foundations

Used by models outside this package as well; each has non-vacuity examples beside it.

| Module | Foundation | What it gives |
|---|---|---|
| `Foundations/Negotiation.lean` | F-07 version-negotiation lattice | `meet` of declared sets (`mem_meet`: used iff both declare); `meet_mono_left/right` (*negotiate up*); `meet_nil_right` (*never require*); `negotiateGen` = highest common generation (`negotiateGen_upward`, `negotiateGen_mono`); exact binding (`binding_is_exact`); a supported `Window` (Q-VER-02) where every pair binds at ≥ the base generation (`window_pairs_negotiate`); vocabulary intersection with a typed `unsupported` refusal (Q-VER-04: `honoured_in_both`, `vocab_total`, `mismatched_verb_refused`). |
| `Foundations/BoundedChannel.lean` | F-06 bounded channel | Weighted FIFO items; strict admission with backpressure as a typed outcome that hands the item back (`offerStrict_bound`, `offerStrict_backpressure_iff`); paced admission at a high-water mark (`pump_fifo`, `pump_bound`: load ≤ mark + one item; `pump_stops_only_when_closed`: the level-triggered no-lost-wakeup property); `drain_total`. Capacity is a parameter (the engine's `Flow.pool` constant is not). |
| `Foundations/Crypto.lean` | F-12 (minimal) | `SigScheme`, `Unforgeable` (hypothesis), `CollisionFree` (hypothesis), the ideal scheme for witnesses; `LenCode` (any self-delimiting length code) and `lpFields_injective` (Q-TRUST-08); `colon_join_not_injective` (why `:`-joining fails); D29 v2 `canonV2_injective` and `canonV2_binds_audience` (X-04, first half), under the premise `QueryCanon` (the query canonicaliser identifies only permutations), shown satisfiable by `queryCanon_exists`. |

