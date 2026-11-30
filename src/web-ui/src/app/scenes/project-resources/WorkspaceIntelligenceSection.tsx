import { useEffect, useRef, useState } from 'react';
import { Button, Card, Icon, Spinner, StatusPill } from '@openbitfun/ui';
import { useI18n } from '@/infrastructure/i18n';
import { isLocalSurface, type SurfaceScope } from '@/infrastructure/peer-device/deviceSurface';
import { workspaceIntelligenceAPI, workspaceIntelligenceFailure, workspaceIntelligenceRefusalKind,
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
 * The entries block below it is the section's only mutation: it lists the human entries
 * this workspace stores and withdraws one under a confirmed, revision-checked delete.
 * It renders only once the state block has a host to speak for, so a missing capability
 * hides both and neither block writes when the host cannot answer.
 *
 * The card's one write entry point for the switch itself is the Enable action in the
 * section header. It appears only on a local surface whose tier is `off`, is disabled
 * with its localized reason when the row cannot be enabled, and asks the page to open
 * the enable dialog instead of reading a preview here; the page then bumps `reloadToken`
 * so this card re-reads the state the host now holds.
 */
type Snapshot =
  | { status: 'loading' }
  | { status: 'hidden' }
  | { status: 'failed'; kind: WorkspaceIntelligenceRefusalKind; reason: string; message: string | null }
  | { status: 'ready'; hostState: string; scopeStatus: WorkspaceIntelligenceScopeStatus };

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
  const generation = useRef(0);
  const workspaceId = workspace.id;
  const local = isLocalSurface(scope.surfaceId);

  useEffect(() => {
    const order = generation.current + 1;
    generation.current = order;
    if (!isActive) return;
    const current = () => order === generation.current && scope.isCurrent();
    setSnapshot({ status: 'loading' });
    void (async () => {
      try {
        const status = await workspaceIntelligenceAPI.getStatus();
        if (!current()) return;
        // A host that holds no intelligence owner shows no section at all: this is
        // a missing capability, not a failure of this workspace.
        if (!status.surfaceAvailable) { setSnapshot({ status: 'hidden' }); return; }
        const scopeStatus = status.scopes.find(row => row.workspaceId === workspaceId)
          ?? await workspaceIntelligenceAPI.getScopeStatus(workspaceId);
        if (!current()) return;
        setSnapshot({ status: 'ready', hostState: status.hostState, scopeStatus });
      } catch (error) {
        if (!current()) return;
        const failure = workspaceIntelligenceFailure(error);
        setSnapshot({
          status: 'failed',
          kind: workspaceIntelligenceRefusalKind(failure),
          reason: failure.detail ? `${failure.code}: ${failure.detail}` : failure.code,
          message: failure.message,
        });
      }
    })();
    return () => { generation.current = order + 1; };
  }, [isActive, scope, workspaceId, revision, reloadToken]);

  if (snapshot.status === 'hidden') return null;
  const ready = snapshot.status === 'ready' ? snapshot : undefined;
  const row = ready?.scopeStatus;
  const label = (keys: Record<string, string>, code: string) => keys[code] ? t(keys[code]) : code;
  const retry = () => setRevision(value => value + 1);
  // Enable exists only where the host can do the work: a local surface whose switch is
  // off. A row that cannot be enabled keeps the action, disabled, and says why — an
  // unavailable host is never hidden behind a silent no-op.
  const showsEnable = row !== undefined && local && row.tier === 'off';
  const enableBlocker = row === undefined || !showsEnable ? undefined
    : row.availability !== 'available' ? label(AVAILABILITY_KEYS, row.availability)
      : row.controlFault ?? undefined;
  const blocked = showsEnable && enableBlocker !== undefined;
  return <section className="project-resources__section" data-openbitfun-scene="project-resources"
    data-openbitfun-part="intelligence" aria-label={t('intelligence.title')} aria-busy={snapshot.status === 'loading'}>
    <ProjectResourceSectionHeader title={t('intelligence.title')} actions={showsEnable
      ? <Button className="project-resources__section-action" variant="text" size="sm" disabled={blocked}
        leadingIcon={<Icon name="spark" size="sm" />} data-intelligence-part="enable"
        onClick={() => { if (!blocked) onEnableRequested(); }}>{t('intelligence.enable.action')}</Button>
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
      {(blocked || partitionPending || row.bindingReviewRequired || row.migration) && <div className="project-intelligence__statuses">
        {blocked && <p className="project-intelligence__status" role="status" data-intelligence-part="enableBlocked">
          {t('intelligence.enable.unavailable', { reason: enableBlocker })}
        </p>}
        {partitionPending && <p className="project-intelligence__status" role="status" data-intelligence-part="partitionPending">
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
        </dl>
      </details>
      <WorkspaceIntelligenceEntries workspaceId={workspaceId} scope={scope} isActive={isActive} />
    </Card>}
  </section>;
}
