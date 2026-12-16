import { api } from './ApiClient';

/**
 * Typed boundary for the nineteen workspace-intelligence Desktop commands.
 *
 * Every shape below mirrors one `openbitfun_core` DTO that serializes in
 * camelCase, so a surface reads exactly what the facade projected. The codes in
 * `tier`, `availability`, `controlFault`, `hostState` and `block` stay the
 * host's stable vocabulary: the known values are listed for autocomplete, the
 * `(string & {})` arm keeps the type open, and a surface localizes only the
 * values it knows instead of narrowing what a newer host may answer.
 *
 * Seven of the nineteen belong to the scope lifecycle and its legacy preview, two more are
 * the human-entry pair (`workspace_intelligence_list_entries` and
 * `workspace_intelligence_delete_entry`), four are the rules group, which keeps the
 * unprefixed names it landed under (`scan_rules`, `rescan_rules`,
 * `list_rule_candidates`, `decide_rule_candidate`), one writes a rule a human typed
 * (`add_workspace_intelligence_rule`), two are the explicit offline merge and its rollback
 * (`merge_rule_candidates`, `rollback_rule_merge`), and the last three are the workspace
 * governance model: the listing a selector offers (`list_workspace_intelligence_models`), the
 * bind (`set_workspace_intelligence_model`) and the clear
 * (`clear_workspace_intelligence_model`).
 *
 * The first sixteen are `Unsupported` / `OperatorOnly` in the Product Operation Registry: no
 * host answers them for a workspace it does not govern, so a Peer, a remote workspace and a
 * server all refuse. The three governance-model commands carry the same `Unsupported` /
 * `OperatorOnly` stance and add a stronger reason on top: they only execute on the host that owns
 * the workspace's control record, its storage and its model library. A Peer neither proxies nor
 * executes them, and the controller does not execute them locally either — it forwards only in
 * order to obtain the owner's explicit refusal. No surface may treat any of those answers as
 * local state.
 *
 * Each method performs one `api.invoke`. No method retries, caches or decides policy: the caller
 * owns the surface fence and the retry entry. The three commands that take a scope's registration in
 * the host are the one exception to "nothing is deduplicated": a scan and a merge run the governance
 * model inside the host, a rescan runs no model at all - it only resets the progress the stores
 * remember - and the frontend cannot cancel any of them, so each is remembered per workspace while
 * it runs ({@link invokeGovernancePass}) and gets a deadline of its own
 * ({@link WORKSPACE_INTELLIGENCE_PASS_TIMEOUT_MS}). A second caller - a remounted surface, or a user
 * who browsed A -> B -> A - therefore waits for the running call instead of sending a second one the
 * host could only answer `scope_busy`.
 */
export type WorkspaceIntelligenceTier = 'off' | 'baseline' | 'intelligent' | (string & {});
export type WorkspaceIntelligenceAvailability =
  | 'available'
  | 'model_ref_unresolved'
  | 'control_unreadable'
  | (string & {});
export type WorkspaceIntelligenceAssignmentKind = 'keep_shared' | 'assign_to' | 'defer_recall';
export type WorkspaceIntelligenceConfirmOutcome =
  | 'enabled'
  | 'enabled_partition_pending'
  | 'already_confirmed'
  | (string & {});

/** How many assignments of each kind one stored migration decision holds. */
export interface WorkspaceIntelligenceAssignmentCounts {
  keepShared: number;
  assignTo: number;
  deferRecall: number;
}

/** The stored migration decision, projected to its identity and shape. */
export interface WorkspaceIntelligenceMigrationReport {
  idempotencyKey: string;
  decidedAtUnixMs: number;
  assignmentCounts: WorkspaceIntelligenceAssignmentCounts;
}

/**
 * What this build declares for one delivery profile, as the host writes it.
 *
 * `supported` is true when this build's own composition root starts a host for the
 * profile's delivery surface. An unwired or refused profile answers `supported: false`
 * with a stable reason code (`profile_not_wired`, or the delivery admission rule's own
 * `profile_*` code) and never an empty success, so the reason is never absent there.
 */
export type WorkspaceIntelligenceProfileWiring =
  | { supported: true }
  | { supported: false; reason: string };

/** One delivery profile's declaration, as the status carries it. */
export interface WorkspaceIntelligenceProfileDeclaration {
  /** Stable profile id: `desktop`, `cli` or `server`. */
  profile: string;
  wiring: WorkspaceIntelligenceProfileWiring;
}

/**
 * Whether one exact scope currently holds a persisted cognition cursor.
 *
 * It is a state, never a value: the cursor text, the incarnation token, the cognition
 * root, the record path and the partition key never leave the core, so a surface that
 * renders this reports only that a cursor is (or is not) stored and no more.
 *
 * `absent` states only that this read observed no cursor value. It is deliberately not
 * proof of an accepted close, of a reset or a delete, of recovery after a restart, and not
 * even proof that a partition exists. `unavailable` names the store's own stable fault
 * code, never a path or an error message.
 */
export interface WorkspaceIntelligencePersistedCursor {
  /** `persisted`, `absent` or `unavailable`. */
  state: 'persisted' | 'absent' | 'unavailable' | (string & {});
  /** Stable code of why the cursor could not be read, when it could not. */
  fault: string | null;
}

/** One enhancement domain's SAVED configuration, as the host projected it. */
export interface WorkspaceIntelligenceDomainPolicy {
  /** Stable policy key: `memory`, `cron` or `collaboration`. */
  domain: 'memory' | 'cron' | 'collaboration' | (string & {});
  /**
   * Saved state: `off`, `active` or `unreadable`. `off` is a real stored state here, not
   * the fail-closed placeholder the scope's `tier` uses, and a domain this build cannot
   * interpret reads `unreadable` with its own diagnostic code.
   */
  state: 'off' | 'active' | 'unreadable' | (string & {});
  /**
   * The configured autonomy upper bound, and only while `state` is `active`. It says what
   * the stored setting permits, never that anything ran under it.
   */
  autonomy: 'recommend' | 'low_risk_auto' | 'preauthorized_auto' | (string & {}) | null;
  /** Stable policy diagnostic code, and only while `state` is `unreadable`. */
  fault: string | null;
}

/** The approval block's SAVED configuration, as the host projected it. */
export interface WorkspaceIntelligenceApprovalPolicy {
  /**
   * `off`, `recommend`, `auto_timeout` or `unreadable`. The stored `auto_timeout`
   * duration is deliberately not projected, so no countdown and no timer semantics can
   * reach a surface.
   */
  mode: 'off' | 'recommend' | 'auto_timeout' | 'unreadable' | (string & {});
  /** Stable policy diagnostic code, and only while `mode` is `unreadable`. */
  fault: string | null;
}

/**
 * The saved policy of one scope's control record, projected.
 *
 * Every field describes saved configuration, never running state: no row carries an
 * "in effect" flag, because whether a configured row is in effect today is a fact of the
 * scope's own `tier` and is derived by the surface from it. Nothing here says that an
 * agent acts, that a domain runs or that an approval happened.
 */
export interface WorkspaceIntelligenceSavedPolicy {
  /**
   * True when the record carries a policy payload at all. A record without one is the
   * legacy and closed shape rather than a fault: its three domains and its approval block
   * are all `off`.
   */
  present: boolean;
  /** The three domains, always in the stable memory/cron/collaboration order. */
  domains: WorkspaceIntelligenceDomainPolicy[];
  /** The approval block of the same record. */
  approval: WorkspaceIntelligenceApprovalPolicy;
}

/**
 * One workspace's saved governance model, as the host projected it.
 *
 * It carries the stored reference and the name to render beside it, and nothing else: no key,
 * no endpoint, no provider credential and no routing detail ever travels here, so a surface
 * cannot echo one even by accident. The reference is the fact: a row that stops resolving
 * keeps naming it, because the store still holds it and only a user action may change it.
 */
export interface WorkspaceIntelligenceModelBinding {
  /** The stored model id this workspace is bound to. */
  modelId: string;
  /** The model's name, when the host could resolve one; `null` means it resolved to nothing. */
  modelName: string | null;
}

/** One workspace's projection: the tier and the availability are two columns. */
export interface WorkspaceIntelligenceScopeStatus {
  workspaceId: string;
  /**
   * Derived tier. `off` alone does not mean the workspace is switched off: with
   * `availability = control_unreadable` it is only the fail-closed placeholder,
   * so operability is read from `availability` and `controlFault`.
   */
  tier: WorkspaceIntelligenceTier;
  availability: WorkspaceIntelligenceAvailability;
  controlFault: string | null;
  degraded: boolean;
  hostState: string | null;
  block: string | null;
  /**
   * True when the host latched this scope as awaiting a new control authority: its
   * stored execution binding is unverified, malformed, unsupported or changed. The
   * latch is the host's own admission observation and only a strictly newer control
   * generation carrying a matching stored binding drops it. Display-only here: the
   * section shows the state, offers no review action, and a read rewrites or adopts
   * nothing.
   */
  bindingReviewRequired: boolean;
  migration: WorkspaceIntelligenceMigrationReport | null;
  generation: number | null;
  /**
   * Whether this exact scope currently holds a persisted cognition cursor.
   *
   * State only: the cursor value, the incarnation token, the cognition root, the record
   * path and the partition key never travel here, so no surface can render, echo or
   * reconstruct one from this field.
   *
   * Optional because a host built before this read existed sends none. A missing value
   * means "this host did not report it", which is a different statement from `absent`
   * (this read observed no cursor) and from `unavailable` (the record could not be read):
   * a surface reports the field as not reported instead of inventing a state.
   */
  cursor?: WorkspaceIntelligencePersistedCursor;
  /**
   * The saved policy of this scope's control record, when one could be projected.
   *
   * Optional for the same reason `cursor` is: a host built before this projection sends
   * no field at all, and that absence is not a policy either.
   *
   * `null` means no policy could be projected: the scope, its anchor or the catalogue was
   * refused, or the record exists but this build cannot decode it. It is deliberately NOT
   * the closed policy, so a surface must never render it as "every domain off" — an
   * unreadable record is not a switched-off workspace.
   */
  policy?: WorkspaceIntelligenceSavedPolicy | null;
  /**
   * The governance model this workspace is bound to, and only while one is bound.
   *
   * Optional for the same reason `cursor` is: a host built before the projection sends no
   * field at all, and that absence is "this host did not report a model", never a selection
   * a surface may render. A host that does not skip the field may also send an explicit
   * `null` for a row with no bound model, so `null` and absence mean the same thing here and
   * a surface tests for both. Absent or `null` beside `tier = baseline` is exactly the
   * unbound workspace, and beside `tier = intelligent` it is a host that did not say.
   *
   * It is not a resolution result: `degraded` says the stored reference does not currently
   * resolve, and this field keeps naming it either way.
   */
  model?: WorkspaceIntelligenceModelBinding | null;
}

/** One host-and-scope snapshot, as a surface renders it. */
export interface WorkspaceIntelligenceAppStatus {
  hostState: string;
  reason: string | null;
  /**
   * False when this host cannot answer for a workspace at all. `unavailability`
   * names the class (`host_not_compiled`, `host_not_installed`, `host_closed`,
   * `host_skipped`) and `reason` the decision behind it.
   */
  surfaceAvailable: boolean;
  unavailability: string | null;
  /** One row per enumerated scope, in the host's own order. */
  scopes: WorkspaceIntelligenceScopeStatus[];
  /**
   * What this build wired for the three P3 delivery profiles (`desktop`, `cli`,
   * `server`), in declaration order. It is a fact of the build, not of the running
   * host, so it travels with every status. A host built before the declaration existed
   * sends none, which is why this stays optional: a surface renders the rows it was
   * given instead of inventing a profile.
   */
  profiles?: WorkspaceIntelligenceProfileDeclaration[];
}

/** The stable fingerprint of one legacy source. */
export interface WorkspaceIntelligenceFingerprint {
  rowCount: number;
  rowsDigest: string;
  schemaShape: string;
  derivedTreeHash: string;
  notesTreeHash: string;
  dbPresent: boolean;
}

/** One legacy row attributed to the previewed workspace. */
export interface WorkspaceIntelligenceLegacyAttributedRow {
  threadId: string;
  sourceUpdatedAt: number;
  contentHash: string;
}

/** One legacy item no workspace could claim. */
export interface WorkspaceIntelligenceLegacyUnattributedRow {
  kind: string;
  key: string;
  reason: string;
}

/** One read-only preview of a workspace's legacy Memory source. */
export interface WorkspaceIntelligenceLegacyPreview {
  fingerprint: WorkspaceIntelligenceFingerprint;
  attributed: WorkspaceIntelligenceLegacyAttributedRow[];
  unattributed: WorkspaceIntelligenceLegacyUnattributedRow[];
  diagnostics: string[];
}

/** One legacy row or note the user assigned in a migration decision. */
export interface WorkspaceIntelligenceAssignment {
  kind: WorkspaceIntelligenceAssignmentKind;
  key: string;
  /** Target workspace of an `assign_to` assignment. */
  workspace: string | null;
}

/** One migration decision as an application submits it. */
export interface WorkspaceIntelligenceMigrationDecision {
  idempotencyKey: string;
  decidedAtUnixMs: number;
  source: WorkspaceIntelligenceFingerprint;
  assignments: WorkspaceIntelligenceAssignment[];
}

/** What one confirmed enable produced. */
export interface WorkspaceIntelligenceConfirmReport {
  outcome: WorkspaceIntelligenceConfirmOutcome;
  generation: number | null;
  intelligent: boolean | null;
}

/** What one OFF mutation produced. */
export interface WorkspaceIntelligenceDisableReport {
  generation: number;
  changed: boolean;
}

/** Whether the queued preparation was really revoked. */
export interface WorkspaceIntelligenceCancelEnableResponse {
  cancelled: boolean;
}

/**
 * One stored human entry of one workspace, as a surface renders it.
 *
 * Only the columns a surface needs travel: the statement, the two open codes, the
 * revision the delete compares and the observation time. A withdrawal is visible
 * through `state` and the revision bump, never through a second timestamp, because
 * the store keeps one observation time and no update time.
 */
export interface WorkspaceIntelligenceEntryReport {
  /** Stable identity of the stored record, as `deleteEntry` names it. */
  entryId: string;
  /**
   * Stored kind code. This build writes `goal`; the value stays open, so a surface
   * localizes the kinds it knows and renders every other code as its raw text.
   */
  kind: string;
  /**
   * Stored lifecycle state code, verbatim. This build writes `active` for a new
   * human entry and `withdrawn` for a deleted one; another build may store any
   * other code the cognition contract defines, so a surface localizes the codes it
   * knows, renders the rest as their raw text and offers a delete only for the
   * states a withdrawal may actually leave ({@link isDeletableEntryState}).
   */
  state: string;
  /** Stored revision, which `deleteEntry` compares exactly. */
  revision: number;
  /** The statement the user entered, stored verbatim. */
  statement: string;
  /** Observation time of the stored row, in Unix milliseconds. */
  observedAtUnixMs: number;
}

/**
 * Who wrote one rule: a human, or the model that answered a pass.
 *
 * A human rule needs no model, no candidate step and no approval: the write itself puts it in
 * force, so it is injected exactly like a rule a human approved.
 */
export type WorkspaceIntelligenceRuleOrigin = 'human' | 'ai';

/**
 * One rule candidate as the host projected it.
 *
 * It carries the statement a human decides about plus the facts that say where the statement
 * came from and what has happened to it since: the model that produced it, the control generation
 * it was recorded under, the file revision a decision settled it at, the last merge that named it
 * and, for a proposal a verdict retired, the verdict's own code. It carries no prompt text, no
 * answer text, no question text, no session id and no path, so a surface that renders it echoes no
 * conversation content.
 */
export interface WorkspaceIntelligenceRuleCandidate {
  /** Content-addressed identity of the candidate, as `decideRuleCandidate` names it. */
  candidateId: string;
  /** The rule statement, exactly as it was recorded. */
  ruleText: string;
  /** `prompt` when the candidate rests on prompts, `answer` when it rests on an answer. */
  sourceKind: string;
  /** The model that produced the statement; stored, never resolved here. */
  modelId: string;
  /** The control generation the candidate was recorded under. */
  controlGeneration: number;
  /**
   * The file revision the settling decision wrote, and nothing while the candidate is pending.
   *
   * Optional because a host built before this projection sends no field at all; `null` and a
   * missing value mean the same thing to a surface, which is "no revision reported" rather than
   * a revision of zero.
   */
  decidedAtRevision?: number | null;
  /**
   * The last offline merge that named this candidate, or nothing when no merge did.
   *
   * It is the newest merge whose plan applied or proposed the candidate, so a proposal a merge
   * kept names the merge that kept it. A rollback is an undo and is not counted, which is why a
   * rule that was merged and then rolled back still names the merge that applied it.
   */
  lastMergeId?: string | null;
  /**
   * The verdict that made this proposal retired, and nothing for every other row.
   *
   * Only a `retired` row carries one, and it is the classifier's own code (`duplicate_of`,
   * `equivalent_to`), so a surface can say why a proposal is not in force instead of only
   * counting it.
   */
  reasonCode?: string | null;
  /**
   * Who wrote the statement: a human through the composer, or the model that answered a pass.
   *
   * Optional because a host built before humans could write rules sends no field at all, and that
   * absence means the AI learned the rule — never "unknown" and never a fourth category, so a
   * surface reads `origin ?? 'ai'` instead of widening the vocabulary.
   */
  origin?: WorkspaceIntelligenceRuleOrigin;
}

/**
 * One workspace's rule candidates, split by what a surface can do with them.
 *
 * `pending` is what a human decides about, `effective` is what a projection would carry right
 * now, `retired` is a *proposal* a later duplicate or equivalent verdict retired - those stay
 * pending in the store and are listed with their decision still open, so a surface can say "this
 * restates a rule that is already in force" instead of showing nothing - and `revoked` is a rule
 * a human withdrew. An approved rule is never in `retired`: a verdict cannot take one out of
 * force, and only a manual revoke removes it. A withdrawn rule is terminal and appears nowhere
 * else: it is not offered as a proposal again, and it is not in force.
 */
export interface WorkspaceIntelligenceRuleCandidates {
  /** Candidates awaiting a decision, in recording order. */
  pending: WorkspaceIntelligenceRuleCandidate[];
  /** Approved candidates the duplicate fold keeps effective, in recording order. */
  effective: WorkspaceIntelligenceRuleCandidate[];
  /** Proposals a verdict retired, in recording order. They stay proposals, never rules. */
  retired: WorkspaceIntelligenceRuleCandidate[];
  /**
   * Rules a human withdrew, in recording order.
   *
   * Optional for the same reason the per-row facts above are: a host built before this group
   * existed sends no field, and a missing list means "this host did not report withdrawals",
   * which a surface renders as an empty group rather than inventing one.
   */
  revoked?: WorkspaceIntelligenceRuleCandidate[];
}

/**
 * What one explicit rules scan did: codes and counters only.
 *
 * No prompt, no answer, no rule text and no path travels here. `candidates` is what the
 * reply yielded as pending proposals, so a `candidates: 0` beside `no_candidates` is the
 * pass's own answer rather than a surface's reading of it.
 */
export interface WorkspaceIntelligenceScanReport {
  /**
   * Overall code: `generated`, `no_candidates`, `no_input`, `no_learnable_input`,
   * `session_source_inconsistent`, `model_unresolvable`, `scope_busy`, `scope_not_intelligent`,
   * `invalid_reply`, `store_refused`, or a generator or resolver code this build does not spell.
   * `no_input` means the pass found nothing to read at all, while `no_learnable_input` means it
   * did read turns and the admission gates refused every one of them.
   */
  code: string;
  /** The explicit model reference the pass ran under, when it got that far. */
  modelId: string | null;
  /** Sessions the pass listed. */
  sessionsListed: number;
  /** Sessions the pass read. */
  sessionsScanned: number;
  /** Prompt items the pages admitted. */
  promptsExamined: number;
  /** Answer items the shards admitted. */
  answersExamined: number;
  /** Prompt items the batch sent. */
  promptsSent: number;
  /** Answer items the batch sent. */
  answersSent: number;
  /** Prompt items excluded whole for their own length. */
  promptsExcluded: number;
  /** Candidates the reply yielded, held as pending proposals. */
  candidates: number;
  /** Sessions whose cursors advanced. */
  sessionsSettled: number;
  /**
   * Sessions left pending because a bound deferred them. A Session that stores no turn at all
   * is not counted here any more; it has `sessionsWithoutTurns` of its own.
   */
  sessionsPending: number;
  /**
   * Sessions that hold no turn at all, so a pass had nothing to learn from them. This is a
   * fact about the workspace rather than a failure, and it is not the same as an unreadable
   * source. Absent from a host built before the field existed.
   */
  sessionsWithoutTurns?: number;
  /**
   * Sessions whose source could not be read consistently, so the pass covered nothing from
   * them and answered `session_source_inconsistent` for that part. Absent from an older host.
   */
  sessionsInconsistent?: number;
  /**
   * The source codes the pass saw, such as `session_source_inconsistent`, as the host spelled
   * them. A surface localizes the values it knows and shows the rest as their raw text.
   * Absent from an older host.
   */
  sourceCodes?: string[];
  /**
   * Sessions whose turn material the pass actually read. It may exceed `sessionsScanned`, which
   * counts the Sessions whose cursors settled. Additive: absent from an older host.
   */
  sessionsRead?: number;
  /**
   * Rows the admission gates refused. An overlong exclusion is not counted here; it stays in
   * `promptsExcluded`. Additive: absent from an older host.
   */
  promptsRejected?: number;
  /**
   * Admitted rows that carried no submission record, so the pass could not attribute them.
   * Additive: absent from an older host.
   */
  admittedUnattested?: number;
  /**
   * The admission gate codes rows were refused under, with their counts, in the host's own
   * deterministic order. A surface shows the codes it knows as they came rather than folding them
   * into a sentence. Additive: absent from an older host.
   */
  rejectionCounts?: Array<{ code: string; count: number }>;
  /** Frozen bounds the pass gave back because it ended without an accepted batch. */
  released: number;
  /** The store's own code when a release could not be performed. */
  releaseCode: string | null;
  /** The classification's own code when it could not be performed. */
  dedupCode: string | null;
  /** The refusing store's own code, when a store refused. */
  storeCode: string | null;
}

/** What one learning store answered a rescan. */
export interface WorkspaceIntelligenceRescanStore {
  /** `reset`, `already_reset`, `refused` or `not_attempted`. */
  state: string;
  /** The store's own code: `reset`, `already_reset`, or the refusal it answered. */
  code: string;
  /** The revision the store ended at, when it reported one that names a document. */
  revision: number | null;
}

/**
 * What one learning-progress rescan settled.
 *
 * It is codes and revisions only: no path, no scope string, no stored answer, no rule
 * text and no candidate id. A rescan discards progress alone — the approved rules and the
 * pending candidates survive it — so a surface must never read this as "the workspace was
 * cleared".
 */
export interface WorkspaceIntelligenceRescanReport {
  /** Overall code: `reset`, `already_reset`, `partial_reset(<store code>)`, or a refusal. */
  code: string;
  /** What the rules sidecar answered. */
  sidecar: WorkspaceIntelligenceRescanStore;
  /** What the answer store answered. */
  answers: WorkspaceIntelligenceRescanStore;
}

/**
 * The three decisions a surface may ask for on one rule candidate.
 *
 * They are not interchangeable: `approve` makes a proposal effective, `reject` keeps a proposal
 * out for good, and `revoke` is the one way an approval that already made a rule effective stops
 * being effective. The command takes this value, not a boolean, because a boolean cannot say
 * "withdraw the approval this rule already has".
 */
export type WorkspaceIntelligenceCandidateDecisionKind = 'approve' | 'reject' | 'revoke';

/**
 * What one candidate decision did.
 *
 * `effective` is the host's own statement about the effective set after this call, and it is the
 * only fact a surface may render as "in force". A refused decision is an answer, not an error:
 * `code` carries the store's refusal (`candidate_not_found`, `decision_conflict`,
 * `duplicate_candidate_conflict`), `state` reads `unchanged` and `revision` is null, because
 * nothing was written.
 */
export interface WorkspaceIntelligenceCandidateDecision {
  /** The candidate the decision is about. */
  candidateId: string;
  /**
   * The decision's own code: `approved`, `rejected`, `revoked`, `already_decided`, or the
   * store's refusal code for a call that was refused.
   */
  code: string;
  /**
   * The state the candidate holds after this call: `pending`, `approved`, `rejected` or
   * `revoked`, or `unchanged` for a decision that settled nothing.
   */
  state: string;
  /** The file revision the decision was taken at, when this call settled one. */
  revision: number | null;
  /** Whether the candidate is in the effective set after this call. */
  effective: boolean;
}

/**
 * One candidate an offline merge left as a proposal, and the reason code it stated.
 *
 * It carries the candidate id and the reason code only: no rule text, no question text and no
 * answer text, so a surface that renders it repeats nothing the user wrote.
 */
export interface WorkspaceIntelligenceMergeProposal {
  /** The candidate that stayed a proposal. */
  candidateId: string;
  /**
   * The reason the merge stated: a verdict code (`duplicate_of`, `equivalent_to`,
   * `conflicts_with`), `unclassified`, or the classification's own failure code.
   */
  reasonCode: string;
}

/**
 * What one offline merge or one rollback did.
 *
 * `code` is the merge's own answer, carried verbatim: `merged`, `nothing_applied`,
 * `already_merged`, `no_pending_candidates`, `rolled_back`, `already_rolled_back`, a
 * classification failure (`generation_timeout`, `provider_failed`, `unusable_reply`), or a store
 * refusal (`merge_not_found`, `rollback_not_allowed`). Those are answers, not errors, which is
 * why the two commands answer them in this value. A merger that never ran because this host does
 * not govern the workspace answers an error instead, exactly like the other rule commands.
 *
 * `mergeId` names the recorded merge, and `rolledBack` says whether it has been rolled back.
 *
 * It is empty for a call that changed nothing — `nothing_applied` and `no_pending_candidates` —
 * so a surface must guard on the id being empty, not on the code alone, before offering an
 * undo: a `nothing_applied` merge still has an audit entry, it just hands out no id.
 * `applied` and `proposals` are candidate ids and reason codes only, so a surface resolves the
 * texts it can name from the listing it already holds.
 */
export interface WorkspaceIntelligenceOfflineMerge {
  /** Overall code of this call. */
  code: string;
  /** Content-addressed id of the merge this call was about. */
  mergeId: string;
  /** Candidates this merge made effective, in the order it stated them. */
  applied: string[];
  /** Candidates it left as proposals, each with its own reason code. */
  proposals: WorkspaceIntelligenceMergeProposal[];
  /** Whether the merge this call names has been rolled back. */
  rolledBack: boolean;
}

/**
 * One model a workspace may bind as its governance model.
 *
 * It is the identity a selector offers plus whether this host can use it right now. `enabled`
 * is the host's own answer: an unavailable model stays listed, so a user sees it exists,
 * but it is never selectable — a surface must not send a reference the host already reported
 * as unusable.
 */
export interface WorkspaceIntelligenceModelOption {
  /** The reference a bind sends back. */
  modelId: string;
  /** The name to render; the id is the fallback when a host sends none. */
  displayName: string;
  /** Whether this host can use the model right now. */
  enabled: boolean;
}

/**
 * The models one host offers for one workspace.
 *
 * There is no default here and none is derived: the payload lists what a user may pick from,
 * so a surface that renders it never selects one on the user's behalf.
 */
export interface WorkspaceIntelligenceModelOptions {
  /** Models the host knows about, in its own order. */
  models: WorkspaceIntelligenceModelOption[];
}

/**
 * What one bind or one clear did.
 *
 * `code` is the command's own answer, carried verbatim: `bound`, `cleared`, `nothing_selected`,
 * `selection_unresolvable` (the reference is not an active model of this host), or a
 * store/control refusal (`blank_model_reference` above all). Those are answers, not errors,
 * which is why the two commands answer them inside this value; a call this host cannot govern
 * answers an error instead.
 *
 * `scope` is the workspace's own projection read after the write, so a surface renders what
 * the host now holds rather than the selection it just sent.
 */
export interface WorkspaceIntelligenceModelSelectionReport {
  /** Overall code of this call. */
  code: string;
  /** The scope as the host projected it after this call. */
  scope: WorkspaceIntelligenceScopeStatus;
}

/**
 * What one rule a human wrote answered.
 *
 * `code` is the command's own answer, carried verbatim: `rule_added`, or the refusal that wrote
 * nothing (`blank_rule`, `rule_too_long`, `human_rule_limit_reached`, `scope_off`). Those are
 * answers, not errors, which is why the command answers them inside this value; a call this
 * host cannot govern answers an error instead.
 *
 * `rule` is the stored row this call produced, and it is the only thing a surface may render as
 * "in force" after an add: the write approves the rule on the spot, so there is no candidate to
 * decide about afterwards.
 */
export interface WorkspaceIntelligenceHumanRuleReport {
  /** Overall code of this call. */
  code: string;
  /** The stored rule this call added, exactly as the host holds it. */
  rule: WorkspaceIntelligenceRuleCandidate;
}

/**
 * The three stored states a withdrawal may leave (`retire_human_entry` in Core
 * refuses every other state as `already_terminal`).
 *
 * The comparison is exact and fails closed: the store answers `state` verbatim, so
 * an unknown code — or a known code this build does not spell that way — is not
 * deletable. A destructive affordance must never appear for a row the host would
 * refuse to withdraw.
 */
const DELETABLE_ENTRY_STATES = new Set(['active', 'pending', 'conflict']);

/** Whether this stored state permits the delete affordance. */
export function isDeletableEntryState(state: string): boolean {
  return DELETABLE_ENTRY_STATES.has(state);
}

/**
 * The codes `ApiClient` answers a rejected Desktop command with.
 *
 * Every one is a `createApiError` call site there (`COMMAND_FAILED` and
 * `REQUEST_TIMEOUT` in `executeTauriCommand`, `REQUEST_TIMEOUT` and
 * `HTTP_REQUEST_FAILED` in `executeHttpRequest`, `UNKNOWN_ERROR` in
 * `normalizeError`), so a node named by one of them describes the transport,
 * never the product decision behind the answer.
 */
const TRANSPORT_FAILURE_CODES = new Set([
  'COMMAND_FAILED',
  'REQUEST_TIMEOUT',
  'HTTP_REQUEST_FAILED',
  'UNKNOWN_ERROR',
]);

/**
 * The prose a Peer or remote host keeps a command with (`PeerRefusal::message`
 * in `contracts/product-domains`). These strings stay byte-stable on the wire,
 * so a surface recognises the refusal instead of inlining the host's English
 * into localized copy.
 */
const PEER_REFUSAL_TEXTS = [
  / is local-only and cannot run on peer\b/,
  / is not supported on [\w.]+ peer host\b/,
  / is unknown to this OpenBitFun [\w.]+ peer host version\b/,
];

/** `peer_unsupported`, `model_routing_v1_unsupported`, … */
const UNSUPPORTED_CODE = /(?:^|_)unsupported$/;

/**
 * The stable pair one failing command answers, plus the transport's own text.
 *
 * `code` is the value a surface branches on. `detail` is the stable code of
 * whatever decided that answer and is filled only when `code` names a class
 * (`host_closed` with `drain_timed_out`, `host_skipped` with the skip's code).
 * Neither of those two fields ever holds a path, a scope, a token or an error
 * text. `message` is that error text when the rejection carried prose (a Peer
 * host refusing before dispatch, a closed transport): it is rendered only
 * inside the technical-details disclosure, never inlined into localized copy.
 */
export interface WorkspaceIntelligenceCommandFailure {
  code: string;
  detail: string | null;
  message: string | null;
}

/** Which side refused a read: this host's own failure, or the connected device. */
export type WorkspaceIntelligenceRefusalKind = 'host' | 'unsupported_remote';

interface RejectionScan {
  /** The first node shaped like the host's answer: a code plus the always-serialized `detail` key. */
  pair: { code: string; detail: string | null } | null;
  /** The first code that is not one of the transport's own names. */
  specific: string | null;
  /** The transport code a wrapper carried, i.e. the outermost answer `ApiClient` gave. */
  transport: string | null;
  /** The first plain-prose text the rejection carried. */
  message: string | null;
}

function scanRejections(error: unknown): RejectionScan {
  const scan: RejectionScan = { pair: null, specific: null, transport: null, message: null };
  const pending: unknown[] = [error];
  const seen = new Set<object>();
  for (let inspected = 0; pending.length > 0 && inspected < 24; inspected += 1) {
    const current = pending.shift();
    if (typeof current === 'string') {
      const trimmed = current.trim();
      if (trimmed.startsWith('{')) {
        try {
          pending.push(JSON.parse(trimmed));
          continue;
        } catch {
          // Plain prose stays scan.message below.
        }
      }
      if (!scan.message && trimmed) scan.message = trimmed;
      continue;
    }
    if (!current || typeof current !== 'object' || seen.has(current)) continue;
    seen.add(current);
    const record = current as Record<string, unknown>;
    if (typeof record.code === 'string' && record.code.length > 0) {
      if (!scan.pair && 'detail' in record) {
        scan.pair = {
          code: record.code,
          detail: typeof record.detail === 'string' ? record.detail : null,
        };
      }
      if (!scan.specific && !TRANSPORT_FAILURE_CODES.has(record.code)) scan.specific = record.code;
      if (!scan.transport && TRANSPORT_FAILURE_CODES.has(record.code)) scan.transport = record.code;
    }
    for (const next of [record.data, record.cause, record.error, record.details, record.originalError, record.message]) {
      if (next !== undefined && next !== null) pending.push(next);
    }
  }
  return scan;
}

function transportText(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === 'string') return error;
  if (error && typeof error === 'object' && typeof (error as { message?: unknown }).message === 'string') {
    return (error as { message: string }).message;
  }
  return '';
}

/**
 * Read the stable `{ code, detail }` pair a failing command rejects with.
 *
 * A Desktop command serializes that pair as its error value (`detail` is always
 * written, null when the code is already the most specific one), so it arrives
 * either as the rejection itself, inside `data`/`details`, or as JSON nested in
 * a transport `message`/`error`. `ApiClient` wraps every rejected command as a
 * `COMMAND_FAILED` (or `REQUEST_TIMEOUT`) error with the original rejection in
 * `details.originalError`, so a transport code is returned only when no more
 * specific code travels at all — a Peer host that refuses the command before
 * dispatch keeps its own message as `message` next to the transport code.
 *
 * This deliberately does not reuse `createTauriCommandError`, which keeps only
 * the message and would drop the code these commands answer with.
 */
export function workspaceIntelligenceFailure(error: unknown): WorkspaceIntelligenceCommandFailure {
  const scan = scanRejections(error);
  if (scan.pair) return { code: scan.pair.code, detail: scan.pair.detail, message: scan.message };
  if (scan.specific) return { code: scan.specific, detail: null, message: scan.message };
  const fallback = scan.transport ?? transportText(error);
  return { code: fallback.trim() || 'command_failed', detail: null, message: scan.message };
}

/**
 * Whether a failure came from the connected device refusing the command, or
 * from this host failing to answer it. Only the first case answers the
 * localized unsupported copy: the refusing host's own English text stays in
 * `failure.message` for the technical-details disclosure.
 */
export function workspaceIntelligenceRefusalKind(
  failure: WorkspaceIntelligenceCommandFailure,
): WorkspaceIntelligenceRefusalKind {
  const code = failure.code.trim().toLowerCase();
  if (UNSUPPORTED_CODE.test(code)) return 'unsupported_remote';
  const text = [failure.code, failure.detail, failure.message].filter(Boolean).join('\n');
  return PEER_REFUSAL_TEXTS.some(pattern => pattern.test(text)) ? 'unsupported_remote' : 'host';
}

/**
 * The deadline one registration-taking command gets from this build.
 *
 * The host bounds the model passes itself - one generation and one classification are each bounded,
 * and a scan walks two of them plus its own IO - so this deadline only has to outlive the host's
 * own worst case. A rescan runs no model and needs far less; it shares this one deadline so the
 * three commands that take a scope's registration are treated alike. The deadline is deliberately
 * independent of the shared request deadline: no other command is widened by it, and no pass is
 * retried when it elapses.
 *
 * It is not a cancellation. `ApiClient` stops waiting when a deadline elapses and the transport
 * keeps running, so a caller that meets this deadline must say that it stopped waiting and that
 * nothing was cancelled.
 */
export const WORKSPACE_INTELLIGENCE_PASS_TIMEOUT_MS = 360_000;

/**
 * The three commands that take a scope's exclusive registration in the host.
 *
 * A scan and a merge run the governance model; a rescan only resets the progress the stores
 * remember and calls no model.
 */
type GovernancePassCommand = 'scan_rules' | 'rescan_rules' | 'merge_rule_candidates';

/**
 * The registration-taking calls this build is waiting for, one per workspace and command.
 *
 * The key is the command and the workspace id together, so two workspaces never wait for each
 * other and a different command of one workspace is its own item. An entry lives exactly as long
 * as its call: a settled pass is forgotten, so a later pass of the same workspace is a new request.
 */
const governancePassesInFlight = new Map<string, Promise<unknown>>();

/**
 * Sends one long pass, or hands back the one already running for this workspace and command.
 *
 * The host answers a second pass of a workspace whose pass is still running with `scope_busy`, and
 * this build cannot cancel the running one, so a second request would only produce an answer about
 * a pass the caller never started. The running call is therefore the answer for every caller that
 * asks for the same item while it runs, which is what keeps a remount or an A -> B -> A from
 * submitting the same pass twice.
 */
function invokeGovernancePass<T>(command: GovernancePassCommand, workspaceId: string): Promise<T> {
  const key = `${command}\u0000${workspaceId}`;
  const running = governancePassesInFlight.get(key) as Promise<T> | undefined;
  if (running) return running;
  const call = api.invoke<T>(command, { request: { workspaceId } },
    { timeout: WORKSPACE_INTELLIGENCE_PASS_TIMEOUT_MS });
  const tracked = call.finally(() => {
    if (governancePassesInFlight.get(key) === tracked) governancePassesInFlight.delete(key);
  });
  governancePassesInFlight.set(key, tracked);
  return tracked;
}

export class WorkspaceIntelligenceAPI {
  getStatus(): Promise<WorkspaceIntelligenceAppStatus> {
    return api.invoke<WorkspaceIntelligenceAppStatus>('workspace_intelligence_get_status', {});
  }

  getScopeStatus(workspaceId: string): Promise<WorkspaceIntelligenceScopeStatus> {
    return api.invoke<WorkspaceIntelligenceScopeStatus>('workspace_intelligence_get_scope_status', {
      request: { workspaceId },
    });
  }

  previewLegacy(workspaceId: string): Promise<WorkspaceIntelligenceLegacyPreview> {
    return api.invoke<WorkspaceIntelligenceLegacyPreview>('workspace_intelligence_preview_legacy', {
      request: { workspaceId },
    });
  }

  prepareEnable(workspaceId: string): Promise<void> {
    return api.invoke<void>('workspace_intelligence_prepare_enable', { request: { workspaceId } });
  }

  cancelEnable(workspaceId: string): Promise<WorkspaceIntelligenceCancelEnableResponse> {
    return api.invoke<WorkspaceIntelligenceCancelEnableResponse>('workspace_intelligence_cancel_enable', {
      request: { workspaceId },
    });
  }

  confirmEnable(
    workspaceId: string,
    decision: WorkspaceIntelligenceMigrationDecision,
  ): Promise<WorkspaceIntelligenceConfirmReport> {
    return api.invoke<WorkspaceIntelligenceConfirmReport>('workspace_intelligence_confirm_enable', {
      request: { workspaceId, decision },
    });
  }

  disable(workspaceId: string, expectedGeneration: number): Promise<WorkspaceIntelligenceDisableReport> {
    return api.invoke<WorkspaceIntelligenceDisableReport>('workspace_intelligence_disable', {
      request: { workspaceId, expectedGeneration },
    });
  }

  /**
   * Lists the human entries of one workspace, withdrawn ones included.
   *
   * A workspace with no anchor or no partition answers an empty array rather than an
   * error, so an empty list means "nothing stored", never "the read failed".
   */
  listEntries(workspaceId: string): Promise<WorkspaceIntelligenceEntryReport[]> {
    return api.invoke<WorkspaceIntelligenceEntryReport[]>('workspace_intelligence_list_entries', {
      request: { workspaceId },
    });
  }

  /**
   * Withdraws one human entry under the revision the caller read.
   *
   * The command answers void, not the withdrawn row: the host stores `withdrawn`, the
   * revision the caller handed back plus one and the stable reason `user_deleted`,
   * and keeps the statement and observation time untouched. A caller that must render
   * the withdrawn row therefore projects that transition itself or lists again; a
   * stored revision that moved answers `revision_conflict` and writes nothing, and a
   * state a withdrawal cannot leave answers `already_terminal`.
   */
  deleteEntry(workspaceId: string, entryId: string, expectedRevision: number): Promise<void> {
    return api.invoke<void>('workspace_intelligence_delete_entry', {
      request: { workspaceId, entryId, expectedRevision },
    });
  }

  /**
   * Runs one explicit rules scan of one workspace.
   *
   * The answer is codes and counters only: no prompt, no answer, no rule text and no path.
   * A workspace this host does not govern answers a refusal (`remote_workspace_unsupported`
   * above all), an off or baseline workspace answers `scope_not_intelligent` without
   * reading anything, and a busy host answers `scope_busy`. A scan records candidates as
   * pending proposals: it approves, publishes and applies nothing by itself.
   */
  scanRules(workspaceId: string): Promise<WorkspaceIntelligenceScanReport> {
    return invokeGovernancePass<WorkspaceIntelligenceScanReport>('scan_rules', workspaceId);
  }

  /**
   * Discards one workspace's learning progress, so its next scan starts from its first
   * input.
   *
   * Approved rules and pending candidates are kept: only the progress the stores remember
   * is dropped, which is why this is the "start over" entry rather than "clear".
   *
   * It runs no model and starts no scan: it is a reset, not a pass that calls the AI, so nothing is
   * learned by calling it - the next scan is what reads the input again.
   */
  rescanRules(workspaceId: string): Promise<WorkspaceIntelligenceRescanReport> {
    return invokeGovernancePass<WorkspaceIntelligenceRescanReport>('rescan_rules', workspaceId);
  }

  /**
   * Lists one workspace's rule candidates, split into pending, effective and retired.
   *
   * A workspace with no candidate document answers three empty arrays rather than an error,
   * so an empty `pending` means "nothing waits for a decision", never "the read failed".
   */
  listRuleCandidates(workspaceId: string): Promise<WorkspaceIntelligenceRuleCandidates> {
    return api.invoke<WorkspaceIntelligenceRuleCandidates>('list_rule_candidates', {
      request: { workspaceId },
    });
  }

  /**
   * Approves, rejects or revokes one rule candidate: the one gate between a proposal and a rule.
   *
   * The host answers what this call did and whether the candidate is in the effective set after
   * it. A caller renders "in force" only from `effective`, never from a decision it sent itself,
   * and reads the list again afterwards instead of moving the row itself. An unknown decision
   * value is refused before any store is opened (`unknown_candidate_decision`), so this method
   * never sends a value outside {@link WorkspaceIntelligenceCandidateDecisionKind}.
   */
  decideRuleCandidate(
    workspaceId: string,
    candidateId: string,
    decision: WorkspaceIntelligenceCandidateDecisionKind,
  ): Promise<WorkspaceIntelligenceCandidateDecision> {
    return api.invoke<WorkspaceIntelligenceCandidateDecision>('decide_rule_candidate', {
      request: { workspaceId, candidateId, decision },
    });
  }

  /**
   * Merges this workspace's pending rule proposals, right now.
   *
   * The user action is the only trigger: nothing calls this in the background, and no scan, timer
   * or turn starts it. It applies only what the semantic check proved certainly unique; a
   * duplicate, an equivalent or a conflicting proposal stays a proposal with its reason code, and
   * a check that fails or elapses applies nothing. The answer is codes and candidate ids only, so
   * a caller names the applied texts from the listing it already holds.
   */
  mergeRuleCandidates(workspaceId: string): Promise<WorkspaceIntelligenceOfflineMerge> {
    return invokeGovernancePass<WorkspaceIntelligenceOfflineMerge>('merge_rule_candidates', workspaceId);
  }

  /**
   * Writes one rule a human typed, putting it in force immediately.
   *
   * The user action is the only trigger. The rule needs no model and no approval step: the host
   * stores it approved, so it is injected exactly like an approved candidate and the answer
   * carries the stored row. The learning threshold does not move — a pass still needs the
   * intelligent tier — but the switch alone decides injection, so these rules are in force on a
   * baseline workspace too. A refusal (`blank_rule`, `rule_too_long`,
   * `human_rule_limit_reached`, `scope_off`) writes nothing and answers its own code.
   */
  addWorkspaceIntelligenceRule(
    workspaceId: string,
    text: string,
  ): Promise<WorkspaceIntelligenceHumanRuleReport> {
    return api.invoke<WorkspaceIntelligenceHumanRuleReport>('add_workspace_intelligence_rule', {
      request: { workspaceId, text },
    });
  }

  /**
   * Rolls one recorded merge back, returning every rule it applied to pending.
   *
   * The merge id comes from a merge answer or from a rollback answer of the same call; there is no
   * way to name a merge this surface never saw an id for. A second rollback answers
   * `already_rolled_back` and writes nothing, and an id this scope never recorded answers
   * `merge_not_found`.
   */
  rollbackRuleMerge(workspaceId: string, mergeId: string): Promise<WorkspaceIntelligenceOfflineMerge> {
    return api.invoke<WorkspaceIntelligenceOfflineMerge>('rollback_rule_merge', {
      request: { workspaceId, mergeId },
    });
  }

  /**
   * Lists the models one workspace may bind as its governance model.
   *
   * Ids, names and the host's own usability flag only: no key, no endpoint, no credential.
   * The list is what a selector offers, so a caller renders it as the user's choice and never
   * picks from it itself.
   */
  listWorkspaceIntelligenceModels(workspaceId: string): Promise<WorkspaceIntelligenceModelOptions> {
    return api.invoke<WorkspaceIntelligenceModelOptions>('list_workspace_intelligence_models', {
      request: { workspaceId },
    });
  }

  /**
   * Binds one model as this workspace's governance model, right now.
   *
   * The user action is the only trigger: nothing binds a model by itself, and no scan, pass or
   * turn selects one. A workspace with a bound model is `intelligent`; one without is `baseline`
   * and learns no rule. Changing the binding needs no confirmation, and the answer carries the
   * scope the host read after the write, so a caller renders that instead of its own request.
   */
  setWorkspaceIntelligenceModel(
    workspaceId: string,
    modelId: string,
  ): Promise<WorkspaceIntelligenceModelSelectionReport> {
    return api.invoke<WorkspaceIntelligenceModelSelectionReport>(
      'set_workspace_intelligence_model',
      { request: { workspaceId, modelId } },
    );
  }

  /**
   * Clears the bound governance model, returning the workspace to the baseline tier.
   *
   * It withdraws the selection and nothing else: the approved rules this workspace stores stay
   * stored. A workspace with no bound model answers `nothing_selected` and writes nothing, so a
   * caller offers the action only while a model is bound.
   */
  clearWorkspaceIntelligenceModel(
    workspaceId: string,
  ): Promise<WorkspaceIntelligenceModelSelectionReport> {
    return api.invoke<WorkspaceIntelligenceModelSelectionReport>(
      'clear_workspace_intelligence_model',
      { request: { workspaceId } },
    );
  }
}

export const workspaceIntelligenceAPI = new WorkspaceIntelligenceAPI();
