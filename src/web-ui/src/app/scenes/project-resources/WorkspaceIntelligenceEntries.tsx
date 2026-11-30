import { useEffect, useRef, useState } from 'react';
import { Button, Icon, Spinner, StatusPill, captureConfirmationAnchor } from '@openbitfun/ui';
import { confirmDialog } from '@/infrastructure/confirm-dialog';
import { useI18n } from '@/infrastructure/i18n';
import { isLocalSurface, type SurfaceScope } from '@/infrastructure/peer-device/deviceSurface';
import { isDeletableEntryState, workspaceIntelligenceAPI, workspaceIntelligenceFailure, workspaceIntelligenceRefusalKind,
  type WorkspaceIntelligenceEntryReport,
  type WorkspaceIntelligenceRefusalKind } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';

/**
 * The human entries of the browsed workspace, list and withdraw only.
 *
 * The block reads the host's `list_entries` projection once per activation and never
 * polls: a workspace with no anchor answers an empty list, which is the empty state,
 * while a refused or failed read answers the same localized copy and technical details
 * the status block uses. Every stored state is rendered as it arrives — a state, a
 * kind or a code this build does not know stays its raw text instead of blanking the
 * row or crashing the block — and only `active`, `pending` and `conflict` carry a
 * delete affordance, because those are the three states a withdrawal may leave.
 *
 * The delete is a withdrawal, so the row stays listed: the host answers void, stores
 * `withdrawn` with the revision the caller handed back plus one, and this block applies
 * exactly that transition to the row it already has. A `revision_conflict` or a
 * `cursor_conflict` means another writer changed the partition while the user was
 * looking, so the block lists again and says so once instead of retrying the write.
 *
 * A refusal that names this one entry — exactly `already_terminal`, `not_found`,
 * `not_human_entry` and `partition_unavailable` — is not a failure of the list: the block
 * keeps every row it paints and marks only the refused one with an inline line, its
 * localized reason beside the raw code in that row's own technical details. Anything
 * else — a workspace that closed, a host scope code, a transport code, a Peer refusal —
 * still fails the whole block, because then no row can be trusted to be current. The
 * inline line clears when the user retries that row's delete, when the list re-reads,
 * and on remount.
 *
 * Deleting is destructive, so it confirms first through the shared confirm dialog the
 * project's directory removal already uses, anchored on the control that opened it.
 *
 * Both commands are `Unsupported` / `OperatorOnly` in the Product Operation Registry, so
 * the block is gated on the local surface: under a Peer surface it renders the localized
 * unsupported line without issuing a call that host would refuse, and it never falls back
 * to this computer's entries.
 */
type Snapshot =
  | { status: 'loading' }
  | { status: 'failed'; kind: WorkspaceIntelligenceRefusalKind; reason: string; message: string | null }
  | { status: 'ready'; entries: WorkspaceIntelligenceEntryReport[] };

/** One refused withdrawal this block keeps beside the row it belongs to. */
interface EntryFailure {
  /** The stable refusal code, localized when this build knows it. */
  code: string;
  /** `<code>` or `<code>: <detail>`, the stable pair the row's details disclose. */
  reason: string;
  /** The transport's own text, disclosed inside the row and never inlined. */
  message: string | null;
}

const STATE_KEYS: Record<string, string> = {
  active: 'intelligence.entries.state.active',
  pending: 'intelligence.entries.state.pending',
  conflict: 'intelligence.entries.state.conflict',
  superseded: 'intelligence.entries.state.superseded',
  invalidated: 'intelligence.entries.state.invalidated',
  expired: 'intelligence.entries.state.expired',
  withdrawn: 'intelligence.entries.state.withdrawn',
  unknown_retained: 'intelligence.entries.state.unknown_retained',
};

const KIND_KEYS: Record<string, string> = {
  goal: 'intelligence.entries.kind.goal',
  knowledge: 'intelligence.entries.kind.knowledge',
  relation: 'intelligence.entries.kind.relation',
  commitment: 'intelligence.entries.kind.commitment',
  action: 'intelligence.entries.kind.action',
  gap: 'intelligence.entries.kind.gap',
};

/** The two entry refusals that mean "the partition moved", not "this request is wrong". */
const REREAD_ENTRY_CODES = new Set(['revision_conflict', 'cursor_conflict']);

/**
 * The four refusals that name this one entry, and the only four reasons this build
 * spells.
 *
 * One table owns both facts on purpose: a code is per-entry exactly when this block knows
 * how to say what it means, so the inline line never reuses a localized sentence for a
 * code it cannot describe, and no raw code can reach that sentence. Everything outside
 * this table — a workspace that closed, a host scope code, a transport code, a Peer
 * refusal — is a block-level answer that leaves no row this block could still vouch for,
 * so it keeps the whole-block failure rendering. `revision_conflict` and `cursor_conflict`
 * never reach this table because {@link REREAD_ENTRY_CODES} answers them first.
 */
const ENTRY_FAILURE_KEYS: Record<string, string> = {
  already_terminal: 'intelligence.entries.failure.already_terminal',
  not_found: 'intelligence.entries.failure.not_found',
  not_human_entry: 'intelligence.entries.failure.not_human_entry',
  partition_unavailable: 'intelligence.entries.failure.partition_unavailable',
};

/** The per-entry refusal set, derived from the one table so the two can never drift. */
const PER_ENTRY_REFUSAL_CODES = new Set(Object.keys(ENTRY_FAILURE_KEYS));

/** The observation time the shared date helper formats, in the page's compact shape. */
const OBSERVED_FORMAT = { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' } as const;

function machineTime(unixMs: number): string | undefined {
  const date = new Date(unixMs);
  return Number.isNaN(date.getTime()) ? undefined : date.toISOString();
}

export function WorkspaceIntelligenceEntries({ workspaceId, scope, isActive }: {
  workspaceId: string; scope: SurfaceScope; isActive: boolean;
}) {
  const { t, formatDate } = useI18n('scenes/project-resources');
  const [snapshot, setSnapshot] = useState<Snapshot>({ status: 'loading' });
  const [changed, setChanged] = useState(false);
  const [failures, setFailures] = useState<Record<string, EntryFailure>>({});
  const [deletingId, setDeletingId] = useState<string | null>(null);
  const [revision, setRevision] = useState(0);
  const generation = useRef(0);
  const pending = useRef(false);
  const mounted = useRef(true);
  const latest = useRef({ isActive, scope, workspaceId });
  latest.current = { isActive, scope, workspaceId };
  const local = isLocalSurface(scope.surfaceId);

  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);

  const stillCurrent = () => mounted.current && latest.current.isActive
    && latest.current.scope.isCurrent() && latest.current.workspaceId === workspaceId;

  useEffect(() => {
    const order = generation.current + 1;
    generation.current = order;
    // Both entry commands are local-only, so a refused call is never issued: a host
    // that answers a peer surface is not a source of this computer's entries.
    if (!isActive || !local) return;
    const current = () => order === generation.current && scope.isCurrent();
    setSnapshot({ status: 'loading' });
    // A fresh list answers for every row, so no earlier inline refusal survives it.
    setFailures({});
    void (async () => {
      try {
        const entries = await workspaceIntelligenceAPI.listEntries(workspaceId);
        if (!current()) return;
        setSnapshot({ status: 'ready', entries });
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
  }, [isActive, local, scope, workspaceId, revision]);

  const reload = () => setRevision(value => value + 1);

  const withdraw = async (entry: WorkspaceIntelligenceEntryReport, trigger?: HTMLElement) => {
    if (pending.current || !stillCurrent() || !isDeletableEntryState(entry.state)) return;
    pending.current = true;
    try {
      const confirmed = await confirmDialog({
        anchor: captureConfirmationAnchor(trigger),
        title: t('intelligence.entries.deleteTitle'),
        message: t('intelligence.entries.deleteMessage'),
        type: 'warning',
        confirmDanger: true,
        confirmText: t('intelligence.entries.deleteConfirm'),
      });
      if (!confirmed || !stillCurrent()) return;
      // Retrying this row's delete withdraws the line the last attempt left on it, and
      // only once the user really confirmed: dismissing the confirmation leaves the last
      // refusal where it was, because nothing was sent.
      setFailures(current => {
        if (!(entry.entryId in current)) return current;
        const remaining = { ...current };
        delete remaining[entry.entryId];
        return remaining;
      });
      setDeletingId(entry.entryId);
      setChanged(false);
      await workspaceIntelligenceAPI.deleteEntry(workspaceId, entry.entryId, entry.revision);
      if (!stillCurrent()) return;
      // The host answers void and stores exactly this transition: same statement, same
      // observation time, `withdrawn`, and the revision the caller handed back plus one.
      const withdrawn: WorkspaceIntelligenceEntryReport = { ...entry, state: 'withdrawn', revision: entry.revision + 1 };
      setSnapshot(state => state.status === 'ready'
        ? { status: 'ready', entries: state.entries.map(row => row.entryId === entry.entryId ? withdrawn : row) }
        : state);
    } catch (error) {
      if (!stillCurrent()) return;
      const failure = workspaceIntelligenceFailure(error);
      if (REREAD_ENTRY_CODES.has(failure.code)) {
        // Another writer moved the partition: list again and let the user re-decide
        // instead of retrying the withdrawal they did not see the state of.
        setChanged(true);
        reload();
        return;
      }
      const reason = failure.detail ? `${failure.code}: ${failure.detail}` : failure.code;
      if (PER_ENTRY_REFUSAL_CODES.has(failure.code)) {
        // The host refused this one entry, not the list: every other row still answers
        // for itself, so only this row gains the line and the list stays as it was.
        setFailures(current => ({ ...current, [entry.entryId]: { code: failure.code, reason, message: failure.message } }));
        return;
      }
      // Anything else means no row of this list can be vouched for any more.
      setSnapshot({ status: 'failed', kind: workspaceIntelligenceRefusalKind(failure), reason, message: failure.message });
    } finally {
      pending.current = false;
      if (mounted.current) setDeletingId(null);
    }
  };

  // A code this build knows is localized; every other code stays its raw text, and a
  // stored blank still paints one placeholder glyph instead of an empty cell.
  const label = (keys: Record<string, string>, code: string) => {
    const key = keys[code];
    if (key) return t(key);
    return code.trim() ? code : '—';
  };
  const refused = snapshot.status === 'failed' ? snapshot : undefined;
  return <div className="project-intelligence__entries" data-intelligence-part="entries"
    aria-label={t('intelligence.entries.title')} aria-busy={snapshot.status === 'loading'}>
    <h3 className="project-intelligence__entries-title">{t('intelligence.entries.title')}</h3>
    {!local && <p className="project-intelligence__status" role="status" data-intelligence-part="entriesUnsupportedRemote">
      {t('intelligence.unsupportedRemote')}
    </p>}
    {local && changed && <p className="project-intelligence__status" role="status" data-intelligence-part="entriesChanged">
      {t('intelligence.entries.changed')}
    </p>}
    {local && snapshot.status === 'loading' && <div className="project-resources__load" role="status">
      <Spinner size="sm" /><span>{t('loading')}</span>
    </div>}
    {local && refused && <>
      <div className="project-resources__load" role="alert">
        <span data-intelligence-part="entriesUnavailableReason">{refused.kind === 'unsupported_remote'
          ? t('intelligence.unsupportedRemote')
          : t('intelligence.unavailable', { reason: refused.reason })}</span>
        <Button variant="text" size="sm" onClick={reload}>{t('retry')}</Button>
      </div>
      {refused.message && <details className="project-intelligence__details" data-intelligence-part="refusalDetails">
        <summary>{t('intelligence.technicalDetails')}</summary>
        <dl className="project-intelligence__facts">
          <div>
            <dt>{t('intelligence.refusalMessage')}</dt>
            <dd><code data-intelligence-part="refusalMessage">{refused.message}</code></dd>
          </div>
        </dl>
      </details>}
    </>}
    {local && snapshot.status === 'ready' && (snapshot.entries.length === 0
      ? <p className="project-intelligence__empty" data-intelligence-part="entriesEmpty">{t('intelligence.entries.empty')}</p>
      : <ul className="project-intelligence__entry-list">
        {snapshot.entries.map(entry => {
          const deletable = isDeletableEntryState(entry.state);
          const failure = failures[entry.entryId];
          return <li className="project-intelligence__entry" key={entry.entryId}
            data-intelligence-part="entry" data-entry-state={entry.state} data-entry-deletable={deletable ? 'true' : 'false'}
            data-entry-failed={failure ? 'true' : 'false'}>
            <span className="project-intelligence__entry-statement" data-intelligence-part="entryStatement">{entry.statement}</span>
            <span className="project-intelligence__entry-meta">
              <StatusPill tone={entry.state === 'withdrawn' ? 'neutral' : 'info'} data-intelligence-part="entryState">
                {label(STATE_KEYS, entry.state)}
              </StatusPill>
              <span className="project-intelligence__code" data-intelligence-part="entryKind">{label(KIND_KEYS, entry.kind)}</span>
              <time className="project-intelligence__code" data-intelligence-part="entryObservedAt" dateTime={machineTime(entry.observedAtUnixMs)}>
                {t('intelligence.entries.observedAt', { date: formatDate(entry.observedAtUnixMs, OBSERVED_FORMAT) })}
              </time>
            </span>
            {deletable && <Button className="project-intelligence__entry-delete" variant="text" size="sm" tone="danger"
              leadingIcon={<Icon name="delete" size="sm" />} loading={deletingId === entry.entryId}
              aria-label={t('intelligence.entries.deleteAria', { statement: entry.statement })}
              onClick={event => void withdraw(entry, event.currentTarget)}>{t('intelligence.entries.delete')}</Button>}
            {failure && <div className="project-intelligence__entry-failure" role="alert" data-intelligence-part="entryFailure">
              <span data-intelligence-part="entryFailureReason">{t('intelligence.entries.withdrawFailed', {
                // The set that let this line through is this table, so every code that can
                // reach it has a localized reason and the raw-code arm is unreachable.
                reason: ENTRY_FAILURE_KEYS[failure.code] ? t(ENTRY_FAILURE_KEYS[failure.code]) : failure.code,
              })}</span>
              <details className="project-intelligence__details" data-intelligence-part="entryFailureDetails">
                <summary>{t('intelligence.technicalDetails')}</summary>
                <dl className="project-intelligence__facts">
                  <div>
                    <dt>{t('intelligence.entries.failureCode')}</dt>
                    <dd><code data-intelligence-part="entryFailureCode">{failure.reason}</code></dd>
                  </div>
                  {failure.message && <div>
                    <dt>{t('intelligence.refusalMessage')}</dt>
                    <dd><code data-intelligence-part="entryFailureMessage">{failure.message}</code></dd>
                  </div>}
                </dl>
              </details>
            </div>}
          </li>;
        })}
      </ul>)}
  </div>;
}
