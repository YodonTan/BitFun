import { useEffect, useId, useRef, useState, useSyncExternalStore, type KeyboardEvent } from 'react';
import { Alert, Button, Dialog, DialogBody, DialogClose, DialogDescription, DialogFooter, DialogHeader,
  DialogHeading, DialogTitle, Radio, Spinner, StatusPill, captureConfirmationAnchor } from '@openbitfun/ui';
import { confirmDialog } from '@/infrastructure/confirm-dialog';
import { useI18n } from '@/infrastructure/i18n';
import { getActiveSurfaceScope, onSurfaceActivated } from '@/infrastructure/peer-device/deviceSurface';
import { workspaceIntelligenceAPI, workspaceIntelligenceFailure, workspaceIntelligenceRefusalKind,
  type WorkspaceIntelligenceAssignment,
  type WorkspaceIntelligenceConfirmReport,
  type WorkspaceIntelligenceLegacyPreview,
  type WorkspaceIntelligenceRefusalKind } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import './WorkspaceIntelligenceEnableDialog.scss';

/**
 * The one confirmed OFF-to-ON enable of the browsed workspace.
 *
 * The dialog owns the whole host conversation the state card must not start itself:
 * one `preview_legacy` read, the migration decision every unattributed legacy item
 * needs, then `prepare_enable` followed by `confirm_enable`. Nothing is written before
 * the user confirms, and a workspace with nothing to migrate is confirmed through the
 * shared confirm dialog rather than through a decision this surface would have to
 * invent.
 *
 * Three properties keep the flow honest:
 *
 * - The preview is fenced by a generation counter, the surface scope captured when the
 *   dialog mounted, and the mounted flag, so a read that settles after a device switch,
 *   a workspace change or a re-preview paints nothing.
 * - A rejection keeps the dialog open with the localized reason; the transport's own
 *   refusal text stays inside the technical-details disclosure. `source_changed` is the
 *   one refusal that invalidates the decisions themselves, so it re-reads the preview
 *   and resets every choice instead of asking the user to repeat them on a dead source.
 * - The host holds the queued preparation until this dialog confirms or cancels it, and no
 *   pass expires it, so every close releases it best-effort: the close button, Escape, the
 *   overlay, and the unmount a tab deactivation or a project switch performs. A failure to
 *   release never keeps the surface open, and a confirmation that already succeeded is
 *   never cancelled afterwards.
 * - The host's `already_enabled` answer is an acceptance, not a failure: it means an
 *   earlier confirmation was applied while its answer never arrived, so the dialog reports
 *   the accepted outcome instead of offering a retry that could only fail the same way.
 *
 * Both commands that would write are registered local-only, so the page only opens this
 * dialog on the local surface; the fence is kept anyway, because a surface that moves
 * mid-flow must not talk to the device it left.
 */
type Snapshot =
  | { status: 'previewing' }
  | { status: 'choosing'; preview: WorkspaceIntelligenceLegacyPreview }
  | { status: 'failed'; kind: WorkspaceIntelligenceRefusalKind; reason: string; message: string | null };

/** The two decisions this page can take for one unattributed legacy item. */
type EnableChoice = 'keep_shared' | 'defer_recall';

const ENABLED_CHOICES: EnableChoice[] = ['keep_shared', 'defer_recall'];

const CHOICE_KEYS: Record<EnableChoice, string> = {
  keep_shared: 'intelligence.enable.choice.keep_shared',
  defer_recall: 'intelligence.enable.choice.defer_recall',
};

const KIND_KEYS: Record<string, string> = {
  legacy_row: 'intelligence.enable.kind.legacy_row',
  ad_hoc_note: 'intelligence.enable.kind.ad_hoc_note',
};

const REASON_KEYS: Record<string, string> = {
  unnormalizable_path: 'intelligence.enable.reason.unnormalizable_path',
  no_workspace_field: 'intelligence.enable.reason.no_workspace_field',
};

/**
 * The code the host answers a confirmation with when the legacy source no longer matches
 * the fingerprint the decision recorded (`ConfirmRefusal::SourceChanged` in Core, carried
 * as `AppRefusal::SourceChanged` by the facade).
 */
const SOURCE_CHANGED_CODE = 'source_changed';

/**
 * The code the host answers when the switch already reads on
 * (`ConfirmRefusal::AlreadyEnabled` and `InitialEnableRefusal::AlreadyEnabled`, both
 * carried as `AppRefusal::AlreadyEnabled`). It is not a failure of this attempt: the
 * record is exactly what this dialog asked for, most likely because an earlier
 * confirmation of the same decision was applied while its answer never arrived.
 */
const ALREADY_ENABLED_CODE = 'already_enabled';

/** One key per confirmation, so a retried decision is recognized instead of applied twice. */
function newIdempotencyKey(): string {
  const uuid = globalThis.crypto?.randomUUID?.();
  if (uuid) return uuid;
  // A WebView without `randomUUID` still needs a distinct key: the value is stored
  // verbatim and compared for equality, so any unique string is a valid identity.
  return `decision-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 12)}`;
}

/** Whether this preview holds anything a decision has to speak about. */
function hasLegacy(preview: WorkspaceIntelligenceLegacyPreview): boolean {
  return preview.attributed.length > 0 || preview.unattributed.length > 0 || preview.fingerprint.dbPresent;
}

/** Everything the page supplies: the target workspace and the two flow edges. */
export interface WorkspaceIntelligenceEnableDialogProps {
  workspaceId: string;
  workspaceName: string;
  isOpen: boolean;
  onClose: () => void;
  /** The confirmed answer: which outcome the host stored, for the card to show. */
  onEnabled: (report: WorkspaceIntelligenceConfirmReport) => void;
}

export function WorkspaceIntelligenceEnableDialog({ workspaceId, workspaceName, isOpen, onClose, onEnabled }:
  WorkspaceIntelligenceEnableDialogProps) {
  const { t, formatNumber } = useI18n('scenes/project-resources');
  const scope = useSyncExternalStore(onSurfaceActivated, getActiveSurfaceScope, getActiveSurfaceScope);
  const ownerScope = useRef(scope).current;
  const latest = useRef({ isOpen, workspaceId, onClose, onEnabled });
  latest.current = { isOpen, workspaceId, onClose, onEnabled };
  const [snapshot, setSnapshot] = useState<Snapshot>({ status: 'previewing' });
  const [choices, setChoices] = useState<Record<number, EnableChoice>>({});
  const [submitting, setSubmitting] = useState(false);
  const [sourceChanged, setSourceChanged] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const generation = useRef(0);
  const pending = useRef(false);
  const prepared = useRef(false);
  const confirmed = useRef(false);
  const mounted = useRef(true);
  const surfaceRef = useRef<HTMLDivElement | null>(null);
  const groupId = useId();
  const run = useRef<(preview: WorkspaceIntelligenceLegacyPreview,
    assignments: WorkspaceIntelligenceAssignment[], askFirst: boolean) => void>(() => undefined);

  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);

  // The host holds a prepared tenure until this surface confirms or releases it, and no
  // pass expires it, so an unreleased one refuses every later attempt as busy. The page
  // can unmount this dialog while a failure is still on screen — deactivating the tab or
  // switching to another project does exactly that — so the release is a lifetime
  // cleanup and not only a close-button concern. `prepared` is flipped before the call,
  // so this cleanup and `requestClose` can never both release the same tenure.
  useEffect(() => () => {
    if (!prepared.current || confirmed.current) return;
    prepared.current = false;
    void workspaceIntelligenceAPI.cancelEnable(workspaceId).catch(() => undefined);
  }, [workspaceId]);

  // A fresh open, or another workspace, starts with no decision carried over.
  useEffect(() => { setChoices({}); setSourceChanged(false); }, [isOpen, workspaceId]);

  useEffect(() => {
    if (!isOpen) return;
    const order = generation.current + 1;
    generation.current = order;
    const current = () => order === generation.current && mounted.current
      && latest.current.isOpen && ownerScope.isCurrent();
    setChoices({});
    setSnapshot({ status: 'previewing' });
    void (async () => {
      try {
        const preview = await workspaceIntelligenceAPI.previewLegacy(workspaceId);
        if (!current()) return;
        // A source with nothing to migrate needs no decision, so the switch alone is
        // confirmed through the shared dialog the rest of the page already uses.
        if (!hasLegacy(preview)) { run.current(preview, [], true); return; }
        setSnapshot({ status: 'choosing', preview });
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
  }, [isOpen, workspaceId, attempt, ownerScope]);

  const stillOpen = () => mounted.current && latest.current.isOpen
    && latest.current.workspaceId === workspaceId && ownerScope.isCurrent();

  const enable = async (preview: WorkspaceIntelligenceLegacyPreview,
    assignments: WorkspaceIntelligenceAssignment[], askFirst: boolean) => {
    if (pending.current || !stillOpen()) return;
    pending.current = true;
    setSubmitting(true);
    setSourceChanged(false);
    try {
      if (askFirst) {
        const accepted = await confirmDialog({
          anchor: captureConfirmationAnchor(surfaceRef.current),
          title: t('intelligence.enable.confirmTitle', { name: workspaceName }),
          message: t('intelligence.enable.confirmMessage'),
          type: 'warning',
          confirmText: t('intelligence.enable.confirm'),
        });
        if (!stillOpen()) return;
        if (!accepted) { latest.current.onClose(); return; }
      }
      // The flag is set before the call: a transport failure can still have queued the
      // preparation on the host, and the host holds it until it is confirmed or released.
      prepared.current = true;
      await workspaceIntelligenceAPI.prepareEnable(workspaceId);
      if (!stillOpen()) return;
      const report = await workspaceIntelligenceAPI.confirmEnable(workspaceId, {
        idempotencyKey: newIdempotencyKey(),
        decidedAtUnixMs: Date.now(),
        source: preview.fingerprint,
        assignments,
      });
      if (!stillOpen()) return;
      confirmed.current = true;
      prepared.current = false;
      latest.current.onEnabled(report);
      latest.current.onClose();
    } catch (error) {
      if (!stillOpen()) return;
      const failure = workspaceIntelligenceFailure(error);
      if (failure.code === ALREADY_ENABLED_CODE) {
        // The switch already reads on, which is what this dialog was asking for: the
        // record is enabled, so re-offering a Retry would only fail again as
        // `already_enabled`. The refusal carries no generation, so the report mirrors the
        // shape the host itself answers for a real `already_confirmed` instead of
        // inventing one, and the page re-reads the state it now holds.
        confirmed.current = true;
        prepared.current = false;
        latest.current.onEnabled({ outcome: 'already_confirmed', generation: null, intelligent: null });
        latest.current.onClose();
        return;
      }
      if (failure.code === SOURCE_CHANGED_CODE) {
        // The decisions were taken on a source that no longer exists, so not one of them
        // can be sent again: re-preview from scratch and let every choice be made again.
        setSourceChanged(true);
        setAttempt(value => value + 1);
        return;
      }
      setSnapshot({
        status: 'failed',
        kind: workspaceIntelligenceRefusalKind(failure),
        reason: failure.detail ? `${failure.code}: ${failure.detail}` : failure.code,
        message: failure.message,
      });
    } finally {
      pending.current = false;
      if (mounted.current) setSubmitting(false);
    }
  };
  run.current = enable;

  const requestClose = () => {
    // The single-flight truth is the pending ref; the state only mirrors it into paint.
    if (submitting || pending.current) return;
    if (prepared.current && !confirmed.current) {
      // Best effort: the host answers `cancelled = false` when nothing was queued, and a
      // failed release must never keep the surface open.
      prepared.current = false;
      void workspaceIntelligenceAPI.cancelEnable(workspaceId).catch(() => undefined);
    }
    latest.current.onClose();
  };

  const retry = () => { setSourceChanged(false); setAttempt(value => value + 1); };

  const preview = snapshot.status === 'choosing' ? snapshot.preview : undefined;
  const assignments: WorkspaceIntelligenceAssignment[] = preview
    ? preview.unattributed.flatMap((row, index) => {
      const choice = choices[index];
      return choice ? [{ kind: choice, key: row.key, workspace: null }] : [];
    })
    : [];
  const readyToConfirm = preview !== undefined && assignments.length === preview.unattributed.length;
  const label = (keys: Record<string, string>, code: string) => {
    const key = keys[code];
    if (key) return t(key);
    return code.trim() ? code : '—';
  };
  const moveChoice = (event: KeyboardEvent<HTMLDivElement>, index: number) => {
    if (submitting) return;
    const radios = Array.from(event.currentTarget.querySelectorAll<HTMLInputElement>('input[type="radio"]'))
      .filter(radio => !radio.disabled);
    if (radios.length === 0) return;
    // A key event that did not come from a radio (a group-level focus, or a target React
    // did not match) has no position, so a forward key starts at the first option and a
    // backward key at the last instead of skipping one.
    const at = radios.findIndex(radio => radio === event.target);
    let next: number;
    if (event.key === 'Home') next = 0;
    else if (event.key === 'End') next = radios.length - 1;
    else if (event.key === 'ArrowRight' || event.key === 'ArrowDown') next = at === -1 ? 0 : (at + 1) % radios.length;
    else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') next = at === -1 ? radios.length - 1 : (at + radios.length - 1) % radios.length;
    else return;
    event.preventDefault();
    setChoices(state => ({ ...state, [index]: radios[next].value as EnableChoice }));
    radios[next].focus({ preventScroll: true });
  };

  return <Dialog ref={surfaceRef} open={isOpen} size="md" className="project-intelligence-enable"
    aria-busy={submitting} onOpenChange={open => { if (!open) requestClose(); }}>
    <DialogHeader>
      <DialogHeading>
        <DialogTitle>{t('intelligence.enable.title', { name: workspaceName })}</DialogTitle>
        <DialogDescription>{t('intelligence.enable.description')}</DialogDescription>
      </DialogHeading>
      <DialogClose aria-label={t('intelligence.enable.close')} data-intelligence-enable-part="close" disabled={submitting} />
    </DialogHeader>
    <DialogBody className="project-intelligence-enable__body">
      {sourceChanged && <Alert tone="warning" data-intelligence-enable-part="sourceChanged"
        message={t('intelligence.enable.sourceChanged')} />}
      {snapshot.status === 'previewing' && <div className="project-intelligence-enable__load" role="status"
        data-intelligence-enable-part="previewing" data-openbitfun-scene="project-resources"
        data-openbitfun-part="intelligenceEnablePreview">
        <Spinner size="sm" /><span>{t('intelligence.enable.previewing')}</span>
      </div>}
      {snapshot.status === 'failed' && <>
        <div className="project-intelligence-enable__load" role="alert"
          data-openbitfun-scene="project-resources" data-openbitfun-part="intelligenceEnableFailure">
          <span data-intelligence-enable-part="failureReason">{snapshot.kind === 'unsupported_remote'
            ? t('intelligence.unsupportedRemote')
            : t('intelligence.enable.failed', { reason: snapshot.reason })}</span>
        </div>
        {snapshot.message && <details className="project-intelligence-enable__details" data-intelligence-enable-part="failureDetails"
          data-openbitfun-scene="project-resources" data-openbitfun-part="intelligenceEnableDetails">
          <summary>{t('intelligence.technicalDetails')}</summary>
          <dl className="project-intelligence-enable__facts">
            <div>
              <dt>{t('intelligence.refusalMessage')}</dt>
              <dd><code data-intelligence-enable-part="refusalMessage">{snapshot.message}</code></dd>
            </div>
          </dl>
        </details>}
      </>}
      {preview && <>
        <p className="project-intelligence-enable__summary" data-intelligence-enable-part="attributedSummary"
          data-openbitfun-scene="project-resources" data-openbitfun-part="intelligenceEnableSummary">
          {t('intelligence.enable.attributed', { count: formatNumber(preview.attributed.length) })}
        </p>
        {preview.unattributed.length > 0 && <>
          <p className="project-intelligence-enable__hint" data-intelligence-enable-part="unattributedHint">
            {t('intelligence.enable.unattributedHint')}
          </p>
          <ul className="project-intelligence-enable__rows"
            data-openbitfun-scene="project-resources" data-openbitfun-part="intelligenceEnableChoices">
            {preview.unattributed.map((row, index) => {
              const headId = `${groupId}-row-${index}`;
              return <li className="project-intelligence-enable__row" key={`${index}-${row.key}`}
                data-intelligence-enable-part="unattributedRow" data-row-kind={row.kind} data-row-key={row.key}>
                <div className="project-intelligence-enable__row-head" id={headId}>
                  <code className="project-intelligence-enable__row-key" data-intelligence-enable-part="unattributedKey">{row.key}</code>
                  <span className="project-intelligence-enable__row-meta">
                    <StatusPill tone="neutral" data-intelligence-enable-part="unattributedKind">{label(KIND_KEYS, row.kind)}</StatusPill>
                    <span className="project-intelligence-enable__row-reason" data-intelligence-enable-part="unattributedReason">
                      {label(REASON_KEYS, row.reason)}
                    </span>
                  </span>
                </div>
                <div className="project-intelligence-enable__choices" role="radiogroup" aria-labelledby={headId}
                  data-intelligence-enable-part="choiceGroup" onKeyDown={event => moveChoice(event, index)}>
                  {ENABLED_CHOICES.map(choice => <Radio key={choice} size="sm" name={`${groupId}-choice-${index}`}
                    value={choice} checked={choices[index] === choice} disabled={submitting}
                    label={t(CHOICE_KEYS[choice])} data-intelligence-enable-part="choice"
                    onCheckedChange={() => setChoices(state => ({ ...state, [index]: choice }))} />)}
                  {/* Assigning needs a target-workspace picker this page does not have yet,
                      so the third decision is shown, explained and never sent. */}
                  <Radio size="sm" name={`${groupId}-choice-${index}`} value="assign_to" checked={false} disabled
                    label={t('intelligence.enable.choice.assign_to')}
                    description={t('intelligence.enable.choice.assignToLater')} data-intelligence-enable-part="choiceDisabled" />
                </div>
              </li>;
            })}
          </ul>
        </>}
      </>}
    </DialogBody>
    <DialogFooter>
      {snapshot.status === 'failed' && <Button variant="fill" size="sm" disabled={submitting}
        data-intelligence-enable-part="retry" onClick={retry}>{t('retry')}</Button>}
      <Button variant="fill" size="sm" disabled={submitting}
        data-intelligence-enable-part="cancel" onClick={requestClose}>{t('intelligence.enable.cancel')}</Button>
      {preview && <Button variant="primary" size="sm" disabled={submitting || !readyToConfirm} loading={submitting}
        data-intelligence-enable-part="confirm" onClick={() => { run.current(preview, assignments, false); }}>
        {t('intelligence.enable.confirm')}</Button>}
    </DialogFooter>
  </Dialog>;
}
