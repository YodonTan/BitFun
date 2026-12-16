import { useEffect, useRef, useState } from 'react';
import { Button, Input, Spinner, StatusPill, captureConfirmationAnchor } from '@openbitfun/ui';
import { confirmDialog } from '@/infrastructure/confirm-dialog';
import { useI18n } from '@/infrastructure/i18n';
import { isLocalSurface, type SurfaceScope } from '@/infrastructure/peer-device/deviceSurface';
import { workspaceIntelligenceAPI, workspaceIntelligenceFailure, workspaceIntelligenceRefusalKind,
  type WorkspaceIntelligenceCandidateDecision,
  type WorkspaceIntelligenceCandidateDecisionKind,
  type WorkspaceIntelligenceOfflineMerge,
  type WorkspaceIntelligenceRefusalKind,
  type WorkspaceIntelligenceRescanReport,
  type WorkspaceIntelligenceRuleCandidate,
  type WorkspaceIntelligenceRuleCandidates,
  type WorkspaceIntelligenceScanReport } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';

/**
 * The learned-rule block of the browsed workspace: scan, rescan, and decide one candidate.
 *
 * The block reads the host's `list_rule_candidates` projection once per activation and never
 * polls. It is the only place in this surface where a candidate becomes a rule, and it holds
 * both halves of that sentence: `Run scan` records what a pass proposed, `Rescan` discards the
 * learning progress alone, and every listed candidate carries the one decision gate. Nothing
 * here injects, publishes or applies a rule beyond the decision the user presses, and no rule
 * text, prompt, answer or path this build did not receive is ever rendered.
 *
 * A pass reports what it could do, not only its overall code. Two of its answers are told apart
 * rather than folded together: a Session whose source the pass could not read consistently is a
 * read failure (`session_source_inconsistent`, with the count and the code the host named), while
 * a Session that stores no turn at all is an idle workspace and not an error, which is why the
 * second line speaks only when that is the whole story of the pass. Neither line is an alert, and
 * neither stops the rules already in force: only the switch decides whether they are injected.
 *
 * A third answer says what the admission gate did with the rows the pass read: how many Sessions
 * it really read, how many rows the gates refused, and the gate codes with their counts, so a pass
 * that read turns but learned nothing explains itself instead of reporting a blanket "nothing to
 * read". Those codes are chips rather than part of the sentence, so a gate code a newer host adds
 * still shows as its own text, and the admitted-but-unattributed rows have their own quiet line.
 *
 * The pass's Session counters are three facts and are never folded into one. `listed` is what the
 * scope attributed to this workspace, `read` is how many Sessions really produced a page, and
 * `settled` is how many advanced; only `read` may fall back, and only when a host built before the
 * distinction existed sends no value for it. A Session left pending is a fourth state: this pass did
 * not settle it and left it for the next one, which is neither an idle Session nor a Session it did
 * not read, so it gets its own line and keeps the idle sentence back. An item excluded
 * whole for its own length is likewise its own count instead of a gate refusal, because the gates
 * never saw it — which is why a `no_learnable_input` pass that refused no row is read with the
 * neutral sentence rather than one naming a refusal that did not happen.
 *
 * The three decisions are not interchangeable, so they are not offered in the same place: an
 * approval makes a proposal effective, a rejection keeps a proposal out for good, and a revoke
 * withdraws an approval that already made a rule effective. Only a revoke removes a rule from
 * force, which is why the revoke sits on the effective rows alone, behind a confirmation that
 * names the rule it takes out of force, and why no line of this block renders a revoke as a
 * rejection. A duplicate verdict never takes an approved rule out of force either: it retires a
 * *proposal*, which is a different statement and is rendered as one.
 *
 * No state is optimistic. A decision reads the list again instead of moving its own row, so a
 * candidate leaves `pending` only when the host stops listing it, and the block says a rule is in
 * force only when the decision's own `effective` field says so. The listing's four parts are
 * rendered as four groups and never merged: `pending` is what a human may decide, `effective` is
 * what is in force, `retired` holds proposals a verdict keeps out of force — still proposals, so
 * they are listed with the reason they are not in force instead of being painted as rules — and
 * `revoked` is the read-only history of what a human withdrew. A withdrawal therefore moves a row
 * out of `effective` and into that last group, which is why the decision line, not a row, is what
 * reports the moment it happened.
 *
 * In-flight work is partitioned by workspace. A pass runs inside the host and this build cannot
 * cancel one, so each workspace holds at most one action of its own: browsing another project is
 * never blocked by this one's pass, coming back to a workspace whose pass is still running sends
 * nothing a second time, and a late answer or `finally` of an older action never paints into or
 * releases another workspace's. A transport deadline that elapses is reported as what it is - the
 * frontend stopped waiting and cancelled nothing - and the host's `scope_busy` answer reads as its
 * own sentence on every path that can meet it.
 *
 * The offline merge is the one action here that applies more than the row it names, so it is
 * user-triggered only and reports what it did: it applies the proposals the semantic check found
 * clearly new, leaves every other proposal a proposal with the reason that kept it out, and never
 * removes an approved rule. Pressing that button is the user's authorization for the whole batch,
 * which the block states next to the control before anything is pressed: a proposal the check proves
 * conflicts with nothing and restates no rule in force takes effect at once, while a conflict, a
 * restatement and anything the check could not decide stay pending proposals a human still approves
 * or rejects. No read, pass, activation or workspace switch authorizes a batch - this build runs no
 * merge that nobody pressed - so an unattended run can never put an unapproved proposal in force.
 * The rollback is reachable from the merge result row — only while that
 * answer states an applied batch, because a refused or failed merge applied nothing — and from every
 * row that names a merge which still has a rule in force right now — an effective rule or a proposal
 * that merge kept — because a merge id is the host's own fact and not a memory of this session. It
 * always confirms with the merge id and the number of rules still in force for that merge, and a
 * merge with nothing in force (it applied nothing, or everything it applied was withdrawn since)
 * offers no undo at all. Both answers refetch the listing, so no rule is claimed to be in force
 * before the host lists it.
 *
 * A merge the store or the control fence refuses is a review refusal, not a fault: the check's
 * verdicts describe a state the document no longer holds (a candidate recorded, approved, rejected,
 * withdrawn or merged meanwhile) or the governance model changed while it answered, so the whole
 * batch is refused, nothing is applied, no candidate is removed, and the answer names which of those
 * happened. Those codes are stated in their own sentences for the same reason the result codes are,
 * and an unknown one keeps the generic sentence with its raw code.
 *
 * The last group is the withdrawn ones: a revoke is terminal, so those rows are read-only history
 * that states the revision the withdrawal was recorded at and says how a rule comes back - by
 * writing a new candidate and approving it - instead of offering a revive this surface cannot
 * honour.
 *
 * Two refusal codes are product states rather than faults: `remote_workspace_unsupported` (this
 * build cannot govern a workspace that lives elsewhere) and `scope_not_intelligent` (the
 * workspace holds no learning scope) are rendered as plain lines, never as a failure alert and
 * never with the transport's own text. Every other code keeps the block's failure rendering,
 * which shows the stable code and keeps the transport message inside its technical details.
 *
 * Injection and learning are two thresholds, and the block says so. The switch alone decides
 * whether rules are injected: `off` injects nothing, while a baseline workspace (on, no
 * governance model) injects exactly like an intelligent one. Learning is the narrower gate:
 * a scan, a rescan and a merge need the intelligent tier, so a baseline row offers none of them
 * and says instead that AI learning is unavailable while the rules in force still are.
 *
 * A rule a human writes is the one path that needs no model at all: the user types it, the write
 * approves it, and it is in force immediately. That is why the composer stays usable while
 * learning is unavailable, why its rows say "written by you" rather than naming a model, and why
 * a refusal there (`blank_rule`, `rule_too_long`, `human_rule_limit_reached`, `scope_off`) is an
 * answer about the write instead of a failure of the block.
 *
 * All seven rule commands are `Unsupported` / `OperatorOnly` in the Product Operation Registry, so
 * the block is gated on the local surface: under a Peer surface it renders the localized
 * unsupported line without issuing a call that host would refuse, and it never falls back to this
 * computer's candidates. A remote workspace is refused for the same reason, so the block says that
 * once instead of paying a round trip per read.
 */
type Snapshot =
  | { status: 'loading' }
  | { status: 'refused'; code: string }
  | { status: 'failed'; kind: WorkspaceIntelligenceRefusalKind; reason: string; message: string | null }
  | { status: 'ready'; candidates: WorkspaceIntelligenceRuleCandidates };

/** The answer of the last action this block sent, whichever action it was. */
type Outcome =
  | { kind: 'scan'; report: WorkspaceIntelligenceScanReport }
  | { kind: 'rescan'; report: WorkspaceIntelligenceRescanReport }
  | { kind: 'decision'; decision: WorkspaceIntelligenceCandidateDecision }
  | { kind: 'offlineMerge'; merge: WorkspaceIntelligenceOfflineMerge }
  | { kind: 'refused'; code: string }
  | { kind: 'failed'; code: string; reason: string; message: string | null };

/**
 * The one decision this block is sending, so only its own button carries the spinner.
 */
interface Deciding {
  candidateId: string;
  decision: WorkspaceIntelligenceCandidateDecisionKind;
}

/**
 * One workspace's in-flight action.
 *
 * `token` identifies the action that started the entry, so a late answer of an older action can
 * neither paint nor release a newer one, and `active` is false while the action still waits for its
 * confirmation: the workspace is busy and sends nothing else, but no row claims an answer is on its
 * way yet.
 */
interface Flight {
  kind: 'scan' | 'rescan' | 'merge' | 'rollback' | 'decide' | 'add';
  token: number;
  active: boolean;
  candidateId?: string;
  decision?: WorkspaceIntelligenceCandidateDecisionKind;
}

/**
 * The two refusal codes that are product states, and the sentence each one answers.
 *
 * `remote_workspace_unsupported` is this build's own answer for a workspace the host does not
 * govern because it lives on another machine. `scope_not_intelligent` is the code an off *or*
 * a baseline workspace answers, and the two are different situations: an off workspace has
 * nothing running, while a baseline workspace is enabled and simply has no governance model
 * selected yet. That one code therefore reads its sentence from the tier the section read
 * ({@link refusalKey}), and the neutral wording here is only what a tier this build does not
 * know falls back to. Neither code is a fault of the call, so neither reaches an alert, and
 * every other code keeps the failure rendering that names its stable code.
 */
const PLAIN_REFUSAL_KEYS: Record<string, string> = {
  remote_workspace_unsupported: 'intelligence.rules.refusal.remote_workspace_unsupported',
  scope_not_intelligent: 'intelligence.rules.refusal.scope_not_intelligent',
  // Only a pass of this very workspace holds this scope's registration in the host, so `scope_busy`
  // means this project's own pass is running and the host answered without touching anything. That
  // is a state of this project, not a fault of the call.
  scope_busy: 'intelligence.rules.refusal.scope_busy',
};

/** The transport's own code for a request deadline that elapsed while the host kept running. */
const TRANSPORT_TIMEOUT_CODE = 'REQUEST_TIMEOUT';

/**
 * The host's own answer to a command that reaches it while it drains, and the sentence this surface
 * already shows for it.
 *
 * A scan, a rescan, a model write and a rule a human writes all take this scope's registration in
 * the host, so a draining host answers each of them with this code. The sentence is the one the
 * section already shows for a stopping host: nothing was written, and the useful answer is to try
 * again after the app restarts.
 */
const HOST_STOPPING_CODE = 'stopping';
const HOST_STOPPING_KEY = 'intelligence.disable.notice.hostStopping';

/**
 * The answer items the host excluded whole for their own length, or `null` when it reported none.
 *
 * The host's report carries `answersExcluded` beside `promptsExcluded`, but this build's own report
 * type predates that field, so it is read as an optional number rather than assumed: a host that
 * sends no such field reads as "not reported" instead of as a fabricated zero, and the sentence
 * that speaks about answer items therefore only speaks when the host did.
 */
function excludedAnswersOf(report: WorkspaceIntelligenceScanReport | undefined): number | null {
  const value = (report as { answersExcluded?: unknown } | undefined)?.answersExcluded;
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

/** The two tiers `scope_not_intelligent` covers, each with its own sentence. */
const NOT_INTELLIGENT_KEYS: Record<string, string> = {
  off: 'intelligence.rules.refusal.scope_not_intelligent_off',
  baseline: 'intelligence.rules.refusal.scope_not_intelligent_baseline',
};

/**
 * The sentence one plain refusal answers.
 *
 * `tier` is the scope tier the section read, and it is what separates "not enabled" from
 * "enabled but no model selected". A tier outside the table is not guessed: the neutral
 * sentence states the shared part and no cause.
 */
function refusalKey(code: string, tier: string | undefined): string {
  if (code === 'scope_not_intelligent' && tier !== undefined && NOT_INTELLIGENT_KEYS[tier]) {
    return NOT_INTELLIGENT_KEYS[tier];
  }
  return PLAIN_REFUSAL_KEYS[code];
}

/**
 * The scan and rescan codes this build spells. A code outside this table — a generator or
 * resolver code a newer host answers — stays its raw text instead of being folded into a
 * sentence it does not mean, and `partial_reset(<store code>)` never matches a key at all.
 */
const CODE_KEYS: Record<string, string> = {
  generated: 'intelligence.rules.code.generated',
  no_candidates: 'intelligence.rules.code.no_candidates',
  no_input: 'intelligence.rules.code.no_input',
  no_learnable_input: 'intelligence.rules.code.no_learnable_input',
  // The pass's three deferral codes: a bound deferred the pages, the merged batch would have
  // deferred admitted input, or input was left that this pass could not take. Every one of them sent
  // nothing and settled nothing, so one sentence states the shared fact.
  budget_deferred: 'intelligence.rules.code.deferred',
  batch_deferred: 'intelligence.rules.code.deferred',
  scan_deferred: 'intelligence.rules.code.deferred',
  session_source_inconsistent: 'intelligence.rules.code.session_source_inconsistent',
  model_unresolvable: 'intelligence.rules.code.model_unresolvable',
  scope_busy: 'intelligence.rules.code.scope_busy',
  scope_not_intelligent: 'intelligence.rules.code.scope_not_intelligent',
  // A draining host refused the pass before it read anything.
  [HOST_STOPPING_CODE]: HOST_STOPPING_KEY,
  invalid_reply: 'intelligence.rules.code.invalid_reply',
  store_refused: 'intelligence.rules.code.store_refused',
  reset: 'intelligence.rules.code.reset',
  already_reset: 'intelligence.rules.code.already_reset',
};

/**
 * The decision codes this build spells, one sentence each.
 *
 * `approved` is answered before this table because its wording depends on the effective set the
 * host read: only that field may say a rule is in force. Every other code says what happened to
 * the candidate and, for the store's own refusals, that nothing was written.
 */
const DECISION_CODE_KEYS: Record<string, string> = {
  rejected: 'intelligence.rules.decision.rejected',
  revoked: 'intelligence.rules.decision.revoked',
  already_decided: 'intelligence.rules.decision.alreadyDecided',
  candidate_not_found: 'intelligence.rules.decision.candidateNotFound',
  decision_conflict: 'intelligence.rules.decision.decisionConflict',
  duplicate_candidate_conflict: 'intelligence.rules.decision.duplicateCandidateConflict',
  // An approval is refused when another rule with this exact text is already in force. The candidate
  // keeps its state, so the sentence says the proposal is still a proposal a human may reject.
  duplicate_rule_text: 'intelligence.rules.decision.duplicateRuleText',
};

/**
 * The merge and rollback codes this build spells.
 *
 * Every one of them is an answer, not an error: a merge that found nothing to apply, a merge the
 * store already recorded and a rollback that had nothing left to withdraw all carry their own
 * code, so they are rendered as results and never as a failure. A code outside this table stays
 * its raw text inside one generic sentence.
 */
const MERGE_CODE_KEYS: Record<string, string> = {
  merged: 'intelligence.rules.merge.code.merged',
  // This project's own pass is running, so the host answered without applying anything.
  scope_busy: 'intelligence.rules.merge.code.scope_busy',
  nothing_applied: 'intelligence.rules.merge.code.nothing_applied',
  already_merged: 'intelligence.rules.merge.code.already_merged',
  no_pending_candidates: 'intelligence.rules.merge.code.no_pending_candidates',
  rolled_back: 'intelligence.rules.merge.code.rolled_back',
  already_rolled_back: 'intelligence.rules.merge.code.already_rolled_back',
  merge_not_found: 'intelligence.rules.merge.code.merge_not_found',
  rollback_not_allowed: 'intelligence.rules.merge.code.rollback_not_allowed',
  generation_timeout: 'intelligence.rules.merge.code.generation_timeout',
  provider_failed: 'intelligence.rules.merge.code.provider_failed',
  unusable_reply: 'intelligence.rules.merge.code.unusable_reply',
  // A merge whose applied batch would make one rule text effective twice is refused whole: it wrote
  // nothing, so the proposals it named are still proposals.
  duplicate_rule_text: 'intelligence.rules.merge.code.duplicate_rule_text',
  // The review refusals: the classification made its verdicts against a state, and the write found a
  // different one. Every one of them applied nothing and removed no candidate, which is why the
  // sentence says so and why none of them offers an undo.
  source_revision_changed: 'intelligence.rules.merge.code.source_revision_changed',
  control_generation_conflict: 'intelligence.rules.merge.code.control_generation_conflict',
  decision_conflict: 'intelligence.rules.merge.code.decision_conflict',
  unknown_candidate: 'intelligence.rules.merge.code.unknown_candidate',
  plan_conflict: 'intelligence.rules.merge.code.plan_conflict',
  merge_id_conflict: 'intelligence.rules.merge.code.merge_id_conflict',
  record_too_large: 'intelligence.rules.merge.code.record_too_large',
};

/**
 * The only merge answers that name a merge a rollback could withdraw.
 *
 * An answer that says a batch was applied is the one statement that a merge is in force for some
 * rules; a replay states the same about a merge already recorded. Every other answer either applied
 * nothing (a refusal, a failure, `nothing_applied`) or has already been undone, so offering an undo
 * there would promise a withdrawal the host has nothing to withdraw for. The test is positive on
 * purpose: a code this build does not know keeps no control rather than promising an undo it cannot
 * substantiate.
 */
const UNDOABLE_MERGE_CODES = new Set(['merged', 'already_merged']);

/**
 * The two answers that describe an already-recorded merge rather than work this call did.
 *
 * Their counts are the stored merge's own numbers, so the block says so instead of leaving a user
 * to read them as "this call applied that many rules again".
 */
const REPLAYED_MERGE_CODES = new Set(['already_merged', 'already_rolled_back']);

/** Where one stored candidate came from, as the two kinds this build records. */
const SOURCE_KIND_KEYS: Record<string, string> = {
  prompt: 'intelligence.rules.sourceKind.prompt',
  answer: 'intelligence.rules.sourceKind.answer',
};

/**
 * Who wrote one stored rule, as the two origins this build records.
 *
 * A host built before humans could write rules sends no origin at all, and that absence means the
 * AI learned the rule: it is folded into `ai` here rather than becoming a third state a surface
 * would have to explain.
 */
const ORIGIN_KEYS: Record<string, string> = {
  human: 'intelligence.rules.origin.human',
  ai: 'intelligence.rules.origin.ai',
};

/**
 * The answers one human-rule write may give when it wrote nothing, one sentence each.
 *
 * Every one is an answer about the write rather than a fault of the block, so it reads as an
 * inline line with its stable code beside it and the list of rules stays exactly as it was. A
 * code outside this table keeps the block's failure rendering.
 */
const HUMAN_ANSWER_KEYS: Record<string, string> = {
  rule_too_long: 'intelligence.rules.human.tooLong',
  human_rule_limit_reached: 'intelligence.rules.human.limitReached',
  // One rule text is effective once per scope, whatever proposed it, so a human write of a text that
  // is already in force is refused instead of becoming a second effective copy of that rule.
  duplicate_rule_text: 'intelligence.rules.human.duplicate',
  scope_off: 'intelligence.rules.human.off',
  // This project's own pass is running, so the write was refused before anything was stored.
  scope_busy: 'intelligence.rules.human.busy',
  // A draining host refused the write before anything was stored.
  [HOST_STOPPING_CODE]: HOST_STOPPING_KEY,
};

/** The one answer that says the write landed, which is the only one carrying a rule. */
const HUMAN_ADDED_CODE = 'rule_added';

/**
 * The verdict codes this build spells, one sentence each.
 *
 * A verdict is the classifier's own reason for keeping a proposal out of force. A code outside
 * this table stays its raw text, so a newer classifier's verdict is still shown instead of the
 * row being dropped or the reason being swallowed.
 */
const REASON_KEYS: Record<string, string> = {
  duplicate_of: 'intelligence.rules.reason.duplicate_of',
  equivalent_to: 'intelligence.rules.reason.equivalent_to',
  conflicts_with: 'intelligence.rules.reason.conflicts_with',
  unclassified: 'intelligence.rules.reason.unclassified',
};

export function WorkspaceIntelligenceRules({ workspaceId, scope, isActive, tier, degraded = false,
  remote = false }: {
  workspaceId: string; scope: SurfaceScope; isActive: boolean;
  /**
   * The tier the section read for this workspace, when it has one. Two things depend on it: the
   * `scope_not_intelligent` sentence (an off scope and a baseline scope answer that same code for
   * two different reasons, and the block says which one applies instead of folding both into
   * "turn it on"), and whether the learning actions are offered at all, because learning needs the
   * intelligent tier while injection does not. A host that reports a tier this build does not
   * know, or a caller that has none, keeps the learning actions and the neutral sentence.
   */
  tier?: string;
  /**
   * Whether the host latched this scope as degraded: the bound governance model does not resolve.
   * It says nothing about the rules in force, which is exactly the distinction the block draws.
   */
  degraded?: boolean;
  /**
   * Whether this workspace lives on another machine. Every rule command is refused for it, so the
   * block states that once and reads nothing instead of issuing calls that can only come back
   * refused.
   */
  remote?: boolean;
}) {
  const { t, formatNumber } = useI18n('scenes/project-resources');
  const [snapshot, setSnapshot] = useState<Snapshot>({ status: 'loading' });
  const [outcome, setOutcome] = useState<Outcome | null>(null);
  const [rolledBackIds, setRolledBackIds] = useState<string[]>([]);
  // One in-flight action per workspace. Browsing another project is never blocked by this one's
  // pass, and this one's own item is never submitted twice - not when the user browses A -> B -> A,
  // and not when this block is mounted again while the host is still running it. Every entry
  // carries the token that started it, so a late answer of an older action can neither paint nor
  // release a newer one, and no `finally` of one workspace ever touches another workspace's entry.
  const [flights, setFlights] = useState<Record<string, Flight>>({});
  const flightsRef = useRef<Record<string, Flight>>({});
  const nextToken = useRef(0);
  // The human-rule composer: the text being typed, the last answer its write gave, and the rules
  // this block's own writes produced. Those rows are the host's answer, not a local guess, so they
  // are shown until the listing it re-reads carries them.
  const [draft, setDraft] = useState('');
  const [humanAnswer, setHumanAnswer] = useState<string | null>(null);
  const [humanRules, setHumanRules] = useState<WorkspaceIntelligenceRuleCandidate[]>([]);
  const [revision, setRevision] = useState(0);
  const generation = useRef(0);
  const mounted = useRef(true);
  const latest = useRef({ isActive, scope, workspaceId });
  latest.current = { isActive, scope, workspaceId };
  const local = isLocalSurface(scope.surfaceId);
  // What this workspace is waiting for, and whether the answer is the one it is waiting for: an
  // action still sitting in its confirmation is in flight without showing a spinner.
  const flight = flights[workspaceId];
  const busy = flight !== undefined;
  const scanning = flight?.kind === 'scan' && flight.active;
  const rescanner = flight?.kind === 'rescan' && flight.active;
  const merging = flight?.kind === 'merge' && flight.active;
  const rollingBack = flight?.kind === 'rollback' && flight.active;
  const adding = flight?.kind === 'add' && flight.active;
  const deciding: Deciding | null = flight?.kind === 'decide' && flight.active && flight.candidateId
    ? { candidateId: flight.candidateId, decision: flight.decision as WorkspaceIntelligenceCandidateDecisionKind }
    : null;

  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);

  /** Starts one action for this workspace, or returns null while its own item is still running. */
  const begin = (kind: Flight['kind'], started: Partial<Flight> = {}): Flight | null => {
    if (flightsRef.current[workspaceId]) return null;
    const token = nextToken.current + 1;
    nextToken.current = token;
    const own: Flight = { kind, token, active: true, ...started };
    const next = { ...flightsRef.current, [workspaceId]: own };
    flightsRef.current = next;
    setFlights(next);
    return own;
  };
  /** Marks the started action as the one whose answer is awaited, once its confirmation was given. */
  const mark = (own: Flight, change: Partial<Flight>) => {
    if (!mounted.current || flightsRef.current[workspaceId]?.token !== own.token) return;
    const next = { ...flightsRef.current, [workspaceId]: { ...own, ...change } };
    flightsRef.current = next;
    setFlights(next);
  };
  /** Releases exactly the action that started it; a newer item and every other workspace stay. */
  const end = (own: Flight) => {
    if (flightsRef.current[workspaceId]?.token !== own.token) return;
    const next = { ...flightsRef.current };
    delete next[workspaceId];
    flightsRef.current = next;
    if (mounted.current) setFlights(next);
  };

  // A report describes one workspace's pass, so browsing another project starts this block
  // without the previous project's answer or its undo history. A rule one workspace's user wrote
  // belongs to that workspace, so it starts over with it as well.
  useEffect(() => {
    setOutcome(null);
    setRolledBackIds([]);
    setDraft('');
    setHumanAnswer(null);
    setHumanRules([]);
  }, [workspaceId]);

  const stillCurrent = () => mounted.current && latest.current.isActive
    && latest.current.scope.isCurrent() && latest.current.workspaceId === workspaceId;

  useEffect(() => {
    const order = generation.current + 1;
    generation.current = order;
    // Every rule command is local-only, and a remote workspace is refused by every one of them,
    // so a refused call is never issued: a host that answers a peer surface, or that does not own
    // this workspace, is not a source of this computer's candidates.
    if (!isActive || !local || remote) return;
    const current = () => order === generation.current && scope.isCurrent();
    setSnapshot({ status: 'loading' });
    void (async () => {
      try {
        const candidates = await workspaceIntelligenceAPI.listRuleCandidates(workspaceId);
        if (!current()) return;
        setSnapshot({ status: 'ready', candidates });
      } catch (error) {
        if (!current()) return;
        const failure = workspaceIntelligenceFailure(error);
        if (PLAIN_REFUSAL_KEYS[failure.code]) {
          setSnapshot({ status: 'refused', code: failure.code });
          return;
        }
        setSnapshot({
          status: 'failed',
          kind: workspaceIntelligenceRefusalKind(failure),
          reason: failure.detail ? `${failure.code}: ${failure.detail}` : failure.code,
          message: failure.message,
        });
      }
    })();
    return () => { generation.current = order + 1; };
  }, [isActive, local, scope, workspaceId, revision, tier, remote]);

  const reload = () => setRevision(value => value + 1);

  // One answer for both actions: a product-state refusal keeps its own line, and every other
  // rejection keeps the stable code plus its technical details.
  const classify = (error: unknown): Outcome => {
    const failure = workspaceIntelligenceFailure(error);
    if (PLAIN_REFUSAL_KEYS[failure.code]) return { kind: 'refused', code: failure.code };
    return {
      kind: 'failed',
      code: failure.code,
      reason: failure.detail ? `${failure.code}: ${failure.detail}` : failure.code,
      message: failure.message,
    };
  };

  const scan = async () => {
    if (!stillCurrent() || !local) return;
    const own = begin('scan');
    if (!own) return;
    setOutcome(null);
    try {
      const report = await workspaceIntelligenceAPI.scanRules(workspaceId);
      if (!stillCurrent()) return;
      setOutcome({ kind: 'scan', report });
      // A pass records candidates, so the list is read again instead of assuming the scan
      // changed nothing. The rows this block paints are only ever the host's own projection.
      reload();
    } catch (error) {
      if (!stillCurrent()) return;
      setOutcome(classify(error));
    } finally {
      end(own);
    }
  };

  // A rescan is a reset, not a pass that calls the model: it discards the learning progress the two
  // stores remember, starts no scan, resolves no model and learns nothing itself - the next scan is
  // what reads the input again. It is still one write this build cannot cancel, so it holds this
  // workspace's item exactly as a scan does.
  const rescan = async () => {
    if (!stillCurrent() || !local) return;
    const own = begin('rescan');
    if (!own) return;
    setOutcome(null);
    try {
      const report = await workspaceIntelligenceAPI.rescanRules(workspaceId);
      if (!stillCurrent()) return;
      // A rescan keeps the approved rules and the pending candidates, so the list it did not
      // change is deliberately not read again: only the progress this report describes moved.
      setOutcome({ kind: 'rescan', report });
    } catch (error) {
      if (!stillCurrent()) return;
      setOutcome(classify(error));
    } finally {
      end(own);
    }
  };

  const decide = async (candidate: WorkspaceIntelligenceRuleCandidate,    decision: WorkspaceIntelligenceCandidateDecisionKind, trigger?: HTMLElement) => {
    if (!stillCurrent() || !local) return;
    // A revoke confirms first, so its item starts as an in-flight action whose answer is not
    // awaited yet: this workspace sends nothing else, and the row's spinner appears only once the
    // confirmation was accepted. An approval and a rejection have nothing to confirm.
    const own = begin('decide', decision === 'revoke'
      ? { active: false }
      : { candidateId: candidate.candidateId, decision });
    if (!own) return;
    try {
      if (decision === 'revoke') {
        // A revoke takes a rule that is in force out of force, so it confirms first through the
        // shared dialog the project's other destructive actions use, anchored on the control
        // that opened it, and the confirmation names the rule it withdraws.
        const confirmed = await confirmDialog({
          anchor: captureConfirmationAnchor(trigger),
          title: t('intelligence.rules.revokeTitle'),
          message: t('intelligence.rules.revokeMessage', { rule: candidate.ruleText }),
          type: 'warning',
          confirmDanger: true,
          confirmText: t('intelligence.rules.revokeConfirm'),
        });
        // Dismissing the confirmation sends nothing, so no decision line appears either.
        if (!confirmed || !stillCurrent()) return;
        mark(own, { active: true, candidateId: candidate.candidateId, decision });
      }
      setOutcome(null);
      const settled = await workspaceIntelligenceAPI.decideRuleCandidate(
        workspaceId, candidate.candidateId, decision);
      if (!stillCurrent()) return;
      setOutcome({ kind: 'decision', decision: settled });
      // The answered rule no longer needs the block's own copy: a withdrawal in particular moves it
      // out of force, and the listing this call re-reads is what says so.
      setHumanRules(rows => rows.filter(row => row.candidateId !== settled.candidateId));
      // No optimistic state: the row stays exactly where the last read put it, and the list
      // this decision really changed is the one the host answers next.
      reload();
    } catch (error) {
      if (!stillCurrent()) return;
      setOutcome(classify(error));
    } finally {
      end(own);
    }
  };

  // Writing a rule needs neither a model nor a pass: the user types it and the write approves it,
  // so this is the one action in the block that works while AI learning is unavailable. A blank
  // field is not a submission at all, which is why the button is disabled on it as well as the
  // handler refusing it.
  const addRule = async () => {
    const text = draft.trim();
    if (!stillCurrent() || !local || remote || !text) return;
    const own = begin('add');
    if (!own) return;
    setHumanAnswer(null);
    setOutcome(null);
    try {
      const report = await workspaceIntelligenceAPI.addWorkspaceIntelligenceRule(workspaceId, text);
      if (!stillCurrent()) return;
      setHumanAnswer(report.code);
      if (report.code !== HUMAN_ADDED_CODE) return;
      // The answer carries the stored row, so the block renders the host's own rule while the
      // listing it re-reads below is still on its way. Nothing here approves, publishes or
      // applies anything itself.
      setHumanRules(rows => [...rows.filter(row => row.candidateId !== report.rule.candidateId),
        report.rule]);
      setDraft('');
      reload();
    } catch (error) {
      if (!stillCurrent()) return;
      setOutcome(classify(error));
    } finally {
      end(own);
    }
  };

  const mergePending = async () => {
    if (!stillCurrent() || !local) return;
    const own = begin('merge');
    if (!own) return;
    setOutcome(null);
    try {
      const merge = await workspaceIntelligenceAPI.mergeRuleCandidates(workspaceId);
      if (!stillCurrent()) return;
      setOutcome({ kind: 'offlineMerge', merge });
      // A rollback is an undo the host does not count as a "last merge", so an answer that says
      // this merge is rolled back must also stop this block from offering the undo again.
      if (merge.rolledBack && merge.mergeId) {
        setRolledBackIds(ids => [...new Set([...ids, merge.mergeId])]);
      }
      // A merge makes proposals effective, so the list is read again instead of patched.
      reload();
    } catch (error) {
      if (!stillCurrent()) return;
      setOutcome(classify(error));
    } finally {
      end(own);
    }
  };

  const rollbackMerge = async (mergeId: string, trigger?: HTMLElement) => {
    // The guard is the id itself: an answer that handed out no id names no merge, so there is
    // nothing to undo and no call to make.
    if (!stillCurrent() || !local || !mergeId) return;
    // The confirmation comes first, so the item is in flight before its answer is awaited.
    const own = begin('rollback', { active: false });
    if (!own) return;
    try {
      // A rollback takes rules that are in force out of force, so it confirms first and names the
      // merge and how many rules still in force for it this call withdraws.
      const confirmed = await confirmDialog({
        anchor: captureConfirmationAnchor(trigger),
        title: t('intelligence.rules.merge.rollbackTitle'),
        message: t('intelligence.rules.merge.rollbackMessage', {
          count: formatNumber(approvedRulesOf(mergeId).length),
          mergeId,
        }),
        type: 'warning',
        confirmDanger: true,
        confirmText: t('intelligence.rules.merge.rollbackConfirm'),
      });
      // Dismissing the confirmation sends nothing, so no rollback line appears either.
      if (!confirmed || !stillCurrent()) return;
      mark(own, { active: true });
      // The merge result this rollback is about stays on screen while the call runs: it owns the
      // control that reports the call, and clearing it would take that control away mid-flight.
      const merge = await workspaceIntelligenceAPI.rollbackRuleMerge(workspaceId, mergeId);
      if (!stillCurrent()) return;
      setOutcome({ kind: 'offlineMerge', merge });
      if (merge.rolledBack) setRolledBackIds(ids => [...new Set([...ids, merge.mergeId || mergeId])]);
      reload();
    } catch (error) {
      if (!stillCurrent()) return;
      setOutcome(classify(error));
    } finally {
      end(own);
    }
  };

  // A code this build knows is localized; every other code stays its raw text, and a stored
  // blank still paints one placeholder glyph instead of an empty cell.
  const label = (keys: Record<string, string>, code: string) => {
    const key = keys[code];
    if (key) return t(key);
    return code.trim() ? code : '—';
  };
  // A merge answer carries candidate ids only, so the block names the rule text of every id the
  // listing it holds still knows and keeps the id for the ones it does not.
  const listed = snapshot.status === 'ready'
    ? [...snapshot.candidates.pending, ...snapshot.candidates.effective, ...snapshot.candidates.retired]
    : [];
  const ruleTextOf = (candidateId: string) => listed.find(row => row.candidateId === candidateId)?.ruleText
    ?? candidateId;
  // What rolling one merge back would withdraw are the rules in force that name it, which is the
  // host's own last-merge map rather than a merge answer this block remembers.
  const approvedRulesOf = (mergeId: string) => snapshot.status === 'ready'
    ? snapshot.candidates.effective.filter(row => row.lastMergeId === mergeId)
    : [];
  // An empty id names no merge, and an id this block saw rolled back is already undone: neither
  // offers an undo, so no row and no result line ever sends one.
  const mergeSpent = (mergeId: string | null | undefined) => !mergeId || rolledBackIds.includes(mergeId);
  // An undo is worth offering only while the merge still has a rule in force: a merge that applied
  // nothing, or whose rules were all withdrawn since, would withdraw nothing and the host would
  // write a no-op undo. Listing rows are only painted from a ready snapshot, so this reads the
  // same effective set the confirmation counts.
  const canUndoMerge = (mergeId: string | null | undefined) =>
    !!mergeId && !rolledBackIds.includes(mergeId) && approvedRulesOf(mergeId).length > 0;
  // A host built before the withdrawn group existed sends no list at all, which renders as "no
  // withdrawals reported" instead of an invented row.
  const revokedRows = snapshot.status === 'ready' ? snapshot.candidates.revoked ?? [] : [];
  // The rules in force are the host's own list plus the rows this block's writes produced and the
  // listing has not carried yet; a row the listing already names is rendered once.
  const listedEffective = snapshot.status === 'ready' ? snapshot.candidates.effective : [];
  const effectiveRows = [...listedEffective, ...humanRules.filter(
    added => !listedEffective.some(row => row.candidateId === added.candidateId))];
  const originOf = (candidate: WorkspaceIntelligenceRuleCandidate) => candidate.origin ?? 'ai';
  // Learning is the narrower threshold: it needs the intelligent tier, while injection follows the
  // switch alone. A tier this build does not know keeps the learning actions, because the host
  // answers the truth about its own scope.
  const learningAvailable = tier !== 'baseline';
  // AI learning is unavailable for three reasons a user cannot tell apart from the outside: no
  // governance model is selected (the tier says baseline, or the host answers the learning-scope
  // refusal for a tier this build read differently), the bound one stopped resolving, or the last
  // pass could not resolve a model. None of them stops a rule that is already in force, which is
  // why this line pairs the fact with the rules that still are. A pass that fails in the provider
  // or its timeout is deliberately not listed here: that is one attempt going wrong, not learning
  // being unavailable, and the pass line already names it.
  const learningScopeRefused =
    (snapshot.status === 'refused' && snapshot.code === 'scope_not_intelligent')
    || (outcome?.kind === 'refused' && outcome.code === 'scope_not_intelligent');
  const governanceFailure = learningScopeRefused
    || (outcome?.kind === 'failed' && outcome.code === 'model_unresolvable')
    || (outcome?.kind === 'scan' && outcome.report.code === 'model_unresolvable');
  const aiUnavailable = tier !== 'off' && (tier === 'baseline' || degraded || governanceFailure);
  // What a pass could not read at all is reported beside its own facts instead of inside them, so
  // a report from a host that sends neither field renders exactly as it always did.
  const scanReport = outcome?.kind === 'scan' ? outcome.report : undefined;
  const inconsistentSessions = scanReport?.sessionsInconsistent ?? 0;
  const idleSessions = scanReport?.sessionsWithoutTurns ?? 0;
  // A code the host names for its own sources is shown as it came: the one this build spells is
  // localized in the facts row, and a code from a newer host keeps its raw text.
  const sourceCodes = scanReport?.sourceCodes ?? [];
  // Three Session counters are three different facts, so they are shown as three instead of being
  // folded into one "read" number. `listed` is how many Sessions the scope attributed to this
  // workspace, `read` is how many of them really produced a page - their rows may still be refused
  // or excluded, and that difference is exactly what `no_learnable_input` reports - and `settled`
  // is how many advanced their cursor. Only the middle one falls back: a host built before the
  // distinction sends no `sessionsRead`, so the settled count stands in for it rather than an
  // invented zero.
  const listedSessions = scanReport?.sessionsListed ?? 0;
  const settledSessions = scanReport?.sessionsScanned ?? 0;
  const readSessions = scanReport?.sessionsRead ?? settledSessions;
  // A Session the pass left pending - a bound deferred it, or a read stopped - was not settled by this
  // pass. It is neither "read and refused" nor "idle", and the sentence may not deny a read either: a
  // bound can defer a Session after its page was read, so only the not-settled fact is stated.
  const pendingSessions = scanReport?.sessionsPending ?? 0;
  // An item excluded whole for its own length is not an admission refusal - the gates never saw it -
  // so it is its own counter and its own count, and a host that reports no answer side reads as
  // unreported rather than as zero.
  const excludedPrompts = scanReport?.promptsExcluded ?? 0;
  const excludedAnswers = excludedAnswersOf(scanReport);
  const excludedRows = excludedPrompts + (excludedAnswers ?? 0);
  // What the admission gates did with the rows they saw: how many rows they refused, and which gate
  // codes refused them. A host built before these fields existed sends none of them, which reads as
  // "nothing refused" rather than as an invented count.
  const rejectedRows = scanReport?.promptsRejected ?? 0;
  const unattestedRows = scanReport?.admittedUnattested ?? 0;
  const rejectionCounts = scanReport?.rejectionCounts ?? [];
  // `no_learnable_input` states that the pass read material and learned nothing from it; the gate is
  // only one of the reasons it can answer that. When no row was refused, the loss was the length
  // exclusion, so the neutral sentence is used instead of a gate sentence that would name a refusal
  // which never happened.
  const scanCodeLabel = (report: WorkspaceIntelligenceScanReport) =>
    report.code === 'no_learnable_input' && (report.promptsRejected ?? 0) === 0
      ? t('intelligence.rules.code.no_learnable_input_neutral')
      : label(CODE_KEYS, report.code);
  // The idle-Session line explains an empty pass, so it only speaks when that is the whole story:
  // nothing read, nothing sent, nothing proposed, no source the pass could not read, no row it
  // read only to refuse, and no Session a bound left for a later pass. A pass whose read rows were
  // all refused has its own line saying why, and calling the Sessions idle beside it would
  // contradict that.
  const emptyPass = !!scanReport && scanReport.candidates === 0 && scanReport.promptsSent === 0
    && scanReport.answersSent === 0;
  const quietIdleSessions = idleSessions > 0 && emptyPass && inconsistentSessions === 0
    && rejectedRows === 0 && pendingSessions === 0 && scanReport?.code !== 'no_learnable_input';
  const failure = snapshot.status === 'failed' ? snapshot : undefined;
  const refused = snapshot.status === 'refused' ? snapshot : undefined;
  return <div className="project-intelligence__entries" data-intelligence-part="rules"
    aria-label={t('intelligence.rules.title')}
    aria-busy={busy || snapshot.status === 'loading'}>
    <h3 className="project-intelligence__entries-title">{t('intelligence.rules.title')}</h3>
    {!local && <p className="project-intelligence__status" role="status" data-intelligence-part="rulesUnsupportedRemote">
      {t('intelligence.unsupportedRemote')}
    </p>}
    {local && remote && <>
      {/* A remote workspace is refused by every command here, so the block says it once with the
          code instead of paying a round trip per read that can only come back refused. */}
      <p className="project-intelligence__status" role="status" data-intelligence-part="rulesRemoteUnsupported"
        data-refusal-code="remote_workspace_unsupported">
        <span>{t('intelligence.rules.refusal.remote_workspace_unsupported')}</span>
        <code className="project-intelligence__code">remote_workspace_unsupported</code>
      </p>
    </>}
    {local && !remote && <>
      <p className="project-intelligence__empty" data-intelligence-part="rulesDescription">
        {t('intelligence.rules.description')}
      </p>
      {/* The subtitle slot states the explicit-action fact: a rule is learned only when a human
          runs a pass, and it is in force only after a human approves it. Nothing here may imply a
          schedule, an idle pass, a pass on open, or a pass while the user works. */}
      <p className="project-intelligence__empty" data-intelligence-part="rulesNoBackgroundLearning">
        {t('intelligence.rules.noBackgroundLearning')}
      </p>
      {/* Learning and injection are two thresholds: this line names the one that is missing and
          the rules that keep working without it, so the block never reads as "nothing works". */}
      {aiUnavailable && <p className="project-intelligence__status" role="status"
        data-intelligence-part="aiUnavailable">
        {t('intelligence.rules.aiUnavailable')}
      </p>}
      {learningAvailable && <>
        <div className="project-intelligence__status">
          <Button variant="primary" size="sm" loading={scanning} disabled={busy}
            data-intelligence-part="scan" onClick={() => void scan()}>{t('intelligence.rules.scan')}</Button>
          <Button variant="secondary" size="sm" loading={rescanner} disabled={busy}
            data-intelligence-part="rescan" onClick={() => void rescan()}>{t('intelligence.rules.rescan')}</Button>
        </div>
        <p className="project-intelligence__empty" data-intelligence-part="rescanHint">
          {t('intelligence.rules.rescanHint')}
        </p>
      </>}
      {/* The composer: one field, one submit, and no model anywhere behind it. It stays available
          while learning is unavailable because a written rule needs nothing else to take effect. */}
      <div className="project-intelligence__status" data-intelligence-part="humanRule">
        <Input size="sm" value={draft} disabled={adding}
          aria-label={t('intelligence.rules.human.inputLabel')}
          placeholder={t('intelligence.rules.human.placeholder')}
          onValueChange={setDraft}
          onKeyDown={event => { if (event.key === 'Enter' && draft.trim()) void addRule(); }} />
        <Button variant="primary" size="sm" loading={adding} disabled={busy || !draft.trim()}
          data-intelligence-part="humanAdd" onClick={() => void addRule()}>
          {t('intelligence.rules.human.add')}
        </Button>
      </div>
      <p className="project-intelligence__empty" data-intelligence-part="humanHint">
        {t('intelligence.rules.human.hint')}
      </p>
      {humanAnswer !== null && (humanAnswer === HUMAN_ADDED_CODE
        ? <p className="project-intelligence__status" role="status" data-intelligence-part="humanAnswer"
          data-human-code={humanAnswer}>
          {t('intelligence.rules.human.added')}
        </p>
        : <p className="project-intelligence__status" role="status" data-intelligence-part="humanAnswer"
          data-human-code={humanAnswer}>
          <span>{HUMAN_ANSWER_KEYS[humanAnswer]
            ? t(HUMAN_ANSWER_KEYS[humanAnswer])
            : t('intelligence.rules.human.otherCode', { code: humanAnswer })}</span>
          {/* The stable code stays visible, so a refusal a user reports is traceable. */}
          <code className="project-intelligence__code" data-intelligence-part="humanAnswerCode">
            {humanAnswer}
          </code>
        </p>)}
      {outcome?.kind === 'scan' && <dl className="project-intelligence__facts" data-intelligence-part="scanReport"
        data-scan-code={outcome.report.code}>
        <div><dt>{t('intelligence.rules.scanReport')}</dt>
          <dd><code data-intelligence-part="scanCode">{scanCodeLabel(outcome.report)}</code></dd></div>
        {outcome.report.modelId && <div><dt>{t('intelligence.rules.model')}</dt>
          <dd><code data-intelligence-part="scanModel">{outcome.report.modelId}</code></dd></div>}
        <div><dt>{t('intelligence.rules.sessions')}</dt>
          <dd data-intelligence-part="scanSessions" data-sessions-listed={listedSessions}
            data-sessions-read={readSessions} data-sessions-settled={settledSessions}>
            {t('intelligence.rules.sessionsValue', {
              listed: formatNumber(listedSessions),
              read: formatNumber(readSessions),
              settled: formatNumber(settledSessions),
            })}</dd></div>
        <div><dt>{t('intelligence.rules.prompts')}</dt>
          <dd data-intelligence-part="scanPrompts">{t('intelligence.rules.sentValue', {
            sent: formatNumber(outcome.report.promptsSent),
            examined: formatNumber(outcome.report.promptsExamined),
          })}</dd></div>
        <div><dt>{t('intelligence.rules.answers')}</dt>
          <dd data-intelligence-part="scanAnswers">{t('intelligence.rules.sentValue', {
            sent: formatNumber(outcome.report.answersSent),
            examined: formatNumber(outcome.report.answersExamined),
          })}</dd></div>
        <div><dt>{t('intelligence.rules.candidates')}</dt>
          <dd data-intelligence-part="scanCandidates">{formatNumber(outcome.report.candidates)}</dd></div>
        <div><dt>{t('intelligence.rules.dedupCode')}</dt>
          <dd data-intelligence-part="scanDedupCode">{outcome.report.dedupCode
            ? <code>{outcome.report.dedupCode}</code> : t('intelligence.rules.none')}</dd></div>
        <div><dt>{t('intelligence.rules.releaseCode')}</dt>
          <dd data-intelligence-part="scanReleaseCode">{outcome.report.releaseCode
            ? <code>{outcome.report.releaseCode}</code> : t('intelligence.rules.none')}</dd></div>
        {outcome.report.storeCode && <div><dt>{t('intelligence.rules.storeCode')}</dt>
          <dd><code data-intelligence-part="scanStoreCode">{outcome.report.storeCode}</code></dd></div>}
      </dl>}
      {outcome?.kind === 'scan' && pendingSessions > 0 && <p className="project-intelligence__status"
        role="status" data-intelligence-part="scanPending" data-pending-sessions={pendingSessions}>
        {/* A Session the pass left pending was not settled by this pass and is left for the next one,
            which is the only fact the counters state: a bound can defer a Session whose page was
            already read, so the line says nothing about reading or coverage, and it keeps the counts
            from reading as an idle workspace. */}
        {t('intelligence.rules.sessionsDeferred', { count: formatNumber(pendingSessions) })}
      </p>}
      {outcome?.kind === 'scan' && excludedRows > 0 && <p className="project-intelligence__status"
        role="status" data-intelligence-part="scanExcluded" data-excluded-prompts={excludedPrompts}
        data-excluded-answers={excludedAnswers === null ? 'unreported' : excludedAnswers}>
        {/* Items excluded whole for their own length never reached the gates or the batch, so they
            are counted here rather than inside the refusal line. The answer half only speaks when
            the host reported it. */}
        {excludedAnswers === null
          ? t('intelligence.rules.excludedPrompts', { count: formatNumber(excludedPrompts) })
          : t('intelligence.rules.excluded', {
            prompts: formatNumber(excludedPrompts),
            answers: formatNumber(excludedAnswers),
          })}
      </p>}
      {outcome?.kind === 'scan' && inconsistentSessions > 0 && <p className="project-intelligence__status"
        role="status" data-intelligence-part="scanSourcesInconsistent"
        data-source-codes={sourceCodes.length ? sourceCodes.join(' ') : 'session_source_inconsistent'}>
        {/* What the pass covered nothing from, said as its own line: the code that names it stays
            visible beside the count, and the sentence states that the rules in force are not part
            of what a read could not reach. */}
        <span>{t('intelligence.rules.sourcesInconsistent', {
          count: formatNumber(inconsistentSessions),
        })}</span>
        {(sourceCodes.length ? sourceCodes : ['session_source_inconsistent']).map(code => (
          <code key={code} className="project-intelligence__code" data-intelligence-part="scanSourceCode">
            {code}
          </code>
        ))}
      </p>}
      {outcome?.kind === 'scan' && rejectedRows > 0 && <p className="project-intelligence__status"
        role="status" data-intelligence-part="scanRejected" data-rejected-rows={rejectedRows}>
        {/* What the gate did with the rows the pass read. The sentence carries the two counts and
            the gate codes keep their own chips, so a code a newer host adds can never break it. */}
        <span>{t('intelligence.rules.rowsRejected', {
          sessions: formatNumber(readSessions),
          rejected: formatNumber(rejectedRows),
        })}</span>
        {rejectionCounts.map(entry => (
          <code key={entry.code} className="project-intelligence__code"
            data-intelligence-part="scanRejectionCode" data-rejection-count={entry.count}>
            {entry.code} · {formatNumber(entry.count)}
          </code>
        ))}
      </p>}
      {outcome?.kind === 'scan' && unattestedRows > 0 && <p className="project-intelligence__status"
        role="status" data-intelligence-part="scanUnattested">
        {/* A row the pass admitted but could not attribute: stated quietly, because it is a fact
            about provenance rather than a failure of the call. */}
        {t('intelligence.rules.admittedUnattested', { count: formatNumber(unattestedRows) })}
      </p>}
      {quietIdleSessions && <p className="project-intelligence__status" role="status"
        data-intelligence-part="scanWithoutTurns">
        {/* An idle workspace, not a failed read: the listed Sessions hold no turn to learn from,
            and no rule already in force depends on them. */}
        {t('intelligence.rules.sourcesWithoutTurns', { count: formatNumber(idleSessions) })}
      </p>}
      {outcome?.kind === 'rescan' && <dl className="project-intelligence__facts"
        data-intelligence-part="rescanReport" data-rescan-code={outcome.report.code}>
        <div><dt>{t('intelligence.rules.rescanReport')}</dt>
          <dd><code data-intelligence-part="rescanCode">{label(CODE_KEYS, outcome.report.code)}</code></dd></div>
        <div><dt>{t('intelligence.rules.rulesStore')}</dt>
          <dd><code data-intelligence-part="rescanSidecar">{outcome.report.sidecar.code}</code></dd></div>
        <div><dt>{t('intelligence.rules.answersStore')}</dt>
          <dd><code data-intelligence-part="rescanAnswers">{outcome.report.answers.code}</code></dd></div>
      </dl>}
      {outcome?.kind === 'decision' && <p className="project-intelligence__status" role="status"
        data-intelligence-part="decision" data-decision-code={outcome.decision.code}
        data-decision-state={outcome.decision.state}
        data-decision-effective={outcome.decision.effective ? 'true' : 'false'}>
        {outcome.decision.code === 'approved'
          // An approval is the only decision whose wording depends on the effective set the host
          // read, and that field is the only thing which may say a rule is in force.
          ? (outcome.decision.effective
            ? t('intelligence.rules.decision.effective')
            : t('intelligence.rules.decision.notEffective'))
          : DECISION_CODE_KEYS[outcome.decision.code]
            ? t(DECISION_CODE_KEYS[outcome.decision.code])
            : t('intelligence.rules.decision.other', { reason: outcome.decision.code })}
      </p>}
      {outcome?.kind === 'refused' && <p className="project-intelligence__status" role="status"
        data-intelligence-part="rulesRefusal" data-refusal-code={outcome.code}>
        <span data-intelligence-part="refusalText">{t(refusalKey(outcome.code, tier))}</span>
        {/* The stable code stays visible beside the sentence, so a refusal a user reports is
            traceable without opening anything. */}
        <code className="project-intelligence__code" data-intelligence-part="refusalCode">
          {outcome.code}
        </code>
      </p>}
      {outcome?.kind === 'failed' && <>
        <div className="project-resources__load" role="alert" data-intelligence-part="rulesFailure">
          <span>{t('intelligence.unavailable', { reason: outcome.reason })}</span>
        </div>
        {outcome.code === 'model_unresolvable' && <p className="project-intelligence__status"
          data-intelligence-part="rulesDegraded">
          {/* An intelligent workspace whose governance model stopped resolving is degraded, not
              unlearned: the reference is kept, and the sentence says which of the two applies. */}
          {t('intelligence.rules.failure.modelUnresolvable')}
        </p>}
        {outcome.code === TRANSPORT_TIMEOUT_CODE && <p className="project-intelligence__status" role="status"
          data-intelligence-part="transportTimeout">
          {/* A deadline elapsing is not a cancellation: the transport keeps running, so this line
              says what really happened instead of claiming the pass was stopped. */}
          {t('intelligence.rules.failure.transportTimeout')}
        </p>}
        {outcome.message && <details className="project-intelligence__details" data-intelligence-part="refusalDetails">
          <summary>{t('intelligence.technicalDetails')}</summary>
          <dl className="project-intelligence__facts">
            <div>
              <dt>{t('intelligence.refusalMessage')}</dt>
              <dd><code data-intelligence-part="refusalMessage">{outcome.message}</code></dd>
            </div>
          </dl>
        </details>}
      </>}
      {snapshot.status === 'loading' && <div className="project-resources__load" role="status">
        <Spinner size="sm" /><span>{t('loading')}</span>
      </div>}
      {refused && <p className="project-intelligence__status" role="status" data-intelligence-part="listRefusal"
        data-refusal-code={refused.code}>
        <span data-intelligence-part="refusalText">{t(refusalKey(refused.code, tier))}</span>
        <code className="project-intelligence__code" data-intelligence-part="refusalCode">
          {refused.code}
        </code>
      </p>}
      {failure && <>
        <div className="project-resources__load" role="alert" data-intelligence-part="listFailure">
          <span data-intelligence-part="listUnavailableReason">{failure.kind === 'unsupported_remote'
            ? t('intelligence.unsupportedRemote')
            : t('intelligence.unavailable', { reason: failure.reason })}</span>
        </div>
        {failure.message && <details className="project-intelligence__details" data-intelligence-part="refusalDetails">
          <summary>{t('intelligence.technicalDetails')}</summary>
          <dl className="project-intelligence__facts">
            <div>
              <dt>{t('intelligence.refusalMessage')}</dt>
              <dd><code data-intelligence-part="refusalMessage">{failure.message}</code></dd>
            </div>
          </dl>
        </details>}
      </>}
      {snapshot.status === 'ready' && <>
        <p className="project-intelligence__status" data-intelligence-part="candidateListTitle">
          {t('intelligence.rules.candidateListTitle', {
            count: formatNumber(snapshot.candidates.pending.length),
          })}
        </p>
        {snapshot.candidates.pending.length === 0
          ? <p className="project-intelligence__empty" data-intelligence-part="candidatesEmpty">
            {t('intelligence.rules.empty')}
          </p>
          : <ul className="project-intelligence__entry-list">
            {snapshot.candidates.pending.map(candidate => {
              const sending = deciding?.candidateId === candidate.candidateId ? deciding.decision : undefined;
              return <li className="project-intelligence__entry" key={candidate.candidateId}
                data-intelligence-part="candidate" data-candidate-id={candidate.candidateId}
                data-source-kind={candidate.sourceKind}>
                <span className="project-intelligence__entry-statement" data-intelligence-part="candidateRule">
                  {candidate.ruleText}
                </span>
                <span className="project-intelligence__entry-meta">
                  <StatusPill tone="info" data-intelligence-part="candidateSource">
                    {label(SOURCE_KIND_KEYS, candidate.sourceKind)}
                  </StatusPill>
                  <span className="project-intelligence__code" data-intelligence-part="candidateModel">
                    {t('intelligence.rules.modelValue', { model: candidate.modelId })}
                  </span>
                </span>
                <Button className="project-intelligence__entry-delete" variant="text" size="sm" disabled={busy}
                  loading={sending === 'approve'} data-intelligence-part="approve"
                  aria-label={t('intelligence.rules.approveAria', { rule: candidate.ruleText })}
                  onClick={() => void decide(candidate, 'approve')}>{t('intelligence.rules.approve')}</Button>
                <Button className="project-intelligence__entry-delete" variant="text" size="sm" tone="danger"
                  disabled={busy} loading={sending === 'reject'} data-intelligence-part="reject"
                  aria-label={t('intelligence.rules.rejectAria', { rule: candidate.ruleText })}
                  onClick={() => void decide(candidate, 'reject')}>{t('intelligence.rules.reject')}</Button>
              </li>;
            })}
          </ul>}
        {/* The explicit merge: the one action here that applies more than one proposal, so it
            states what it does before the user presses it and what it did afterwards. Nothing
            starts it but this button, and it never removes an approved rule. It is a learning
            action, so a baseline workspace does not offer it. */}
        {learningAvailable && <>
          <div className="project-intelligence__status">
            <Button variant="secondary" size="sm" loading={merging} disabled={busy}
              data-intelligence-part="merge" onClick={() => void mergePending()}>
              {t('intelligence.rules.merge.action')}
            </Button>
          </div>
          {/* Pressing the control above is the authorization for this batch, so it is stated before
              the press and stays after it: what takes effect at once, and what stays a proposal for
              a human decision. Nothing else sends a merge, so this line is the whole of what an
              unattended run can never do. */}
          <p className="project-intelligence__empty" data-intelligence-part="mergeAuthorization">
            {t('intelligence.rules.merge.authorization')}
          </p>
          <p className="project-intelligence__empty" data-intelligence-part="mergeHint">
            {t('intelligence.rules.merge.hint')}
          </p>
        </>}
        {outcome?.kind === 'offlineMerge' && <div className="project-intelligence__statuses"
          data-intelligence-part="mergeResult" data-merge-code={outcome.merge.code}
          data-merge-rolled-back={outcome.merge.rolledBack ? 'true' : 'false'}>
          <p className="project-intelligence__status" role="status" data-intelligence-part="mergeOutcome">
            {MERGE_CODE_KEYS[outcome.merge.code]
              ? t(MERGE_CODE_KEYS[outcome.merge.code])
              : t('intelligence.rules.merge.otherCode', { reason: outcome.merge.code })}
          </p>
          <p className="project-intelligence__status" data-intelligence-part="mergeCounts"
            data-merge-applied={outcome.merge.applied.length}
            data-merge-proposals={outcome.merge.proposals.length}>
            {t('intelligence.rules.merge.counts', {
              applied: formatNumber(outcome.merge.applied.length),
              proposals: formatNumber(outcome.merge.proposals.length),
            })}
          </p>
          {REPLAYED_MERGE_CODES.has(outcome.merge.code)
            // The counts of a replay are the recorded merge's own numbers, not new work.
            && <p className="project-intelligence__status" data-intelligence-part="mergeReplay">
              {t('intelligence.rules.merge.replayed')}
            </p>}
          {!outcome.merge.mergeId && outcome.merge.code !== 'no_pending_candidates'
            // An answer that hands out no id is a merge that applied nothing: its audit entry
            // exists, and there is simply nothing to undo. `no_pending_candidates` wrote no
            // entry at all, which its own sentence already says.
            && <p className="project-intelligence__status" data-intelligence-part="nothingToUndo">
              {t('intelligence.rules.merge.nothingToUndo')}
            </p>}
          {UNDOABLE_MERGE_CODES.has(outcome.merge.code)
            && !mergeSpent(outcome.merge.mergeId) && <div className="project-intelligence__status">
            {/* Only an answer that states an applied batch may offer the undo of that merge, so a
                refused or failed merge never shows a control whose confirmation could only count
                zero. Deliberately weaker than `canUndoMerge` otherwise: this line belongs to the
                answer just read, and the listing is refetched the moment that answer arrives, so
                asking "is a rule in force right now" here would blink the control out while the
                list reloads. If every rule the merge applied is already out of force the
                confirmation can therefore count zero and the call answers a no-op or
                `already_rolled_back`, changing nothing. */}
            <Button variant="text" size="sm" tone="danger" loading={rollingBack} disabled={busy}
              data-intelligence-part="mergeRollback" data-merge-id={outcome.merge.mergeId}
              aria-label={t('intelligence.rules.merge.rollbackAria', { mergeId: outcome.merge.mergeId })}
              onClick={event => void rollbackMerge(outcome.merge.mergeId, event.currentTarget)}>
              {t('intelligence.rules.merge.rollback')}
            </Button>
          </div>}
          {outcome.merge.applied.length > 0 && <>
            <p className="project-intelligence__entries-title" data-intelligence-part="mergedTitle">
              {t('intelligence.rules.merge.appliedTitle', {
                count: formatNumber(outcome.merge.applied.length),
              })}
            </p>
            <ul className="project-intelligence__entry-list">
              {outcome.merge.applied.map(candidateId => <li className="project-intelligence__entry"
                key={candidateId} data-intelligence-part="mergedRule" data-candidate-id={candidateId}>
                <span className="project-intelligence__entry-statement"
                  data-intelligence-part="mergedRuleText">{ruleTextOf(candidateId)}</span>
              </li>)}
            </ul>
          </>}
          {outcome.merge.proposals.length > 0 && <>
            {/* Every proposal the merge kept, with the verdict that kept it out of force: a newer
                classifier's code stays its raw text instead of the row being dropped. */}
            <p className="project-intelligence__entries-title" data-intelligence-part="mergeProposalsTitle">
              {t('intelligence.rules.merge.proposalsTitle', {
                count: formatNumber(outcome.merge.proposals.length),
              })}
            </p>
            <ul className="project-intelligence__entry-list">
              {outcome.merge.proposals.map(proposal => <li className="project-intelligence__entry"
                key={proposal.candidateId} data-intelligence-part="mergeProposal"
                data-candidate-id={proposal.candidateId} data-reason-code={proposal.reasonCode}>
                <span className="project-intelligence__entry-statement"
                  data-intelligence-part="mergeProposalText">{ruleTextOf(proposal.candidateId)}</span>
                <span className="project-intelligence__code" data-intelligence-part="mergeProposalCode">
                  {label(REASON_KEYS, proposal.reasonCode)}
                </span>
              </li>)}
            </ul>
          </>}
        </div>}
        {effectiveRows.length > 0 && <>
          {/* The only group that offers a revoke: these are the rules that are in force, so
              withdrawing one is the only way any of them stops being in force. */}
          <p className="project-intelligence__entries-title" data-intelligence-part="effectiveTitle">
            {t('intelligence.rules.effectiveTitle', {
              count: formatNumber(effectiveRows.length),
            })}
          </p>
          <ul className="project-intelligence__entry-list">
            {effectiveRows.map(candidate => {
              const sending = deciding?.candidateId === candidate.candidateId ? deciding.decision : undefined;
              const origin = originOf(candidate);
              return <li className="project-intelligence__entry" key={candidate.candidateId}
                data-intelligence-part="effectiveRule" data-candidate-id={candidate.candidateId}
                data-source-kind={candidate.sourceKind} data-origin={origin}>
                <span className="project-intelligence__entry-statement" data-intelligence-part="effectiveRuleText">
                  {candidate.ruleText}
                </span>
                <span className="project-intelligence__entry-meta">
                  {/* Who wrote it is the fact this row carries: a rule a human wrote has no model
                      and no source kind to name, so it says "written by you" and nothing else. */}
                  <StatusPill tone={origin === 'human' ? 'info' : 'neutral'}
                    data-intelligence-part="effectiveRuleOrigin">
                    {label(ORIGIN_KEYS, origin)}
                  </StatusPill>
                  {origin === 'ai' && <span className="project-intelligence__code"
                    data-intelligence-part="effectiveRuleModel">
                    {t('intelligence.rules.modelValue', { model: candidate.modelId })}
                  </span>}
                </span>
                <Button className="project-intelligence__entry-delete" variant="text" size="sm" tone="danger"
                  disabled={busy} loading={sending === 'revoke'} data-intelligence-part="revoke"
                  aria-label={t('intelligence.rules.revokeAria', { rule: candidate.ruleText })}
                  onClick={event => void decide(candidate, 'revoke', event.currentTarget)}>
                  {t('intelligence.rules.revoke')}
                </Button>
                {canUndoMerge(candidate.lastMergeId)
                  // This rule is in force because of that merge, so the undo of a fully applied
                  // merge stays reachable here even when no merge ran in this session.
                  && <Button className="project-intelligence__entry-delete" variant="text" size="sm"
                    tone="danger" disabled={busy} loading={rollingBack}
                    data-intelligence-part="rollbackRow" data-merge-id={candidate.lastMergeId as string}
                    aria-label={t('intelligence.rules.merge.rollbackRowAria', {
                      mergeId: candidate.lastMergeId as string,
                    })}
                    onClick={event => void rollbackMerge(candidate.lastMergeId as string, event.currentTarget)}>
                    {t('intelligence.rules.merge.rollbackRow')}
                  </Button>}
              </li>;
            })}
          </ul>
        </>}
        {snapshot.candidates.retired.length > 0 && <>
          {/* Proposals a verdict keeps out of force. They are still proposals, so this group says
              why they are not in force and paints them with no decision action of their own. */}
          <p className="project-intelligence__entries-title" data-intelligence-part="retiredTitle">
            {t('intelligence.rules.retiredTitle', {
              count: formatNumber(snapshot.candidates.retired.length),
            })}
          </p>
          <p className="project-intelligence__empty" data-intelligence-part="retiredHint">
            {t('intelligence.rules.retiredHint')}
          </p>
          <ul className="project-intelligence__entry-list">
            {snapshot.candidates.retired.map(candidate => {
              const mergeId = candidate.lastMergeId ?? '';
              return <li className="project-intelligence__entry" key={candidate.candidateId}
                data-intelligence-part="retiredProposal" data-candidate-id={candidate.candidateId}
                data-source-kind={candidate.sourceKind}>
                <span className="project-intelligence__entry-statement" data-intelligence-part="retiredRuleText">
                  {candidate.ruleText}
                </span>
                <span className="project-intelligence__entry-meta">
                  <StatusPill tone="neutral" data-intelligence-part="retiredSource">
                    {label(SOURCE_KIND_KEYS, candidate.sourceKind)}
                  </StatusPill>
                  <span className="project-intelligence__code" data-intelligence-part="retiredModel">
                    {t('intelligence.rules.modelValue', { model: candidate.modelId })}
                  </span>
                  {candidate.reasonCode && <span className="project-intelligence__code"
                    data-intelligence-part="retiredReason" data-reason-code={candidate.reasonCode}>
                    {label(REASON_KEYS, candidate.reasonCode)}
                  </span>}
                </span>
                {canUndoMerge(mergeId)
                  // A merge kept this proposal and still has a rule in force, so the undo of that
                  // merge is reachable from the row itself instead of only from a merge this
                  // session ran. A merge with nothing in force offers no control at all.
                  && <Button className="project-intelligence__entry-delete" variant="text" size="sm"
                    tone="danger" disabled={busy} loading={rollingBack}
                    data-intelligence-part="rollbackRow" data-merge-id={mergeId}
                    aria-label={t('intelligence.rules.merge.rollbackRowAria', { mergeId })}
                    onClick={event => void rollbackMerge(mergeId, event.currentTarget)}>
                    {t('intelligence.rules.merge.rollbackRow')}
                  </Button>}
                {!mergeId
                  // No merge ever named this proposal, so the row says so instead of offering an
                  // undo that could only fail.
                  && <span className="project-intelligence__code" data-intelligence-part="neverMerged">
                    {t('intelligence.rules.merge.neverMerged')}
                  </span>}
              </li>;
            })}
          </ul>
        </>}
        {revokedRows.length > 0 && <details className="project-intelligence__details"
          data-intelligence-part="revokedGroup">
          {/* A withdrawal is terminal, so this group is history: it states the revision the
              withdrawal was recorded at and how a rule comes back, and offers no revive. */}
          <summary data-intelligence-part="revokedTitle">
            {t('intelligence.rules.revokedTitle', { count: formatNumber(revokedRows.length) })}
          </summary>
          <p className="project-intelligence__empty" data-intelligence-part="revokedHint">
            {t('intelligence.rules.revokedHint')}
          </p>
          <ul className="project-intelligence__entry-list">
            {revokedRows.map(candidate => {
              const revision = candidate.decidedAtRevision ?? null;
              const origin = originOf(candidate);
              return <li className="project-intelligence__entry" key={candidate.candidateId}
                data-intelligence-part="revokedRule" data-candidate-id={candidate.candidateId}
                data-source-kind={candidate.sourceKind} data-origin={origin}
                data-decided-at-revision={revision === null ? undefined : String(revision)}>
                <span className="project-intelligence__entry-statement" data-intelligence-part="revokedRuleText">
                  {candidate.ruleText}
                </span>
                <span className="project-intelligence__entry-meta">
                  {/* A rule a human wrote has no source kind to name, so this history row says
                      who wrote it instead. */}
                  <StatusPill tone={origin === 'human' ? 'info' : 'neutral'}
                    data-intelligence-part="revokedSource">
                    {label(origin === 'human' ? ORIGIN_KEYS : SOURCE_KIND_KEYS,
                      origin === 'human' ? origin : candidate.sourceKind)}
                  </StatusPill>
                  <span className="project-intelligence__code" data-intelligence-part="revokedRevision">
                    {revision === null
                      ? t('intelligence.rules.revokedAtUnknown')
                      : t('intelligence.rules.revokedAt', { revision: formatNumber(revision) })}
                  </span>
                </span>
              </li>;
            })}
          </ul>
        </details>}
      </>}
    </>}
  </div>;
}
