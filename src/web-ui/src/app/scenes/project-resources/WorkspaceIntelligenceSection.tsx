import { useEffect, useRef, useState } from 'react';
import { Button, Card, Icon, Select, Spinner, StatusPill } from '@openbitfun/ui';
import { captureConfirmationAnchor } from '@openbitfun/ui';
import { confirmDialog } from '@/infrastructure/confirm-dialog';
import { useI18n } from '@/infrastructure/i18n';
import { isLocalSurface, type SurfaceScope } from '@/infrastructure/peer-device/deviceSurface';
import { workspaceIntelligenceAPI, workspaceIntelligenceFailure, workspaceIntelligenceRefusalKind,
  type WorkspaceIntelligenceModelOptions,
  type WorkspaceIntelligenceModelSelectionReport,
  type WorkspaceIntelligenceProfileDeclaration,
  type WorkspaceIntelligenceRefusalKind,
  type WorkspaceIntelligenceScopeStatus } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import { isRemoteWorkspace, type WorkspaceInfo } from '@/shared/types';
import { ProjectResourceSectionHeader } from './ProjectResourceSectionHeader';
import { WorkspaceIntelligenceEntries } from './WorkspaceIntelligenceEntries';
import { WorkspaceIntelligenceRules } from './WorkspaceIntelligenceRules';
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
 * The entries block below it lists the human entries this workspace stores and withdraws one
 * under a confirmed, revision-checked delete, and the rules block after it is the learning entry
 * point: one explicit scan, one progress reset, the decision gate of every proposal, the explicit
 * merge with its rollback, and the read-only history of what a human withdrew. Both render only
 * once the state block has a host to speak for, so a missing capability hides the whole card and
 * neither block writes when the host cannot answer.
 *
 * Between the two columns and the status lines the card also states two read-only facts:
 * whether this exact workspace holds a persisted cognition cursor — the state only, never
 * the cursor value, a token, a path or a partition key — and the SAVED enhancement domains
 * with their autonomy plus the saved approval mode. That second group is labelled as saved
 * configuration, because none of it says that a domain runs, that an approval happened or
 * when one would; an `auto_timeout` mode says instead that this version executes no
 * automatic approval, and no countdown or duration is rendered because the payload carries
 * none. `off` on a domain is a real stored state here, `unreadable` carries the policy's own
 * diagnostic code, and a saved domain that is active while the scope reads `off` gets one
 * extra line saying the saved configuration is not in effect. A `policy` of `null` means the
 * record could not be projected at all, which is not "every domain off", and a host built
 * before either field existed reports nothing for it instead of a value this card invents.
 * Both facts are display-only: the block holds no button, input, select, switch or slider,
 * and it is not a disclosure.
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

/**
 * The refusal a model action left, as the row renders it: the stable code a surface branches
 * on, the same code with its detail for the disclosure, and the transport's own text when the
 * rejection carried one. None of the three is ever inlined into localized copy.
 */
interface ModelFailure {
  code: string;
  reason: string;
  message: string | null;
}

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

/**
 * The one cursor state this build can name, and how. `absent` and `unavailable` are states
 * of the same read, never of a running cognition loop, and any other code a newer host
 * answers is rendered as its raw text instead of being folded into one of these.
 */
const CURSOR_STATE_KEYS: Record<string, string> = {
  persisted: 'intelligence.cursor.persisted',
  absent: 'intelligence.cursor.absent',
  unavailable: 'intelligence.cursor.unavailable',
};

/** The three enhancement domains, with the label this build has for each of them. */
const DOMAIN_KEYS: Record<string, string> = {
  memory: 'intelligence.domain.memory',
  cron: 'intelligence.domain.cron',
  collaboration: 'intelligence.domain.collaboration',
};

/** One domain's SAVED state. `off` is a real stored state here, not a fail-closed value. */
const DOMAIN_STATE_KEYS: Record<string, string> = {
  off: 'intelligence.domain.off',
  active: 'intelligence.domain.active',
  unreadable: 'intelligence.domain.unreadable',
};

/**
 * The SAVED autonomy upper bound of an active domain: what the stored setting permits, not
 * what any agent did under it.
 */
const AUTONOMY_KEYS: Record<string, string> = {
  recommend: 'intelligence.autonomy.recommend',
  low_risk_auto: 'intelligence.autonomy.low_risk_auto',
  preauthorized_auto: 'intelligence.autonomy.preauthorized_auto',
};

/** The SAVED approval mode of the same record, without the stored duration. */
const APPROVAL_KEYS: Record<string, string> = {
  off: 'intelligence.approval.off',
  recommend: 'intelligence.approval.recommend',
  auto_timeout: 'intelligence.approval.auto_timeout',
  unreadable: 'intelligence.approval.unreadable',
};

/** The token a wired profile row renders, beside the stable reason an unwired one does. */
const PROFILE_SUPPORTED = 'supported';

/**
 * The answer codes a bind or a clear may carry, one sentence each.
 *
 * Every one is an answer, not an error: a model this host cannot use, a clear that had nothing
 * to clear and a workspace that is not enabled all carry their own code, so they read as lines
 * about the selection instead of as a fault of the card. A code outside this table keeps its raw
 * text inside one generic sentence.
 */
const MODEL_ANSWER_KEYS: Record<string, string> = {
  bound: 'intelligence.model.code.bound',
  cleared: 'intelligence.model.code.cleared',
  nothing_selected: 'intelligence.model.code.nothing_selected',
  selection_unresolvable: 'intelligence.model.code.selection_unresolvable',
  blank_model_reference: 'intelligence.model.code.blank_model_reference',
  // This project's own pass holds this scope's registration, so the host answered without touching
  // the control record.
  scope_busy: 'intelligence.model.code.scope_busy',
  // A draining host refused the write before it touched the control record; the sentence is the one
  // this card already shows for a stopping host.
  stopping: 'intelligence.disable.notice.hostStopping',
};

/**
 * One workspace's in-flight governance-model write.
 *
 * `token` identifies the write that started the entry, so a late answer of an older write can
 * neither paint nor release a newer one, and `active` is false while the write still waits for its
 * confirmation: both controls are already disabled, but no control claims an answer is on its way.
 */
interface ModelFlight {
  kind: 'bind' | 'clear';
  token: number;
  active: boolean;
}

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
  // The governance model row: the models the host offers, the last answer a bind or a clear
  // gave, the inline failure of a refused one, and the two in-flight flags.
  const [models, setModels] = useState<WorkspaceIntelligenceModelOptions | null>(null);
  const [modelsFailure, setModelsFailure] = useState<string | null>(null);
  const [modelAnswer, setModelAnswer] = useState<string | null>(null);
  const [modelFailure, setModelFailure] = useState<ModelFailure | null>(null);
  // One in-flight model write per workspace: browsing another project is never blocked by this
  // one's bind or clear, this one's own write is never sent twice, and a late answer of an older
  // write can neither paint here nor release another workspace's.
  const [modelFlights, setModelFlights] = useState<Record<string, ModelFlight>>({});
  const modelFlightsRef = useRef<Record<string, ModelFlight>>({});
  const nextModelToken = useRef(0);
  // Bumped whenever the model truth can have moved (a settled bind or clear, and every scope
  // status re-read), so the one list read this card performs follows it instead of being cached
  // for the life of the card.
  const [modelListRevision, setModelListRevision] = useState(0);
  const workspaceId = workspace.id;
  const generation = useRef(0);
  const pending = useRef(false);
  const mounted = useRef(true);
  const quietRead = useRef(false);
  const awaitingOff = useRef(false);
  const latest = useRef({ isActive, scope, workspaceId });
  latest.current = { isActive, scope, workspaceId };
  const local = isLocalSurface(scope.surfaceId);
  const remote = isRemoteWorkspace(workspace);

  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);

  // The OFF feedback describes one workspace's switch, so browsing another project starts
  // this card without the previous project's line. The model row is one workspace's own
  // selection, so its last answer and its refused line start over with it.
  useEffect(() => {
    setNotice(null);
    setModelAnswer(null);
    setModelFailure(null);
  }, [workspaceId]);

  const stillCurrent = () => mounted.current && latest.current.isActive
    && latest.current.scope.isCurrent() && latest.current.workspaceId === workspaceId;

  /** Starts one model write for this workspace, or returns null while its own write is running. */
  const beginModelWrite = (kind: ModelFlight['kind'], active: boolean): ModelFlight | null => {
    if (modelFlightsRef.current[workspaceId]) return null;
    const token = nextModelToken.current + 1;
    nextModelToken.current = token;
    const own: ModelFlight = { kind, token, active };
    const next = { ...modelFlightsRef.current, [workspaceId]: own };
    modelFlightsRef.current = next;
    setModelFlights(next);
    return own;
  };
  /** Marks the started write as the one whose answer is awaited, once its confirmation was given. */
  const markModelWrite = (own: ModelFlight) => {
    if (!mounted.current || modelFlightsRef.current[workspaceId]?.token !== own.token) return;
    const next = { ...modelFlightsRef.current, [workspaceId]: { ...own, active: true } };
    modelFlightsRef.current = next;
    setModelFlights(next);
  };
  /** Releases exactly the write that started it; a newer write and every other workspace stay. */
  const endModelWrite = (own: ModelFlight) => {
    if (modelFlightsRef.current[workspaceId]?.token !== own.token) return;
    const next = { ...modelFlightsRef.current };
    delete next[workspaceId];
    modelFlightsRef.current = next;
    if (mounted.current) setModelFlights(next);
  };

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
        // A scope row this read just answered is also the moment the governance-model truth can
        // have moved (another window bound a model, a model was disabled in Settings), so the
        // model list is read again. It is a revision counter rather than a list here, so this
        // read cannot trigger another status read and the pair cannot loop.
        setModelListRevision(value => value + 1);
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

  // The governance model row reads the models this host offers for one workspace, and only
  // where it can render a choice at all: a local surface, a workspace this host governs (not a
  // remote one) and a scope that is not off. A Peer surface, a remote workspace and a card with
  // no scope row read nothing, so no host is asked to refuse.
  //
  // The read follows `modelListRevision`, which moves after every settled bind or clear and
  // after every scope status re-read, so the library a selector shows is never older than the
  // last thing this card learned. The list is kept across a refetch on purpose: the options a
  // host offered a moment ago are still the options it offered, and blanking them would make
  // the selector disappear and come back. The remaining limitation is that a model added,
  // removed or disabled in Settings is only visible once this panel re-reads — nothing here
  // polls or stays subscribed.
  const offersModelRow = snapshot.status === 'ready' && local && !remote
    && snapshot.scopeStatus.tier !== 'off';
  useEffect(() => {
    if (!offersModelRow) { setModels(null); setModelsFailure(null); return; }
    let cancelled = false;
    setModelsFailure(null);
    void (async () => {
      try {
        const listed = await workspaceIntelligenceAPI.listWorkspaceIntelligenceModels(workspaceId);
        if (!cancelled) setModels(listed);
      } catch (error) {
        // The row keeps its own line with the stable code instead of blanking the card: the
        // scope row this read failed beside is still what the host answered.
        if (!cancelled) setModelsFailure(workspaceIntelligenceFailure(error).code);
      }
    })();
    return () => { cancelled = true; };
  }, [offersModelRow, workspaceId, modelListRevision]);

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

  // The governance model row: the selection the host holds, the models it offers, and the two
  // actions this card may send. Every control is local-only and readable-control-only, because
  // the bind writes into the scope's own control record. A remote workspace is not governed
  // here at all, so its row degrades to one line instead of a round trip whose only answer
  // would be a refusal.
  //
  // `model` is optional *and* nullable in the projection, and both mean "no model": a host
  // that does not skip the field sends an explicit null for a row it never bound, so this
  // normalizes the two instead of testing one of them.
  const selection = row?.model ?? null;
  const modelName = selection ? selection.modelName ?? selection.modelId : null;
  // A remote workspace is refused by every one of these commands, so the row says so instead of
  // sending a call that can only come back refused. The surface fence and the workspace fence
  // are two facts: a local desktop UI can still be showing a workspace that lives elsewhere.
  const showsModelRow = row !== undefined && local && !remote && row.tier !== 'off';
  const modelReadable = showsModelRow && row.controlFault === null;
  // A remote workspace keeps the line that says why this card will not touch its governance
  // model, in the same place the row would be, but sends nothing to find out.
  const showsModelRemoteRefusal = row !== undefined && local && remote && row.tier !== 'off';
  const modelFlight = modelFlights[workspaceId];
  const clearing = modelFlight?.kind === 'clear' && modelFlight.active;
  // The confirmation is part of the write: while this workspace's write is in flight - a clear still
  // sitting in its confirmation included - both controls are disabled, so a second click is refused
  // by the control itself instead of silently doing nothing.
  const modelBusy = modelFlight !== undefined;
  const modelOptionsListed = models?.models ?? [];
  const modelSelectOptions = modelOptionsListed.map(option => ({
    value: option.modelId,
    // An unavailable model stays listed and unselectable, so a user sees it exists instead of
    // wondering why the model they expect is missing.
    label: option.enabled
      ? option.displayName || option.modelId
      : t('intelligence.model.unavailableSuffix', { model: option.displayName || option.modelId }),
    disabled: !option.enabled,
  }));
  const applyModelAnswer = (report: WorkspaceIntelligenceModelSelectionReport) => {
    // The answer carries the scope the host read after the write, so the row renders that and
    // never the selection this card sent. Nothing is assumed about what the host stored.
    setSnapshot(current => current.status === 'ready'
      ? { ...current, scopeStatus: report.scope }
      : current);
    setModelAnswer(report.code);
    // A write is the other moment the library can have moved (a model it just bound may have
    // been disabled meanwhile), so the list follows the answer instead of staying as it was.
    setModelListRevision(value => value + 1);
  };
  const modelFailed = (error: unknown) => {
    const failure = workspaceIntelligenceFailure(error);
    setModelFailure({
      code: failure.code,
      reason: failure.detail ? `${failure.code}: ${failure.detail}` : failure.code,
      message: failure.message,
    });
  };

  // One model, chosen by the user: nothing binds a model on its own and this action never
  // picks one. Changing the binding needs no confirmation, so there is none here.
  const chooseModel = async (modelId: string) => {
    if (!stillCurrent() || !local || remote || !modelId) return;
    if (row === undefined || row.tier === 'off' || row.controlFault !== null) return;
    const own = beginModelWrite('bind', true);
    if (!own) return;
    setModelAnswer(null);
    setModelFailure(null);
    try {
      const report = await workspaceIntelligenceAPI
        .setWorkspaceIntelligenceModel(workspaceId, modelId);
      // The answer belongs to the workspace that asked for it: a user who moved on never sees it.
      if (!stillCurrent()) return;
      applyModelAnswer(report);
    } catch (error) {
      if (!stillCurrent()) return;
      modelFailed(error);
    } finally {
      endModelWrite(own);
    }
  };

  // Clearing is the one action here that removes a governance decision, so it confirms first
  // and names what stops: the rules this workspace would learn are not learned or injected
  // until a model is selected again, and the approved rules it already stores are kept.
  const clearModel = async (trigger?: HTMLElement) => {
    if (!stillCurrent() || !local || remote) return;
    if (row === undefined || row.tier === 'off' || row.controlFault !== null) return;
    if (selection === null) return;
    // The confirmation comes first, so the write is in flight before its answer is awaited.
    const own = beginModelWrite('clear', false);
    if (!own) return;
    try {
      const confirmed = await confirmDialog({
        anchor: captureConfirmationAnchor(trigger),
        title: t('intelligence.model.clearTitle'),
        message: t('intelligence.model.clearMessage', { model: modelName ?? selection.modelId }),
        type: 'warning',
        confirmDanger: true,
        confirmText: t('intelligence.model.clearConfirm'),
      });
      if (!confirmed || !stillCurrent()) return;
      markModelWrite(own);
      setModelAnswer(null);
      setModelFailure(null);
      const report = await workspaceIntelligenceAPI.clearWorkspaceIntelligenceModel(workspaceId);
      // The answer belongs to the workspace that asked for it: a user who moved on never sees it.
      if (!stillCurrent()) return;
      applyModelAnswer(report);
    } catch (error) {
      if (!stillCurrent()) return;
      modelFailed(error);
    } finally {
      endModelWrite(own);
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
  // The two read-only facts this card now shows: whether this exact workspace holds a
  // persisted cognition cursor, and the SAVED enhancement/approval configuration. Both stay
  // optional in the DTO, so `undefined` means "this host did not report it" and is rendered
  // as such instead of being read as a state the host never answered.
  const cursor = row?.cursor;
  const policy = row?.policy;
  // A saved domain the record configures as active while the scope itself reads off is the
  // one combination worth naming: the saved configuration is real, and nothing applies it.
  // A conforming host always sends the three rows, and a host that sends none must not
  // break this render, so the list is read as empty instead of as absent.
  const policyNotInEffect = row !== undefined && row.tier === 'off' && policy != null
    && (policy.domains ?? []).some(entry => entry.state === 'active');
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
      {/* One read-only block: the saved cursor state, then the SAVED enhancement and
          approval configuration. Nothing here is a control, a countdown or a claim that a
          domain runs, and no value of the payload is echoed beyond its own stable code. */}
      <p className="project-intelligence__status" data-intelligence-part="cursor"
        data-cursor-state={cursor?.state ?? 'not_reported'}>
        <span>{t('intelligence.cursor.label')}</span>
        {cursor === undefined
          ? <span>{t('intelligence.cursor.notReported')}</span>
          : CURSOR_STATE_KEYS[cursor.state]
            ? <span>{t(CURSOR_STATE_KEYS[cursor.state])}</span>
            : <code className="project-intelligence__code">{cursor.state}</code>}
        {cursor !== undefined && cursor.state === 'unavailable' && cursor.fault != null
          && <code className="project-intelligence__code">{cursor.fault}</code>}
      </p>
      {policy === undefined && <p className="project-intelligence__status" data-intelligence-part="policy"
        data-policy-present="not_reported">
        <span>{t('intelligence.policy.label')}</span>
        <span>{t('intelligence.policy.notReported')}</span>
      </p>}
      {policy === null && <p className="project-intelligence__status" data-intelligence-part="policy"
        data-policy-present="unreadable">
        <span>{t('intelligence.policy.label')}</span>
        <span>{t('intelligence.policy.unreadable')}</span>
      </p>}
      {policy && <>
        <p className="project-intelligence__status" data-intelligence-part="policyLabel">
          {policy.present ? t('intelligence.policy.label') : t('intelligence.policy.defaultsOnly')}
        </p>
        <dl className="project-intelligence__facts" data-intelligence-part="policy"
          data-policy-present={String(policy.present)}>
          {(policy.domains ?? []).map(entry => <div key={entry.domain} data-intelligence-part="domain"
            data-domain={entry.domain}>
            <dt>{label(DOMAIN_KEYS, entry.domain)}</dt>
            <dd>
              {label(DOMAIN_STATE_KEYS, entry.state)}
              {entry.state === 'active' && entry.autonomy
                && <> · {label(AUTONOMY_KEYS, entry.autonomy)}</>}
              {entry.state === 'unreadable' && entry.fault != null
                && <> · <code className="project-intelligence__code">{entry.fault}</code></>}
            </dd>
          </div>)}
          <div data-intelligence-part="approval" data-approval-mode={policy.approval.mode}>
            <dt>{t('intelligence.approval.label')}</dt>
            <dd>
              {label(APPROVAL_KEYS, policy.approval.mode)}
              {policy.approval.mode === 'unreadable' && policy.approval.fault != null
                && <> · <code className="project-intelligence__code">{policy.approval.fault}</code></>}
              {policy.approval.mode === 'auto_timeout'
                && <> · {t('intelligence.approval.notExecuted')}</>}
            </dd>
          </div>
        </dl>
      </>}
      {policyNotInEffect && <p className="project-intelligence__status" data-intelligence-part="policyNotInEffect">
        {t('intelligence.policy.notInEffect')}
      </p>}
      {/* One workspace's governance model: what the host holds, the models it offers, and the
          two actions that change it. Nothing here selects a model on the user's behalf, and a
          reference that stopped resolving is displayed unchanged. */}
      {showsModelRemoteRefusal && <p className="project-intelligence__status"
        data-intelligence-part="modelRemoteUnsupported">
        {t('intelligence.model.remoteUnsupported')}
      </p>}
      {showsModelRow && <div className="project-intelligence__model"
        data-intelligence-part="modelRow"
        data-model-bound={selection === null ? 'false' : 'true'}
        data-model-degraded={selection !== null && row.degraded ? 'true' : 'false'}>
        <p className="project-intelligence__status">
          <span data-intelligence-part="modelLabel">{t('intelligence.model.label')}</span>
          {selection === null
            ? <span data-intelligence-part="modelValue">{row.tier === 'baseline'
              ? t('intelligence.model.noneSelected')
              : t('intelligence.model.notReported')}</span>
            : <span data-intelligence-part="modelValue" data-model-id={selection.modelId}>
              {selection.modelName ?? selection.modelId}
            </span>}
          {selection !== null && <StatusPill tone={row.degraded ? 'warning' : 'info'}
            data-intelligence-part="modelBound">{t('intelligence.model.bound')}</StatusPill>}
        </p>
        {selection !== null && row.degraded && <p className="project-intelligence__status"
          data-intelligence-part="modelDegraded">
          {t('intelligence.model.degraded')}
        </p>}
        {modelReadable && modelOptionsListed.length > 0
          && <span className="project-intelligence__status" data-intelligence-part="modelSelect">
            <Select size="sm" width="content" disabled={modelBusy}
              aria-label={t('intelligence.model.selectLabel')}
              placeholder={t('intelligence.model.placeholder')}
              value={selection?.modelId ?? ''}
              options={modelSelectOptions}
              onValueChange={value => void chooseModel(String(value))} />
          </span>}
        {modelReadable && models !== null && modelOptionsListed.length === 0
          && <p className="project-intelligence__status" data-intelligence-part="modelNoOptions">
            {t('intelligence.model.noOptions')}
          </p>}
        {modelsFailure !== null && <p className="project-intelligence__status"
          data-intelligence-part="modelOptionsFailure">
          {t('intelligence.model.optionsFailed', { reason: modelsFailure })}
        </p>}
        {modelReadable && selection !== null
          && <Button className="project-intelligence__entry-delete"
            variant="text" size="sm" tone="danger" disabled={modelBusy} loading={clearing}
            data-intelligence-part="modelClear"
            aria-label={t('intelligence.model.clearAria', { model: modelName ?? selection.modelId })}
            onClick={event => void clearModel(event.currentTarget)}>
            {t('intelligence.model.clear')}
          </Button>}
        {modelAnswer !== null && <p className="project-intelligence__status" role="status"
          data-intelligence-part="modelNotice" data-model-code={modelAnswer}>
          {MODEL_ANSWER_KEYS[modelAnswer]
            ? t(MODEL_ANSWER_KEYS[modelAnswer])
            : t('intelligence.model.code.other', { code: modelAnswer })}
        </p>}
        {modelFailure !== null && <div className="project-intelligence__entry-failure" role="alert"
          data-intelligence-part="modelFailure">
          <span data-intelligence-part="modelFailureReason">{MODEL_ANSWER_KEYS[modelFailure.code]
            ? t(MODEL_ANSWER_KEYS[modelFailure.code])
            : t('intelligence.model.failed', { reason: modelFailure.code })}</span>
          <details className="project-intelligence__details"
            data-intelligence-part="modelFailureDetails">
            <summary>{t('intelligence.technicalDetails')}</summary>
            <dl className="project-intelligence__facts">
              <div>
                <dt>{t('intelligence.model.failureCode')}</dt>
                <dd><code data-intelligence-part="modelFailureCode">
                  {modelFailure.reason}
                </code></dd>
              </div>
              {modelFailure.message && <div>
                <dt>{t('intelligence.refusalMessage')}</dt>
                <dd><code>{modelFailure.message}</code></dd>
              </div>}
            </dl>
          </details>
        </div>}
      </div>}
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
      <WorkspaceIntelligenceRules workspaceId={workspaceId} scope={scope} isActive={isActive}
        tier={row.tier} degraded={row.degraded} remote={remote} />
    </Card>}
  </section>;
}
