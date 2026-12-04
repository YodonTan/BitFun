import { useEffect, useRef, useState } from 'react';
import { Button, Spinner, StatusPill, captureConfirmationAnchor } from '@openbitfun/ui';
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
 * The offline merge is the one action here that applies more than the row it names, so it is
 * user-triggered only and reports what it did: it applies the proposals the semantic check found
 * clearly new, leaves every other proposal a proposal with the reason that kept it out, and never
 * removes an approved rule. The rollback is reachable from the merge result row and from every row
 * that names a merge which still has a rule in force right now — an effective rule or a proposal
 * that merge kept — because a merge id is the host's own fact and not a memory of this session. It
 * always confirms with the merge id and the number of rules still in force for that merge, and a
 * merge with nothing in force (it applied nothing, or everything it applied was withdrawn since)
 * offers no undo at all. Both answers refetch the listing, so no rule is claimed to be in force
 * before the host lists it.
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
 * All six rule commands are `Unsupported` / `OperatorOnly` in the Product Operation Registry, so
 * the block is gated on the local surface: under a Peer surface it renders the localized
 * unsupported line without issuing a call that host would refuse, and it never falls back to this
 * computer's candidates.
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
  | { kind: 'failed'; reason: string; message: string | null };

/**
 * The one decision this block is sending, so only its own button carries the spinner.
 */
interface Deciding {
  candidateId: string;
  decision: WorkspaceIntelligenceCandidateDecisionKind;
}

/**
 * The two refusal codes that are product states, and the sentence each one answers.
 *
 * `remote_workspace_unsupported` is this build's own answer for a workspace the host does not
 * govern because it lives on another machine, and `scope_not_intelligent` is what an off or
 * baseline workspace answers without reading anything. Neither is a fault of the call, so
 * neither reaches an alert, and every other code keeps the failure rendering that names its
 * stable code.
 */
const PLAIN_REFUSAL_KEYS: Record<string, string> = {
  remote_workspace_unsupported: 'intelligence.rules.refusal.remote_workspace_unsupported',
  scope_not_intelligent: 'intelligence.rules.refusal.scope_not_intelligent',
};

/**
 * The scan and rescan codes this build spells. A code outside this table — a generator or
 * resolver code a newer host answers — stays its raw text instead of being folded into a
 * sentence it does not mean, and `partial_reset(<store code>)` never matches a key at all.
 */
const CODE_KEYS: Record<string, string> = {
  generated: 'intelligence.rules.code.generated',
  no_candidates: 'intelligence.rules.code.no_candidates',
  no_input: 'intelligence.rules.code.no_input',
  model_unresolvable: 'intelligence.rules.code.model_unresolvable',
  scope_busy: 'intelligence.rules.code.scope_busy',
  scope_not_intelligent: 'intelligence.rules.code.scope_not_intelligent',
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
};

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

export function WorkspaceIntelligenceRules({ workspaceId, scope, isActive }: {
  workspaceId: string; scope: SurfaceScope; isActive: boolean;
}) {
  const { t, formatNumber } = useI18n('scenes/project-resources');
  const [snapshot, setSnapshot] = useState<Snapshot>({ status: 'loading' });
  const [outcome, setOutcome] = useState<Outcome | null>(null);
  const [scanning, setScanning] = useState(false);
  const [rescanner, setRescanner] = useState(false);
  const [merging, setMerging] = useState(false);
  const [rollingBack, setRollingBack] = useState(false);
  const [deciding, setDeciding] = useState<Deciding | null>(null);
  const [rolledBackIds, setRolledBackIds] = useState<string[]>([]);
  const [revision, setRevision] = useState(0);
  const generation = useRef(0);
  const inFlight = useRef(false);
  const mounted = useRef(true);
  const latest = useRef({ isActive, scope, workspaceId });
  latest.current = { isActive, scope, workspaceId };
  const local = isLocalSurface(scope.surfaceId);

  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);

  // A report describes one workspace's pass, so browsing another project starts this block
  // without the previous project's answer or its undo history.
  useEffect(() => { setOutcome(null); setRolledBackIds([]); }, [workspaceId]);

  const stillCurrent = () => mounted.current && latest.current.isActive
    && latest.current.scope.isCurrent() && latest.current.workspaceId === workspaceId;

  useEffect(() => {
    const order = generation.current + 1;
    generation.current = order;
    // Every rule command is local-only, so a refused call is never issued: a host that
    // answers a peer surface is not a source of this computer's candidates.
    if (!isActive || !local) return;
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
  }, [isActive, local, scope, workspaceId, revision]);

  const reload = () => setRevision(value => value + 1);

  // One answer for both actions: a product-state refusal keeps its own line, and every other
  // rejection keeps the stable code plus its technical details.
  const classify = (error: unknown): Outcome => {
    const failure = workspaceIntelligenceFailure(error);
    if (PLAIN_REFUSAL_KEYS[failure.code]) return { kind: 'refused', code: failure.code };
    return {
      kind: 'failed',
      reason: failure.detail ? `${failure.code}: ${failure.detail}` : failure.code,
      message: failure.message,
    };
  };

  const scan = async () => {
    if (inFlight.current || !stillCurrent() || !local) return;
    inFlight.current = true;
    setScanning(true);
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
      inFlight.current = false;
      if (mounted.current) setScanning(false);
    }
  };

  const rescan = async () => {
    if (inFlight.current || !stillCurrent() || !local) return;
    inFlight.current = true;
    setRescanner(true);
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
      inFlight.current = false;
      if (mounted.current) setRescanner(false);
    }
  };

  const decide = async (candidate: WorkspaceIntelligenceRuleCandidate,    decision: WorkspaceIntelligenceCandidateDecisionKind, trigger?: HTMLElement) => {
    if (inFlight.current || !stillCurrent() || !local) return;
    inFlight.current = true;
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
      }
      setDeciding({ candidateId: candidate.candidateId, decision });
      setOutcome(null);
      const settled = await workspaceIntelligenceAPI.decideRuleCandidate(
        workspaceId, candidate.candidateId, decision);
      if (!stillCurrent()) return;
      setOutcome({ kind: 'decision', decision: settled });
      // No optimistic state: the row stays exactly where the last read put it, and the list
      // this decision really changed is the one the host answers next.
      reload();
    } catch (error) {
      if (!stillCurrent()) return;
      setOutcome(classify(error));
    } finally {
      inFlight.current = false;
      if (mounted.current) setDeciding(null);
    }
  };

  const mergePending = async () => {
    if (inFlight.current || !stillCurrent() || !local) return;
    inFlight.current = true;
    setMerging(true);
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
      inFlight.current = false;
      if (mounted.current) setMerging(false);
    }
  };

  const rollbackMerge = async (mergeId: string, trigger?: HTMLElement) => {
    // The guard is the id itself: an answer that handed out no id names no merge, so there is
    // nothing to undo and no call to make.
    if (inFlight.current || !stillCurrent() || !local || !mergeId) return;
    inFlight.current = true;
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
      setRollingBack(true);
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
      inFlight.current = false;
      if (mounted.current) setRollingBack(false);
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
  const busy = scanning || rescanner || merging || rollingBack || deciding !== null;
  const failure = snapshot.status === 'failed' ? snapshot : undefined;
  const refused = snapshot.status === 'refused' ? snapshot : undefined;
  return <div className="project-intelligence__entries" data-intelligence-part="rules"
    aria-label={t('intelligence.rules.title')}
    aria-busy={busy || snapshot.status === 'loading'}>
    <h3 className="project-intelligence__entries-title">{t('intelligence.rules.title')}</h3>
    {!local && <p className="project-intelligence__status" role="status" data-intelligence-part="rulesUnsupportedRemote">
      {t('intelligence.unsupportedRemote')}
    </p>}
    {local && <>
      <p className="project-intelligence__empty" data-intelligence-part="rulesDescription">
        {t('intelligence.rules.description')}
      </p>
      {/* The subtitle slot states the explicit-action fact: a rule is learned only when a human
          runs a pass, and it is in force only after a human approves it. Nothing here may imply a
          schedule, an idle pass, a pass on open, or a pass while the user works. */}
      <p className="project-intelligence__empty" data-intelligence-part="rulesNoBackgroundLearning">
        {t('intelligence.rules.noBackgroundLearning')}
      </p>
      <div className="project-intelligence__status">
        <Button variant="primary" size="sm" loading={scanning} disabled={busy}
          data-intelligence-part="scan" onClick={() => void scan()}>{t('intelligence.rules.scan')}</Button>
        <Button variant="secondary" size="sm" loading={rescanner} disabled={busy}
          data-intelligence-part="rescan" onClick={() => void rescan()}>{t('intelligence.rules.rescan')}</Button>
      </div>
      <p className="project-intelligence__empty" data-intelligence-part="rescanHint">
        {t('intelligence.rules.rescanHint')}
      </p>
      {outcome?.kind === 'scan' && <dl className="project-intelligence__facts" data-intelligence-part="scanReport"
        data-scan-code={outcome.report.code}>
        <div><dt>{t('intelligence.rules.scanReport')}</dt>
          <dd><code data-intelligence-part="scanCode">{label(CODE_KEYS, outcome.report.code)}</code></dd></div>
        {outcome.report.modelId && <div><dt>{t('intelligence.rules.model')}</dt>
          <dd><code data-intelligence-part="scanModel">{outcome.report.modelId}</code></dd></div>}
        <div><dt>{t('intelligence.rules.sessions')}</dt>
          <dd data-intelligence-part="scanSessions">{t('intelligence.rules.sessionsValue', {
            listed: formatNumber(outcome.report.sessionsListed),
            scanned: formatNumber(outcome.report.sessionsScanned),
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
        {t(PLAIN_REFUSAL_KEYS[outcome.code])}
      </p>}
      {outcome?.kind === 'failed' && <>
        <div className="project-resources__load" role="alert" data-intelligence-part="rulesFailure">
          <span>{t('intelligence.unavailable', { reason: outcome.reason })}</span>
        </div>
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
        data-refusal-code={refused.code}>{t(PLAIN_REFUSAL_KEYS[refused.code])}</p>}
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
            starts it but this button, and it never removes an approved rule. */}
        <div className="project-intelligence__status">
          <Button variant="secondary" size="sm" loading={merging} disabled={busy}
            data-intelligence-part="merge" onClick={() => void mergePending()}>
            {t('intelligence.rules.merge.action')}
          </Button>
        </div>
        <p className="project-intelligence__empty" data-intelligence-part="mergeHint">
          {t('intelligence.rules.merge.hint')}
        </p>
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
          {!mergeSpent(outcome.merge.mergeId) && <div className="project-intelligence__status">
            {/* Deliberately weaker than `canUndoMerge`: this line belongs to the answer just read,
                and the listing is refetched the moment that answer arrives, so asking "is a rule in
                force right now" here would blink the control out while the list reloads. If every
                rule the merge applied is already out of force the confirmation can therefore count
                zero and the call answers a no-op or `already_rolled_back`, changing nothing. */}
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
        {snapshot.candidates.effective.length > 0 && <>
          {/* The only group that offers a revoke: these are the rules that are in force, so
              withdrawing one is the only way any of them stops being in force. */}
          <p className="project-intelligence__entries-title" data-intelligence-part="effectiveTitle">
            {t('intelligence.rules.effectiveTitle', {
              count: formatNumber(snapshot.candidates.effective.length),
            })}
          </p>
          <ul className="project-intelligence__entry-list">
            {snapshot.candidates.effective.map(candidate => {
              const sending = deciding?.candidateId === candidate.candidateId ? deciding.decision : undefined;
              return <li className="project-intelligence__entry" key={candidate.candidateId}
                data-intelligence-part="effectiveRule" data-candidate-id={candidate.candidateId}
                data-source-kind={candidate.sourceKind}>
                <span className="project-intelligence__entry-statement" data-intelligence-part="effectiveRuleText">
                  {candidate.ruleText}
                </span>
                <span className="project-intelligence__entry-meta">
                  <StatusPill tone="info" data-intelligence-part="effectiveRuleSource">
                    {label(SOURCE_KIND_KEYS, candidate.sourceKind)}
                  </StatusPill>
                  <span className="project-intelligence__code" data-intelligence-part="effectiveRuleModel">
                    {t('intelligence.rules.modelValue', { model: candidate.modelId })}
                  </span>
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
              return <li className="project-intelligence__entry" key={candidate.candidateId}
                data-intelligence-part="revokedRule" data-candidate-id={candidate.candidateId}
                data-source-kind={candidate.sourceKind}
                data-decided-at-revision={revision === null ? undefined : String(revision)}>
                <span className="project-intelligence__entry-statement" data-intelligence-part="revokedRuleText">
                  {candidate.ruleText}
                </span>
                <span className="project-intelligence__entry-meta">
                  <StatusPill tone="neutral" data-intelligence-part="revokedSource">
                    {label(SOURCE_KIND_KEYS, candidate.sourceKind)}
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
