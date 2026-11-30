import { useEffect, useRef, useState } from 'react';
import { Button, Card, Icon, Spinner, StatusPill, captureConfirmationAnchor } from '@openbitfun/ui';
import { confirmDialog } from '@/infrastructure/confirm-dialog';
import { useI18n } from '@/infrastructure/i18n';
import { isLocalSurface, type SurfaceScope } from '@/infrastructure/peer-device/deviceSurface';
import { workspaceIntelligenceAPI, workspaceIntelligenceFailure, workspaceIntelligenceRefusalKind,
  type WorkspaceIntelligenceProfileDeclaration,
  type WorkspaceIntelligenceRefusalKind,
  type WorkspaceIntelligenceScopeStatus } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import type { WorkspaceInfo } from '@/shared/types';
import { ProjectResourceSectionHeader } from './ProjectResourceSectionHeader';
import { WorkspaceIntelligenceEntries } from './WorkspaceIntelligenceEntries';
import './WorkspaceIntelligenceSection.scss';

/**
 * Workspace intelligence state for the browsed project, plus its human entries.
 *
 * The state block reads one host status, then the row the host enumerated for this
 * workspace, and falls back to the one-workspace projection when the host's last pass
 * enumerated nothing. It never polls and never falls back to another workspace: a host
 * that answers `surfaceAvailable = false` has no capability to show, which is not an
 * error, while a refused or failed read shows the refusing reason instead of the local
 * host's state. A refusal from the connected device answers the localized unsupported
 * copy, and the transport's own refusal text stays inside the technical-details
 * disclosure rather than being inlined into the localized sentence.
 *
 * A ready workspace whose tier reads baseline carries one explanatory line, because the
 * tier name alone does not say that no AI governance work runs. An intelligent row carries
 * the surface's own version-level gap instead: this build has not delivered the P4 AI group,
 * so the card says the capability is not delivered even when the reference resolves, while
 * the availability column keeps reporting only what the host projected. Every other tier,
 * and every state that is still loading, refused or hidden, paints neither line.
 *
 * The entries block below it is the section's only mutation: it lists the human entries
 * this workspace stores and withdraws one under a confirmed, revision-checked delete.
 * It renders only once the state block has a host to speak for, so a missing capability
 * hides both and neither block writes when the host cannot answer.
 *
 * The section header carries the one switch entry point the tier asks for, and the two
 * are mutually exclusive: a local surface whose tier is `off` asks the page to open the
 * enable dialog instead of reading a preview here (the page then bumps `reloadToken` so
 * this card re-reads the state the host now holds), while every other tier offers the
 * Disable action, which confirms and sends the OFF this card reads back. Disable never
 * trusts its own report: the generation the row holds is what the host compares, and the
 * re-read this card performs afterwards is what decides whether the switch really reads
 * off. That re-read is quiet, because a switched switch does not change the entry list.
 *
 * The technical disclosure also lists the delivery profiles the host declares for this
 * build, with the stable reason code of any profile this build did not wire. The rows are
 * the host's own declaration, so this block restates nothing and offers no action.
 */
type Snapshot =
  | { status: 'loading' }
  | { status: 'hidden' }
  | { status: 'failed'; kind: WorkspaceIntelligenceRefusalKind; reason: string; message: string | null }
  | { status: 'ready'; hostState: string; scopeStatus: WorkspaceIntelligenceScopeStatus;
    profiles: WorkspaceIntelligenceProfileDeclaration[] };

/** The one-line feedback an OFF attempt leaves beside the state card. */
type Notice = 'disabled' | 'changed' | 'hostStopping' | 'stillStopping';

const NOTICE_KEYS: Record<Notice, string> = {
  disabled: 'intelligence.disable.notice.disabled',
  changed: 'intelligence.disable.notice.changed',
  hostStopping: 'intelligence.disable.notice.hostStopping',
  stillStopping: 'intelligence.disable.notice.stillStopping',
};

/**
 * The refusal codes a stopping host answers a write with.
 *
 * `stopping` is the host's own answer to a write that reaches it while it drains
 * (`AppRefusal::Stopping`); `host_closed` and `host_skipped` are the desktop command's
 * answers once this process no longer holds a host; `host_draining` only ever appears
 * in the status projection, which hides the section instead of refusing a write, and is
 * listed so a surface that ever meets it treats it the same way. A host this process no
 * longer owns is not a failure of the workspace: it is a host that is stopping, and the
 * one useful answer is to try again after it restarts.
 */
const HOST_STOPPING_CODES = new Set(['stopping', 'host_draining', 'host_closed', 'host_skipped']);

/** The caller's expected generation no longer matches the stored control record. */
const STALE_GENERATION_CODE = 'stale_generation';

const TIER_KEYS: Record<string, string> = {
  off: 'intelligence.tier.off',
  baseline: 'intelligence.tier.baseline',
  intelligent: 'intelligence.tier.intelligent',
};

const AVAILABILITY_KEYS: Record<string, string> = {
  available: 'intelligence.availability.available',
  model_ref_unresolved: 'intelligence.availability.model_ref_unresolved',
  control_unreadable: 'intelligence.availability.control_unreadable',
};

/** The three P3 delivery profiles, with the label this build has for each of them. */
const PROFILE_KEYS: Record<string, string> = {
  desktop: 'intelligence.profiles.desktop',
  cli: 'intelligence.profiles.cli',
  server: 'intelligence.profiles.server',
};

/** The token a wired profile row renders, beside the stable reason an unwired one does. */
const PROFILE_SUPPORTED = 'supported';

/**
 * Whether this build delivers the AI governance capability an `intelligent` tier promises.
 *
 * The availability column never says this: the facade deliberately keeps `ai_not_delivered`
 * out of its projection (`app.rs` `availability_code`, and the DTO's own doc says a surface
 * layers that version-level code over the column when its delivery profile lacks the
 * capability). This tree has not delivered the P4 AI group, so an `intelligent` row carries
 * that surface-layered line whatever the reference reads, and `available` must never be
 * read as "AI governance runs here".
 *
 * Only the whole P4 AI group (slices 59/60) may turn this to the real delivery state, and
 * only after that group passes its release gate. A single slice landing, including the P4
 * model resolver, never flips it: a resolver makes a stored reference resolve, which changes
 * the availability projection alone, it does not deliver a governance capability. The
 * availability projection and the tier keep reading exactly what the host wrote either way.
 *
 * That release gate must add the positive test this tree cannot have: with delivery on, an
 * `intelligent` row whose reference resolves paints no such line. Today's suite only pins
 * the current `false` as a tripwire, so it proves the line shows, not that delivery hides it.
 */
const AI_GOVERNANCE_DELIVERED: boolean = false;

export function WorkspaceIntelligenceSection({ workspace, scope, isActive, onEnableRequested, reloadToken = 0,
  partitionPending = false }: {
  workspace: WorkspaceInfo; scope: SurfaceScope; isActive: boolean;
  /**
   * The page owns the enable flow, so this action only asks for it: the dialog runs the
   * preview, the decisions and the confirmation, and this card reads nothing itself.
   */
  onEnableRequested: () => void;
  /** A confirmed enable bumps this token so the card reads the state the host now holds. */
  reloadToken?: number;
  /** The last confirmed enable answered `enabled_partition_pending`. */
  partitionPending?: boolean;
}) {
  const { t, formatNumber } = useI18n('scenes/project-resources');
  const [snapshot, setSnapshot] = useState<Snapshot>({ status: 'loading' });
  const [revision, setRevision] = useState(0);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [disabling, setDisabling] = useState(false);
  const workspaceId = workspace.id;
  const generation = useRef(0);
  const pending = useRef(false);
  const mounted = useRef(true);
  const quietRead = useRef(false);
  const awaitingOff = useRef(false);
  const latest = useRef({ isActive, scope, workspaceId });
  latest.current = { isActive, scope, workspaceId };
  const local = isLocalSurface(scope.surfaceId);

  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);

  // The OFF feedback describes one workspace's switch, so browsing another project starts
  // this card without the previous project's line.
  useEffect(() => { setNotice(null); }, [workspaceId]);

  const stillCurrent = () => mounted.current && latest.current.isActive
    && latest.current.scope.isCurrent() && latest.current.workspaceId === workspaceId;

  useEffect(() => {
    const order = generation.current + 1;
    generation.current = order;
    // A tab that is no longer active reads nothing, so it is also the moment an OFF that
    // is waiting for its confirmation read stops looking like it is still in flight.
    if (!isActive) { setDisabling(false); return; }
    const current = () => order === generation.current && scope.isCurrent();
    // The re-read the OFF flow starts keeps the card and the entry list it already
    // paints: the switch moved, the data did not, so this read must not blank a block
    // that would then fetch its list again for a change that never reached it.
    if (quietRead.current) quietRead.current = false;
    else setSnapshot({ status: 'loading' });
    void (async () => {
      try {
        const status = await workspaceIntelligenceAPI.getStatus();
        if (!current()) return;
        // A host that holds no intelligence owner shows no section at all: this is
        // a missing capability, not a failure of this workspace. Nothing can still be
        // waiting for an OFF confirmation read once the whole surface is gone.
        if (!status.surfaceAvailable) {
          awaitingOff.current = false;
          setSnapshot({ status: 'hidden' });
          return;
        }
        const scopeStatus = status.scopes.find(row => row.workspaceId === workspaceId)
          ?? await workspaceIntelligenceAPI.getScopeStatus(workspaceId);
        if (!current()) return;
        setSnapshot({ status: 'ready', hostState: status.hostState, scopeStatus,
          profiles: status.profiles ?? [] });
        if (awaitingOff.current) {
          // The OFF this card sent must read back as off. A tier that is not off means
          // the host is still releasing the scope, which is reported once here instead
          // of being polled for, derived only from this read and never from a timer.
          awaitingOff.current = false;
          if (scopeStatus.tier !== 'off') { setNotice('stillStopping'); return; }
        }
        // A successful read ends the lines a host condition produced: the stopping one
        // always, the releasing one once the tier really reads off, and an `off` claim the
        // host no longer holds. `changed` describes a moment the user must still see.
        setNotice(current => current === 'hostStopping' ? null
          : current === 'stillStopping' && scopeStatus.tier === 'off' ? null
            : current === 'disabled' && scopeStatus.tier !== 'off' ? null : current);
      } catch (error) {
        if (!current()) return;
        // A failed re-read answers its own failure state; the OFF claim it was checking
        // has no result to report, so it must not survive into a later read.
        awaitingOff.current = false;
        const failure = workspaceIntelligenceFailure(error);
        setSnapshot({
          status: 'failed',
          kind: workspaceIntelligenceRefusalKind(failure),
          reason: failure.detail ? `${failure.code}: ${failure.detail}` : failure.code,
          message: failure.message,
        });
      } finally {
        // A read a newer one superseded cannot say whether the switch is still moving.
        if (mounted.current && order === generation.current) setDisabling(false);
      }
    })();
    return () => { generation.current = order + 1; };
  }, [isActive, scope, workspaceId, revision, reloadToken]);

  if (snapshot.status === 'hidden') return null;
  const ready = snapshot.status === 'ready' ? snapshot : undefined;
  const row = ready?.scopeStatus;
  const label = (keys: Record<string, string>, code: string) => keys[code] ? t(keys[code]) : code;
  const retry = () => setRevision(value => value + 1);

  const disable = async (trigger?: HTMLElement) => {
    if (pending.current || row === undefined || !local || row.tier === 'off') return;
    // The generation is the whole fence: without a readable one the host would compare
    // a value this card never read, so the action refuses to send anything at all.
    if (row.controlFault !== null || typeof row.generation !== 'number') return;
    const expectedGeneration = row.generation;
    pending.current = true;
    try {
      const confirmed = await confirmDialog({
        anchor: captureConfirmationAnchor(trigger),
        title: t('intelligence.disable.confirmTitle'),
        message: t('intelligence.disable.confirmMessage'),
        type: 'warning',
        confirmDanger: true,
        confirmText: t('intelligence.disable.confirm'),
      });
      if (!confirmed || !stillCurrent()) return;
      setDisabling(true);
      setNotice(null);
      // `changed = false` is the same OFF this action asked for: the record already read
      // off at this generation, so no branch of this flow treats it as a failure.
      await workspaceIntelligenceAPI.disable(workspaceId, expectedGeneration);
      if (!stillCurrent()) { if (mounted.current) setDisabling(false); return; }
      setNotice('disabled');
      quietRead.current = true;
      awaitingOff.current = true;
      setRevision(value => value + 1);
    } catch (error) {
      if (mounted.current) setDisabling(false);
      if (!stillCurrent()) return;
      const failure = workspaceIntelligenceFailure(error);
      if (failure.code === STALE_GENERATION_CODE) {
        // The record moved while the user was confirming: re-read and let them look at
        // the state they now have instead of retrying against a generation that is gone.
        // The re-read is quiet for the same reason the successful one is: a generation
        // that moved did not change which entries this workspace stores.
        setNotice('changed');
        quietRead.current = true;
        setRevision(value => value + 1);
        return;
      }
      if (HOST_STOPPING_CODES.has(failure.code)) {
        // A host that is draining or already closed is not a workspace failure; the next
        // `getStatus` decides whether this section is still answerable at all.
        setNotice('hostStopping');
        return;
      }
      const reason = failure.detail ? `${failure.code}: ${failure.detail}` : failure.code;
      setSnapshot({ status: 'failed', kind: workspaceIntelligenceRefusalKind(failure), reason, message: failure.message });
    } finally {
      pending.current = false;
    }
  };

  // Enable exists only where the host can do the work: a local surface whose switch is
  // off. A row that cannot be enabled keeps the action, disabled, and says why — an
  // unavailable host is never hidden behind a silent no-op.
  const showsEnable = row !== undefined && local && row.tier === 'off';
  const enableBlocker = row === undefined || !showsEnable ? undefined
    : row.availability !== 'available' ? label(AVAILABILITY_KEYS, row.availability)
      : row.controlFault ?? undefined;
  const blocked = showsEnable && enableBlocker !== undefined;
  // Disable is the same slot for every tier that is not off, and stays disabled with its
  // reason when the row's generation cannot be trusted. Both actions are local-only, so
  // a Peer surface offers neither of them.
  const showsDisable = row !== undefined && local && row.tier !== 'off';
  const disableBlocker = row === undefined ? undefined
    : row.controlFault || (typeof row.generation === 'number' ? undefined : t('intelligence.disable.generationUnknown'));
  const disableBlocked = showsDisable && disableBlocker !== undefined;
  // The page keeps the pending flag until the next enable, so the tier is what decides
  // whether the line still describes this workspace: an off switch has no partition
  // waiting for a pass, and the card must not claim one beside its own Off state.
  const partitionNotice = partitionPending && row !== undefined && row.tier !== 'off';
  // The tier name alone does not say it, so the baseline row carries the one line that
  // explains what this tier does not run. It is derived from the row this read answered,
  // never from a claim: every other tier, and every state without a ready row, has none.
  const baselineNote = row !== undefined && row.tier === 'baseline';
  // The surface owns the version-level gap, so an intelligent row says here that this build
  // does not deliver the capability yet. It is layered over the availability column, never
  // folded into it: a resolving reference is not a delivery claim, and a degraded row keeps
  // its own unresolved-reference fact beside this one.
  const aiNotDelivered = !AI_GOVERNANCE_DELIVERED && row !== undefined && row.tier === 'intelligent';
  return <section className="project-resources__section" data-openbitfun-scene="project-resources"
    data-openbitfun-part="intelligence" aria-label={t('intelligence.title')} aria-busy={snapshot.status === 'loading'}>
    <ProjectResourceSectionHeader title={t('intelligence.title')} actions={showsEnable
      ? <Button className="project-resources__section-action" variant="text" size="sm" disabled={blocked}
        leadingIcon={<Icon name="spark" size="sm" />} data-intelligence-part="enable"
        onClick={() => { if (!blocked) onEnableRequested(); }}>{t('intelligence.enable.action')}</Button>
      : showsDisable
        ? <Button className="project-resources__section-action" variant="text" size="sm" tone="danger"
          leadingIcon={<Icon name="xmark" size="sm" />} data-intelligence-part="disable"
          disabled={disableBlocked} loading={disabling}
          onClick={event => void disable(event.currentTarget)}>{t('intelligence.disable.action')}</Button>
        : undefined} />
    {snapshot.status === 'loading' && <div className="project-resources__load" role="status">
      <Spinner size="sm" /><span>{t('loading')}</span>
    </div>}
    {snapshot.status === 'failed' && <>
      <div className="project-resources__load" role="alert">
        <span data-intelligence-part="unavailableReason">{snapshot.kind === 'unsupported_remote'
          ? t('intelligence.unsupportedRemote')
          : t('intelligence.unavailable', { reason: snapshot.reason })}</span>
        <Button variant="text" size="sm" onClick={retry}>{t('retry')}</Button>
      </div>
      {snapshot.message && <details className="project-intelligence__details" data-intelligence-part="refusalDetails">
        <summary>{t('intelligence.technicalDetails')}</summary>
        <dl className="project-intelligence__facts">
          <div>
            <dt>{t('intelligence.refusalMessage')}</dt>
            <dd><code data-intelligence-part="refusalMessage">{snapshot.message}</code></dd>
          </div>
        </dl>
      </details>}
    </>}
    {ready && row && <Card appearance="subtle" radius="lg" className="project-intelligence">
      <div className="project-intelligence__columns">
        <div className="project-intelligence__column">
          <span className="project-intelligence__label">{t('intelligence.tierLabel')}</span>
          <span className="project-intelligence__value" data-intelligence-part="tier">{label(TIER_KEYS, row.tier)}</span>
        </div>
        <div className="project-intelligence__column">
          <span className="project-intelligence__label">{t('intelligence.availabilityLabel')}</span>
          <span className="project-intelligence__value" data-intelligence-part="availability">{label(AVAILABILITY_KEYS, row.availability)}</span>
          {row.degraded && <StatusPill tone="warning" data-intelligence-part="degraded">{t('intelligence.degraded')}</StatusPill>}
          {row.controlFault && <code className="project-intelligence__code" data-intelligence-part="controlFault">{row.controlFault}</code>}
        </div>
      </div>
      {(baselineNote || aiNotDelivered || blocked || disableBlocked || notice !== null || partitionNotice || row.bindingReviewRequired || row.migration)
        && <div className="project-intelligence__statuses">
        {baselineNote && <p className="project-intelligence__status" data-intelligence-part="baselineNote">
          {t('intelligence.baselineNote')}
        </p>}
        {aiNotDelivered && <p className="project-intelligence__status" data-intelligence-part="aiNotDelivered">
          {t('intelligence.aiNotDelivered')}
        </p>}
        {notice !== null && <p className="project-intelligence__status" role="status" data-intelligence-part="disableNotice"
          data-disable-notice={notice}>{t(NOTICE_KEYS[notice])}</p>}
        {blocked && <p className="project-intelligence__status" role="status" data-intelligence-part="enableBlocked">
          {t('intelligence.enable.unavailable', { reason: enableBlocker })}
        </p>}
        {disableBlocked && <p className="project-intelligence__status" role="status" data-intelligence-part="disableBlocked">
          {t('intelligence.disable.unavailable', { reason: disableBlocker })}
        </p>}
        {partitionNotice && <p className="project-intelligence__status" role="status" data-intelligence-part="partitionPending">
          <StatusPill tone="info">{t('intelligence.enable.partitionPending')}</StatusPill>
        </p>}
        {row.bindingReviewRequired && <p className="project-intelligence__status" role="status" data-intelligence-part="bindingReview">
          <StatusPill tone="info">{t('intelligence.bindingReviewRequired')}</StatusPill>
        </p>}
        {row.migration && <p className="project-intelligence__status" data-intelligence-part="migration">
          {t('intelligence.migration.summary', {
            keepShared: formatNumber(row.migration.assignmentCounts.keepShared),
            assignTo: formatNumber(row.migration.assignmentCounts.assignTo),
            deferRecall: formatNumber(row.migration.assignmentCounts.deferRecall),
          })}
        </p>}
      </div>}
      <details className="project-intelligence__details" data-intelligence-part="technical">
        <summary>{t('intelligence.technicalDetails')}</summary>
        <dl className="project-intelligence__facts">
          <div><dt>{t('intelligence.hostState')}</dt><dd><code>{ready.hostState}</code></dd></div>
          {row.hostState && <div><dt>{t('intelligence.scopeHostState')}</dt><dd><code>{row.hostState}</code></dd></div>}
          {row.block && <div><dt>{t('intelligence.scopeBlock')}</dt><dd><code>{row.block}</code></dd></div>}
          <div><dt>{t('intelligence.tierLabel')}</dt><dd><code>{row.tier}</code></dd></div>
          <div><dt>{t('intelligence.availabilityLabel')}</dt>
            <dd><code>{row.controlFault ? `${row.availability} · ${row.controlFault}` : row.availability}</code></dd></div>
          {typeof row.generation === 'number' && <div><dt>{t('intelligence.generation')}</dt><dd>{formatNumber(row.generation)}</dd></div>}
          {ready.profiles.map(entry => <div key={entry.profile}>
            <dt>{label(PROFILE_KEYS, entry.profile)}</dt>
            <dd><code data-intelligence-part="profile" data-profile={entry.profile}>{entry.wiring.supported
              ? PROFILE_SUPPORTED : entry.wiring.reason}</code></dd>
          </div>)}
        </dl>
      </details>
      <WorkspaceIntelligenceEntries workspaceId={workspaceId} scope={scope} isActive={isActive} />
    </Card>}
  </section>;
}
