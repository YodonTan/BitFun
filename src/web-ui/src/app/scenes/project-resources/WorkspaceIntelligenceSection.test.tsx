/** @vitest-environment jsdom */
import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { activateSurface, getActiveSurfaceScope, resetDeviceSurfaceForTest } from '@/infrastructure/peer-device/deviceSurface';
import { WorkspaceKind, WorkspaceType, type WorkspaceInfo } from '@/shared/types';
import type { WorkspaceIntelligenceEntryReport,
  WorkspaceIntelligenceModelOptions,
  WorkspaceIntelligenceSavedPolicy,
  WorkspaceIntelligenceScopeStatus } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import { WorkspaceIntelligenceSection } from './WorkspaceIntelligenceSection';

const mocks = vi.hoisted(() => ({ status: vi.fn(), scopeStatus: vi.fn(), listEntries: vi.fn(), deleteEntry: vi.fn(),
  disable: vi.fn(), confirm: vi.fn(), scanRules: vi.fn(), rescanRules: vi.fn(), listRuleCandidates: vi.fn(),
  decideRuleCandidate: vi.fn(), listModels: vi.fn(), setModel: vi.fn(), clearModel: vi.fn() }));
vi.mock('@/infrastructure/i18n', () => ({
  useI18n: () => ({
    t: (key: string, options?: Record<string, unknown>) => options ? `${key}(${Object.values(options).join('|')})` : key,
    formatNumber: String,
    formatDate: (value: number) => `date:${value}`,
  }),
}));
vi.mock('@/infrastructure/confirm-dialog', () => ({ confirmDialog: mocks.confirm }));
vi.mock('@/infrastructure/api/service-api/WorkspaceIntelligenceAPI', async importOriginal => {
  const actual = await importOriginal<typeof import('@/infrastructure/api/service-api/WorkspaceIntelligenceAPI')>();
  return { ...actual, workspaceIntelligenceAPI: { getStatus: mocks.status, getScopeStatus: mocks.scopeStatus,
    listEntries: mocks.listEntries, deleteEntry: mocks.deleteEntry, disable: mocks.disable,
    scanRules: mocks.scanRules, rescanRules: mocks.rescanRules,
    listRuleCandidates: mocks.listRuleCandidates, decideRuleCandidate: mocks.decideRuleCandidate,
    listWorkspaceIntelligenceModels: mocks.listModels, setWorkspaceIntelligenceModel: mocks.setModel,
    clearWorkspaceIntelligenceModel: mocks.clearModel } };
});

const workspace: WorkspaceInfo = { id: 'project-a', name: 'Project A', rootPath: '/a', workspaceKind: WorkspaceKind.Normal,
  workspaceType: WorkspaceType.SingleProject, languages: [], tags: [], openedAt: '', lastAccessed: '' };
const row: WorkspaceIntelligenceScopeStatus = {
  workspaceId: 'project-a', tier: 'intelligent', availability: 'model_ref_unresolved', controlFault: 'control_record_corrupt',
  degraded: true, hostState: 'ready', block: null, bindingReviewRequired: true,
  migration: { idempotencyKey: 'decision-1', decidedAtUnixMs: 1_700_000_000_000,
    assignmentCounts: { keepShared: 2, assignTo: 3, deferRecall: 4 } },
  generation: 5,
};
const status = (overrides: Record<string, unknown> = {}) => ({
  hostState: 'ready', reason: null, surfaceAvailable: true, unavailability: null, scopes: [row], ...overrides,
});
/** The row the OFF action may act on: no control fault and a generation it can name. */
const switchable: WorkspaceIntelligenceScopeStatus = { ...row, tier: 'intelligent', availability: 'available',
  controlFault: null, degraded: false, bindingReviewRequired: false, migration: null, generation: 5 };
const entry = (overrides: Partial<WorkspaceIntelligenceEntryReport> = {}): WorkspaceIntelligenceEntryReport => ({
  entryId: 'entry-1', kind: 'goal', state: 'active', revision: 1,
  statement: 'ship the scoped read', observedAtUnixMs: 1_700_000_000_000, ...overrides,
});
/** The models one host offers: one usable, one this build must show as unavailable. */
const models = (overrides: Partial<WorkspaceIntelligenceModelOptions> = {}): WorkspaceIntelligenceModelOptions => ({
  models: [
    { modelId: 'model-1', displayName: 'Model One', enabled: true },
    { modelId: 'model-2', displayName: 'Model Two', enabled: false },
  ],
  ...overrides,
});
/** The scope a bind answers: the same row, carrying the model the host now holds. */
const boundModel = (modelId: string, modelName: string | null): WorkspaceIntelligenceScopeStatus =>
  ({ ...switchable, tier: 'intelligent', model: { modelId, modelName } });
let container: HTMLDivElement;
let root: Root;
const enableRequested = vi.fn();
const part = (name: string) => container.querySelector(`[data-intelligence-part="${name}"]`);
const all = (name: string) => [...container.querySelectorAll(`[data-intelligence-part="${name}"]`)];
const flush = () => act(async () => { for (let tick = 0; tick < 6; tick += 1) await Promise.resolve(); });
async function render(isActive = true, extra: { reloadToken?: number; partitionPending?: boolean } = {}) {
  const scope = getActiveSurfaceScope();
  await act(async () => { root.render(<WorkspaceIntelligenceSection workspace={workspace} scope={scope} isActive={isActive}
    onEnableRequested={enableRequested} reloadToken={extra.reloadToken} partitionPending={extra.partitionPending} />); });
  await flush();
}
async function click(control: Element | null | undefined) {
  expect(control).toBeTruthy();
  await act(async () => { (control as HTMLElement).click(); });
  await flush();
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  resetDeviceSurfaceForTest();
  vi.clearAllMocks();
  mocks.status.mockResolvedValue(status());
  mocks.scopeStatus.mockResolvedValue(row);
  mocks.listEntries.mockResolvedValue([]);
  mocks.listRuleCandidates.mockResolvedValue({ pending: [], effective: [], retired: [] });
  mocks.listModels.mockResolvedValue(models());
  mocks.setModel.mockResolvedValue({ code: 'bound', scope: boundModel('model-1', 'Model One') });
  mocks.clearModel.mockResolvedValue({ code: 'cleared', scope: { ...switchable, tier: 'baseline' } });
  mocks.deleteEntry.mockResolvedValue(undefined);
  mocks.disable.mockResolvedValue({ generation: 6, changed: true });
  mocks.confirm.mockResolvedValue(true);
  container = document.createElement('div');
  document.body.append(container);
  root = createRoot(container);
});
afterEach(() => { act(() => root.unmount()); container.remove(); resetDeviceSurfaceForTest(); });

it('renders nothing when the host holds no intelligence surface, without reading a workspace scope', async () => {
  mocks.status.mockResolvedValue(status({ surfaceAvailable: false, hostState: 'unavailable',
    unavailability: 'host_not_compiled', scopes: [] }));
  await render();
  expect(container.textContent).toBe('');
  expect(container.querySelector('h2')).toBeNull();
  expect(mocks.scopeStatus).not.toHaveBeenCalled();
});

it('shows the tier and the availability as two columns beside the row state', async () => {
  await render();
  expect(container.querySelector('h2')?.textContent).toBe('intelligence.title');
  expect(part('tier')?.textContent).toBe('intelligence.tier.intelligent');
  expect(part('availability')?.textContent).toBe('intelligence.availability.model_ref_unresolved');
  expect(part('degraded')?.textContent).toBe('intelligence.degraded');
  expect(part('controlFault')?.textContent).toBe('control_record_corrupt');
  expect(part('bindingReview')?.textContent).toBe('intelligence.bindingReviewRequired');
  expect(part('migration')?.textContent).toBe('intelligence.migration.summary(2|3|4)');
  expect(part('bindingReview')?.querySelector('button')).toBeNull();
  expect(mocks.scopeStatus).not.toHaveBeenCalled();
  const details = part('technical') as HTMLDetailsElement;
  expect(details.open).toBe(false);
  expect(details.querySelector('summary')?.textContent).toBe('intelligence.technicalDetails');
  expect(details.textContent).toContain('intelligence.hostState');
  expect(details.textContent).toContain('intelligence.scopeHostState');
  expect(details.textContent).toContain('control_record_corrupt');
  expect(details.textContent).toContain('intelligence.generation');
  expect(details.querySelectorAll('button, input, select, a')).toHaveLength(0);
});

it('explains the baseline tier beside the tier columns and for no other tier', async () => {
  const remount = async (value: unknown) => {
    await act(async () => { root.render(<span />); });
    mocks.status.mockResolvedValue(value);
    await render();
  };
  // Baseline is the one tier that runs no governance work, so it carries the line.
  await remount(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  const note = part('baselineNote');
  expect(note?.textContent).toBe('intelligence.baselineNote');
  expect(part('tier')?.textContent).toBe('intelligence.tier.baseline');
  // The line sits inside the same state card and below the tier it explains.
  expect(part('tier')!.closest('.project-intelligence')?.contains(note)).toBe(true);
  expect(part('tier')!.compareDocumentPosition(note!) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

  // Off and intelligent say nothing about the baseline contract.
  await remount(status({ scopes: [{ ...switchable, tier: 'off' }] }));
  expect(part('tier')?.textContent).toBe('intelligence.tier.off');
  expect(part('baselineNote')).toBeNull();
  await remount(status({ scopes: [{ ...switchable, tier: 'intelligent' }] }));
  expect(part('tier')?.textContent).toBe('intelligence.tier.intelligent');
  expect(part('baselineNote')).toBeNull();
});

it('keeps the baseline explanation out of a card that is loading, refused or hidden', async () => {
  // Nothing is claimed while the only read this card makes is still in flight.
  let settle!: (value: unknown) => void;
  mocks.status.mockReturnValue(new Promise(resolve => { settle = resolve; }));
  await render();
  expect(part('baselineNote')).toBeNull();
  // The line arrives with the row, not with the request.
  await act(async () => { settle(status({ scopes: [{ ...switchable, tier: 'baseline' }] })); });
  await flush();
  expect(part('baselineNote')?.textContent).toBe('intelligence.baselineNote');

  // A refused read paints the refusing reason instead of a state card, so no tier is explained.
  await act(async () => { root.render(<span />); });
  mocks.status.mockRejectedValue({ code: 'COMMAND_FAILED', message: 'drain_timed_out',
    details: { originalError: { code: 'host_closed', detail: 'drain_timed_out' } } });
  await render();
  expect(container.querySelector('[role="alert"]')).not.toBeNull();
  expect(part('baselineNote')).toBeNull();

  // A Peer refusal answers the localized unsupported copy for the same reason.
  const message = "command 'workspace_intelligence_get_status' is local-only and cannot run on peer";
  await act(async () => { root.render(<span />); });
  mocks.status.mockRejectedValue({ code: 'COMMAND_FAILED', message, details: { originalError: message } });
  await render();
  expect(part('unavailableReason')?.textContent).toBe('intelligence.unsupportedRemote');
  expect(part('baselineNote')).toBeNull();

  // A host that holds no intelligence surface hides the section, so nothing explains it.
  await act(async () => { root.render(<span />); });
  mocks.status.mockResolvedValue(status({ surfaceAvailable: false, hostState: 'unavailable',
    unavailability: 'host_not_compiled', scopes: [] }));
  await render();
  expect(container.textContent).toBe('');
  expect(part('baselineNote')).toBeNull();
});

// The governance model row is one explicit choice per workspace: a baseline row offers the
// selector and says nothing is selected, an intelligent row shows what the host holds, and a
// degraded row keeps that reference visible while saying it does not resolve right now.
it('offers the model selector for a baseline row and says no model is selected', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  await render();
  expect(part('modelValue')?.textContent).toBe('intelligence.model.noneSelected');
  const select = part('modelSelect');
  expect(select).not.toBeNull();
  expect(mocks.listModels).toHaveBeenCalledExactlyOnceWith('project-a');
  const options = [...select!.querySelectorAll('option')];
  // The trigger opens on the "select a model" entry, which is not a model and cannot be sent.
  expect(options[0].textContent).toBe('intelligence.model.placeholder');
  expect(options[0].disabled).toBe(true);
  expect(options[0].value).toBe('');
  // Only the models the host reports enabled are offered; the disabled one stays visible and
  // unavailable, so a user sees the model exists instead of wondering why it is missing.
  expect(options.slice(1).map(option => option.textContent))
    .toEqual(['Model One', 'intelligence.model.unavailableSuffix(Model Two)']);
  expect(options[1].disabled).toBe(false);
  expect(options[2].disabled).toBe(true);
  // Nothing is bound, so there is nothing to clear.
  expect(part('modelClear')).toBeNull();
  expect(part('modelDegraded')).toBeNull();
  expect(mocks.setModel).not.toHaveBeenCalled();
  expect(mocks.clearModel).not.toHaveBeenCalled();
});

it('binds the model the user picked and renders the scope the host answered', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  await render();
  const native = part('modelSelect')!.querySelector('select')!;
  native.value = 'model-1';
  await act(async () => { native.dispatchEvent(new Event('change', { bubbles: true })); });
  await flush();
  // The bind names the workspace and exactly one model id, and nothing else.
  expect(mocks.setModel).toHaveBeenCalledExactlyOnceWith('project-a', 'model-1');
  // The row reads the answer's own scope rather than a selection this card invented.
  expect(part('modelValue')?.textContent).toBe('Model One');
  expect(part('tier')?.textContent).toBe('intelligence.tier.intelligent');
  expect(part('modelNotice')?.getAttribute('data-model-code')).toBe('bound');
  // A bound model can be cleared, and clearing is the only action that confirms.
  expect(part('modelClear')).not.toBeNull();
  expect(mocks.confirm).not.toHaveBeenCalled();
});

it('names a bound model by its id when the host reports no display name', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [boundModel('model-9', null)] }));
  await render();
  expect(part('modelValue')?.textContent).toBe('model-9');
  expect(part('modelClear')).not.toBeNull();
});

it('keeps the bound model visible on a degraded row and still offers the change', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...boundModel('model-1', 'Model One'), degraded: true,
    availability: 'model_ref_unresolved' }] }));
  await render();
  // The reference is never rewritten: the row keeps naming the model the host stored.
  expect(part('modelValue')?.textContent).toBe('Model One');
  expect(part('modelDegraded')?.textContent).toBe('intelligence.model.degraded');
  expect(part('modelSelect')).not.toBeNull();
  expect((part('modelSelect')!.querySelector('select') as HTMLSelectElement).disabled).toBe(false);
});

it('clears the bound model only after the confirmation names what stops', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [boundModel('model-1', 'Model One')] }));
  await render();
  await click(part('modelClear'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: 'intelligence.model.clearTitle',
    message: 'intelligence.model.clearMessage(Model One)',
    type: 'warning',
    confirmDanger: true,
    confirmText: 'intelligence.model.clearConfirm',
  }));
  expect(mocks.clearModel).toHaveBeenCalledExactlyOnceWith('project-a');
  // The answered scope says the workspace is back on the baseline tier with no selection.
  expect(part('modelValue')?.textContent).toBe('intelligence.model.noneSelected');
  expect(part('modelClear')).toBeNull();
  expect(part('modelNotice')?.getAttribute('data-model-code')).toBe('cleared');
});

it('sends no clear when the confirmation is declined', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [boundModel('model-1', 'Model One')] }));
  mocks.confirm.mockResolvedValue(false);
  await render();
  await click(part('modelClear'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.clearModel).not.toHaveBeenCalled();
  expect(part('modelValue')?.textContent).toBe('Model One');
});

it('reads a refused selection as its own line and keeps the row and the selector', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  mocks.setModel.mockRejectedValue({ code: 'selection_unresolvable', detail: null });
  await render();
  const native = part('modelSelect')!.querySelector('select')!;
  native.value = 'model-1';
  await act(async () => { native.dispatchEvent(new Event('change', { bubbles: true })); });
  await flush();
  const failure = part('modelFailure');
  expect(failure?.getAttribute('role')).toBe('alert');
  // The refusal names why the model cannot be used, and the stable code stays visible.
  expect(failure?.textContent).toContain('intelligence.model.code.selection_unresolvable');
  expect(part('modelFailureCode')?.textContent).toBe('selection_unresolvable');
  expect(part('modelValue')?.textContent).toBe('intelligence.model.noneSelected');
  expect(part('modelSelect')).not.toBeNull();
  expect(part('tier')).not.toBeNull();
});

it('disables the model control while a bind is in flight and sends nothing twice', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  let settle!: (value: unknown) => void;
  mocks.setModel.mockReturnValue(new Promise(resolve => { settle = resolve; }));
  await render();
  const native = part('modelSelect')!.querySelector('select')!;
  native.value = 'model-1';
  await act(async () => { native.dispatchEvent(new Event('change', { bubbles: true })); });
  await flush();
  expect((part('modelSelect')!.querySelector('select') as HTMLSelectElement).disabled).toBe(true);
  native.value = 'model-1';
  await act(async () => { native.dispatchEvent(new Event('change', { bubbles: true })); });
  await flush();
  expect(mocks.setModel).toHaveBeenCalledTimes(1);
  await act(async () => { settle({ code: 'bound', scope: boundModel('model-1', 'Model One') }); });
  await flush();
  expect((part('modelSelect')!.querySelector('select') as HTMLSelectElement).disabled).toBe(false);
});

it('never offers the governance model row off the tiers, the local surface or a readable status', async () => {
  const remount = async (value: unknown) => {
    await act(async () => { root.render(<span />); });
    mocks.status.mockResolvedValue(value);
    await render();
  };
  // An off scope has no governance to configure.
  await remount(status({ scopes: [{ ...switchable, tier: 'off' }] }));
  expect(part('modelRow')).toBeNull();
  expect(part('modelSelect')).toBeNull();
  expect(part('modelClear')).toBeNull();
  expect(mocks.listModels).not.toHaveBeenCalled();

  // A Peer surface never offers the three local-only commands behind this row.
  await act(async () => { root.render(<span />); });
  await act(async () => { activateSurface('peer:second'); });
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  await render();
  expect(part('modelRow')).toBeNull();
  expect(part('modelSelect')).toBeNull();
  expect(part('modelClear')).toBeNull();
  expect(mocks.listModels).not.toHaveBeenCalled();
  expect(mocks.setModel).not.toHaveBeenCalled();
  expect(mocks.clearModel).not.toHaveBeenCalled();

  // A status that could not be read paints its refusal and no row to configure.
  await act(async () => { root.render(<span />); });
  await act(async () => { activateSurface('local'); });
  mocks.status.mockRejectedValue({ code: 'control_unavailable', detail: null });
  await render();
  expect(part('modelRow')).toBeNull();
  expect(part('modelSelect')).toBeNull();
  expect(mocks.listModels).not.toHaveBeenCalled();

  // A host that holds no intelligence surface has no row either: the whole card is hidden.
  await act(async () => { root.render(<span />); });
  mocks.status.mockResolvedValue(status({ surfaceAvailable: false, hostState: 'unavailable',
    unavailability: 'host_not_compiled', scopes: [] }));
  await render();
  expect(container.textContent).toBe('');
  expect(part('modelRow')).toBeNull();
  expect(part('modelSelect')).toBeNull();
  expect(mocks.listModels).not.toHaveBeenCalled();
});

// A host that does not skip the field serializes an explicit null for a row with no bound
// model, so absence and null must both read as "no model": neither may reach a bound branch
// and dereference it.
it('survives a host that serializes the bound model as null', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'baseline', model: null }] }));
  await render();
  expect(container.querySelector('[role="alert"]')).toBeNull();
  expect(part('tier')?.textContent).toBe('intelligence.tier.baseline');
  expect(part('modelValue')?.textContent).toBe('intelligence.model.noneSelected');
  expect(part('modelSelect')).not.toBeNull();
  expect(part('modelClear')).toBeNull();

  // An intelligent row with the same explicit null says the host reported no model instead of
  // painting a selection nobody made.
  await act(async () => { root.render(<span />); });
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'intelligent', model: null }] }));
  await render();
  expect(container.querySelector('[role="alert"]')).toBeNull();
  expect(part('modelValue')?.textContent).toBe('intelligence.model.notReported');
});

it('renders an answer code this build does not spell as its own raw code', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  // A host that answers a code this build has no sentence for must still say what it answered
  // instead of dropping the answer or inventing a meaning for it.
  mocks.setModel.mockResolvedValue({ code: 'binding_deferred', scope: boundModel('model-1', 'Model One') });
  await render();
  const native = part('modelSelect')!.querySelector('select')!;
  native.value = 'model-1';
  await act(async () => { native.dispatchEvent(new Event('change', { bubbles: true })); });
  await flush();
  expect(part('modelNotice')?.getAttribute('data-model-code')).toBe('binding_deferred');
  expect(part('modelNotice')?.textContent).toBe('intelligence.model.code.other(binding_deferred)');
});

// A remote workspace is not governed by this host at all, so the row degrades loudly instead
// of paying a round trip whose only answer is a refusal.
it('never calls a model command for a remote workspace and says why', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  await act(async () => {
    root.render(<WorkspaceIntelligenceSection workspace={{ ...workspace, workspaceKind: WorkspaceKind.Remote }}
      scope={getActiveSurfaceScope()} isActive onEnableRequested={enableRequested} />);
  });
  await flush();
  expect(part('modelRemoteUnsupported')?.textContent).toBe('intelligence.model.remoteUnsupported');
  expect(part('modelRow')).toBeNull();
  expect(part('modelSelect')).toBeNull();
  expect(part('modelClear')).toBeNull();
  expect(mocks.listModels).not.toHaveBeenCalled();
  expect(mocks.setModel).not.toHaveBeenCalled();
  expect(mocks.clearModel).not.toHaveBeenCalled();
});

it('reads the model list again after a bind, a clear and a scope re-read, once each', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  await render();
  // One settled render reads the list once, and the re-renders it causes read nothing more.
  await flush();
  expect(mocks.listModels).toHaveBeenCalledTimes(1);

  // A bind can change what the library offers for this workspace, so it is read again.
  const native = part('modelSelect')!.querySelector('select')!;
  native.value = 'model-1';
  await act(async () => { native.dispatchEvent(new Event('change', { bubbles: true })); });
  await flush();
  expect(mocks.listModels).toHaveBeenCalledTimes(2);

  // Clearing does the same, for the same reason.
  await click(part('modelClear'));
  expect(mocks.listModels).toHaveBeenCalledTimes(3);

  // A re-read of the scope status (the existing refresh path) is the one other moment the
  // truth can have moved, so it refreshes the list too.
  await render(true, { reloadToken: 1 });
  expect(mocks.listModels).toHaveBeenCalledTimes(4);
  await flush();
  expect(mocks.listModels).toHaveBeenCalledTimes(4);
});

it('says this version delivers no AI governance on an intelligent row, whatever availability reads', async () => {
  const remount = async (value: unknown) => {
    await act(async () => { root.render(<span />); });
    mocks.status.mockResolvedValue(value);
    await render();
  };
  // A resolving reference is not a delivered capability.
  await remount(status({ scopes: [{ ...switchable, tier: 'intelligent' }] }));
  expect(part('aiNotDelivered')?.textContent).toBe('intelligence.aiNotDelivered');
  expect(part('tier')?.textContent).toBe('intelligence.tier.intelligent');
  expect(part('availability')?.textContent).toBe('intelligence.availability.available');
  // The degraded row keeps its own unresolved-reference and degraded facts beside it.
  await remount(status());
  expect(part('aiNotDelivered')?.textContent).toBe('intelligence.aiNotDelivered');
  expect(part('tier')?.textContent).toBe('intelligence.tier.intelligent');
  expect(part('availability')?.textContent).toBe('intelligence.availability.model_ref_unresolved');
  expect(part('degraded')?.textContent).toBe('intelligence.degraded');
});

it('keeps the version-level AI line off every tier and state that is not an intelligent row', async () => {
  const remount = async (value: unknown) => {
    await act(async () => { root.render(<span />); });
    mocks.status.mockResolvedValue(value);
    await render();
  };
  // Off claims nothing about a version-level capability...
  await remount(status({ scopes: [{ ...switchable, tier: 'off' }] }));
  expect(part('aiNotDelivered')).toBeNull();
  // ...and baseline keeps the one line the delivered tier owns instead.
  await remount(status({ scopes: [{ ...switchable, tier: 'baseline' }] }));
  expect(part('aiNotDelivered')).toBeNull();
  expect(part('baselineNote')?.textContent).toBe('intelligence.baselineNote');

  // A card that is still loading, refused or hidden explains nothing at all.
  await act(async () => { root.render(<span />); });
  let settle!: (value: unknown) => void;
  mocks.status.mockReturnValue(new Promise(resolve => { settle = resolve; }));
  await render();
  expect(part('aiNotDelivered')).toBeNull();
  await act(async () => { settle(status({ scopes: [{ ...switchable, tier: 'intelligent' }] })); });
  await flush();
  expect(part('aiNotDelivered')?.textContent).toBe('intelligence.aiNotDelivered');

  await act(async () => { root.render(<span />); });
  mocks.status.mockRejectedValue({ code: 'COMMAND_FAILED', message: 'drain_timed_out',
    details: { originalError: { code: 'host_closed', detail: 'drain_timed_out' } } });
  await render();
  expect(container.querySelector('[role="alert"]')).not.toBeNull();
  expect(part('aiNotDelivered')).toBeNull();
});

it('declares the three delivery profiles in the technical details and shows an unwired reason', async () => {
  // The host declares what this build wired for each profile: three rows in its own order,
  // and the stable reason code for a profile it starts no host for.
  mocks.status.mockResolvedValue(status({ profiles: [
    { profile: 'desktop', wiring: { supported: true } },
    { profile: 'cli', wiring: { supported: false, reason: 'profile_not_wired' } },
    { profile: 'server', wiring: { supported: true } },
  ] }));
  await render();
  const details = part('technical') as HTMLDetailsElement;
  expect(details.open).toBe(false);
  expect(all('profile').map(node => node.textContent)).toEqual(['supported', 'profile_not_wired', 'supported']);
  expect(all('profile').map(node => node.tagName)).toEqual(['CODE', 'CODE', 'CODE']);
  expect(all('profile').map(node => node.getAttribute('data-profile')))
    .toEqual(['desktop', 'cli', 'server']);
  expect(all('profile').map(node => node.closest('div')?.querySelector('dt')?.textContent)).toEqual([
    'intelligence.profiles.desktop', 'intelligence.profiles.cli', 'intelligence.profiles.server',
  ]);
  expect(details.querySelectorAll('button, input, select, a')).toHaveLength(0);

  // A host older than the declaration sends no profile at all, so no row is invented.
  await act(async () => { root.render(<span />); });
  mocks.status.mockResolvedValue(status());
  await render();
  expect(all('profile')).toHaveLength(0);
});

it('shows the raw code when the host answers a tier or availability this build does not know', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...row, tier: 'frontier', availability: 'gate_open' }] }));
  await render();
  expect(part('tier')?.textContent).toBe('frontier');
  expect(part('availability')?.textContent).toBe('gate_open');
});

it('reads the one-workspace projection when the host enumerated no row for this workspace', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [] }));
  await render();
  expect(mocks.scopeStatus).toHaveBeenCalledExactlyOnceWith('project-a');
  expect(part('tier')?.textContent).toBe('intelligence.tier.intelligent');
});

it('names the refusing reason without painting this host state when the read is refused', async () => {
  mocks.status.mockRejectedValue({ code: 'COMMAND_FAILED', message: 'drain_timed_out',
    details: { originalError: { code: 'host_closed', detail: 'drain_timed_out' } } });
  await render();
  expect(container.querySelector('[role="alert"]')?.textContent)
    .toContain('intelligence.unavailable(host_closed: drain_timed_out)');
  expect(part('refusalMessage')?.textContent).toBe('drain_timed_out');
  expect(part('tier')).toBeNull();
  expect(part('availability')).toBeNull();
  expect(part('technical')).toBeNull();
  await act(async () => { container.querySelector<HTMLButtonElement>('button')!.click(); });
  await act(async () => { await Promise.resolve(); });
  expect(mocks.status).toHaveBeenCalledTimes(2);
});

it('answers a Peer refusal with the localized unsupported copy and keeps its English text in the details', async () => {
  const message = "command 'workspace_intelligence_get_status' is local-only and cannot run on peer";
  mocks.status.mockRejectedValue({ code: 'COMMAND_FAILED', message, details: { originalError: message } });
  await render();
  const alert = container.querySelector('[role="alert"]');
  expect(alert?.textContent).toContain('intelligence.unsupportedRemote');
  expect(alert?.textContent).not.toContain('local-only');
  expect(part('refusalMessage')?.textContent).toBe(message);
  expect((part('refusalDetails') as HTMLDetailsElement).open).toBe(false);
  expect(part('tier')).toBeNull();
  expect(part('technical')).toBeNull();
});

it('refreshes once when the tab becomes active and skips the read while it is inactive', async () => {
  await render(false);
  expect(mocks.status).not.toHaveBeenCalled();
  await render(true);
  expect(mocks.status).toHaveBeenCalledTimes(1);
});

it('drops a late status that settles after the surface moved on', async () => {
  let finish!: (value: unknown) => void;
  mocks.status.mockReturnValue(new Promise(resolve => { finish = resolve; }));
  await render();
  await act(async () => { activateSurface('peer:second'); finish(status()); });
  await act(async () => { await Promise.resolve(); });
  expect(part('tier')).toBeNull();
  expect(container.querySelector('[role="alert"]')).toBeNull();
});

it('lists one row per human entry with its statement, codes and observation time', async () => {
  mocks.listEntries.mockResolvedValue([
    entry(),
    entry({ entryId: 'entry-2', kind: 'knowledge', state: 'conflict', revision: 4, statement: 'the API stays stable',
      observedAtUnixMs: 1_700_000_060_000 }),
  ]);
  await render();
  expect(mocks.listEntries).toHaveBeenCalledExactlyOnceWith('project-a');
  const rows = all('entry');
  expect(rows).toHaveLength(2);
  expect(all('entryStatement').map(node => node.textContent))
    .toEqual(['ship the scoped read', 'the API stays stable']);
  expect(rows[0].querySelector('[data-intelligence-part="entryState"]')?.textContent)
    .toBe('intelligence.entries.state.active');
  expect(rows[0].querySelector('[data-intelligence-part="entryKind"]')?.textContent)
    .toBe('intelligence.entries.kind.goal');
  // The observation time goes through the shared i18n date helper, never through Intl directly.
  expect(rows[0].querySelector('[data-intelligence-part="entryObservedAt"]')?.textContent)
    .toBe('intelligence.entries.observedAt(date:1700000000000)');
  expect(rows[1].querySelector('[data-intelligence-part="entryState"]')?.textContent)
    .toBe('intelligence.entries.state.conflict');
  expect(rows[1].querySelector('[data-intelligence-part="entryKind"]')?.textContent)
    .toBe('intelligence.entries.kind.knowledge');
  expect(rows[1].querySelector('[data-intelligence-part="entryObservedAt"]')?.textContent)
    .toBe('intelligence.entries.observedAt(date:1700000060000)');
  // Both stored states are deletable, so both rows carry the withdrawal control.
  expect(rows.map(row => row.querySelectorAll('button').length)).toEqual([1, 1]);
  expect(part('entriesEmpty')).toBeNull();
});

it('shows one muted line when the workspace stores no entry', async () => {
  await render();
  expect(mocks.listEntries).toHaveBeenCalledTimes(1);
  expect(part('entriesEmpty')?.textContent).toBe('intelligence.entries.empty');
  expect(all('entry')).toHaveLength(0);
  expect(part('entries')?.querySelector('button')).toBeNull();
  expect(container.querySelector('[role="alert"]')).toBeNull();
});

it('offers no delete control for a state a withdrawal cannot leave', async () => {
  mocks.listEntries.mockResolvedValue([
    entry({ entryId: 'entry-live', state: 'active' }),
    entry({ entryId: 'entry-gone', state: 'withdrawn', revision: 2, statement: 'already withdrawn' }),
    entry({ entryId: 'entry-old', state: 'superseded', statement: 'replaced by a newer row' }),
  ]);
  await render();
  const rows = all('entry');
  expect(rows).toHaveLength(3);
  expect(rows.map(row => row.getAttribute('data-entry-deletable'))).toEqual(['true', 'false', 'false']);
  expect(rows.map(row => row.querySelectorAll('button').length)).toEqual([1, 0, 0]);
  expect(rows[1].querySelector('[data-intelligence-part="entryState"]')?.textContent)
    .toBe('intelligence.entries.state.withdrawn');
  expect(rows[2].querySelector('[data-intelligence-part="entryState"]')?.textContent)
    .toBe('intelligence.entries.state.superseded');
});

it('renders a state or kind code this build does not know as its raw text', async () => {
  mocks.listEntries.mockResolvedValue([
    entry({ entryId: 'entry-a', kind: 'stewardship', state: 'quarantined' }),
    entry({ entryId: 'entry-b', kind: '', state: '' }),
  ]);
  await render();
  const rows = all('entry');
  expect(rows).toHaveLength(2);
  expect(rows[0].querySelector('[data-intelligence-part="entryState"]')?.textContent).toBe('quarantined');
  expect(rows[0].querySelector('[data-intelligence-part="entryKind"]')?.textContent).toBe('stewardship');
  // An unknown state never carries a destructive control.
  expect(rows[0].querySelectorAll('button')).toHaveLength(0);
  // A stored blank paints a placeholder glyph instead of an empty cell.
  expect(rows[1].querySelector('[data-intelligence-part="entryState"]')?.textContent).toBe('—');
  expect(rows[1].querySelector('[data-intelligence-part="entryKind"]')?.textContent).toBe('—');
  expect(rows[1].querySelectorAll('button')).toHaveLength(0);
});

it('withdraws the entry under the revision the row holds after one confirmation', async () => {
  mocks.listEntries.mockResolvedValue([entry({ revision: 3 })]);
  await render();
  const row = all('entry')[0];
  await click(row.querySelector('button'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: 'intelligence.entries.deleteTitle', message: 'intelligence.entries.deleteMessage',
    type: 'warning', confirmDanger: true, confirmText: 'intelligence.entries.deleteConfirm',
  }));
  expect(mocks.deleteEntry).toHaveBeenCalledExactlyOnceWith('project-a', 'entry-1', 3);
  // The host answers void, so the row keeps its place, its statement and its time.
  const withdrawn = all('entry');
  expect(withdrawn).toHaveLength(1);
  expect(withdrawn[0].getAttribute('data-entry-state')).toBe('withdrawn');
  expect(withdrawn[0].querySelector('[data-intelligence-part="entryState"]')?.textContent)
    .toBe('intelligence.entries.state.withdrawn');
  expect(withdrawn[0].querySelector('[data-intelligence-part="entryStatement"]')?.textContent)
    .toBe('ship the scoped read');
  expect(withdrawn[0].querySelector('[data-intelligence-part="entryObservedAt"]')?.textContent)
    .toBe('intelligence.entries.observedAt(date:1700000000000)');
  expect(withdrawn[0].querySelectorAll('button')).toHaveLength(0);
  expect(mocks.listEntries).toHaveBeenCalledTimes(1);
});

it('sends no withdrawal when the confirmation is dismissed', async () => {
  mocks.confirm.mockResolvedValue(false);
  mocks.listEntries.mockResolvedValue([entry()]);
  await render();
  await click(all('entry')[0].querySelector('button'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.deleteEntry).not.toHaveBeenCalled();
  expect(all('entry')[0].getAttribute('data-entry-state')).toBe('active');
  expect(all('entry')[0].querySelectorAll('button')).toHaveLength(1);
});

it('lists again and says the entry moved when the stored revision already changed', async () => {
  mocks.listEntries.mockResolvedValueOnce([entry({ revision: 1 })]);
  mocks.listEntries.mockResolvedValueOnce([entry({ revision: 7, statement: 'the API stays stable' })]);
  mocks.deleteEntry.mockRejectedValue({ code: 'revision_conflict', detail: null });
  await render();
  await click(all('entry')[0].querySelector('button'));
  expect(mocks.deleteEntry).toHaveBeenCalledExactlyOnceWith('project-a', 'entry-1', 1);
  expect(mocks.listEntries).toHaveBeenCalledTimes(2);
  expect(part('entriesChanged')?.textContent).toBe('intelligence.entries.changed');
  expect(all('entryStatement')[0].textContent).toBe('the API stays stable');
  expect(container.querySelector('[role="alert"]')).toBeNull();
});

it('reports a refused withdrawal with the localized reason and its technical details', async () => {
  // A transport or Peer refusal names no entry, so no row can be vouched for any more and
  // the whole block keeps this failure rendering instead of an inline line per row.
  const message = "command 'workspace_intelligence_delete_entry' is local-only and cannot run on peer";
  mocks.listEntries.mockResolvedValue([entry()]);
  mocks.deleteEntry.mockRejectedValue({ code: 'COMMAND_FAILED', message, details: { originalError: message } });
  await render();
  await click(all('entry')[0].querySelector('button'));
  const alert = part('entries')?.querySelector('[role="alert"]');
  expect(alert?.textContent).toContain('intelligence.unsupportedRemote');
  expect(alert?.textContent).not.toContain('local-only');
  expect(part('refusalMessage')?.textContent).toBe(message);
  expect(all('entry')).toHaveLength(0);
  expect(part('entryFailure')).toBeNull();
  await click(alert?.querySelector('button'));
  expect(mocks.listEntries).toHaveBeenCalledTimes(2);
});

it('marks only the refused row when a withdrawal is refused for that one entry', async () => {
  mocks.listEntries.mockResolvedValue([
    entry({ entryId: 'entry-1', statement: 'ship the scoped read' }),
    entry({ entryId: 'entry-2', statement: 'the API stays stable', revision: 4 }),
  ]);
  mocks.deleteEntry.mockRejectedValue({ code: 'already_terminal', detail: null });
  await render();
  await click(all('entry')[0].querySelector('button'));
  expect(mocks.deleteEntry).toHaveBeenCalledExactlyOnceWith('project-a', 'entry-1', 1);
  const rows = all('entry');
  // The list keeps every row it had: a per-entry refusal is not a block failure.
  expect(rows).toHaveLength(2);
  expect(rows.map(node => node.getAttribute('data-entry-failed'))).toEqual(['true', 'false']);
  expect(all('entryStatement').map(node => node.textContent)).toEqual(['ship the scoped read', 'the API stays stable']);
  expect(rows.map(node => node.getAttribute('data-entry-state'))).toEqual(['active', 'active']);
  expect(part('entriesUnavailableReason')).toBeNull();
  expect(part('entryFailure')).toBeTruthy();
  expect(rows[1].querySelector('[data-intelligence-part="entryFailure"]')).toBeNull();
  const failure = rows[0].querySelector('[data-intelligence-part="entryFailure"]');
  expect(failure?.getAttribute('role')).toBe('alert');
  // The reason is localized and carries no raw code; the code lives in the row's details.
  expect(failure?.querySelector('[data-intelligence-part="entryFailureReason"]')?.textContent)
    .toBe('intelligence.entries.withdrawFailed(intelligence.entries.failure.already_terminal)');
  const details = failure?.querySelector('[data-intelligence-part="entryFailureDetails"]') as HTMLDetailsElement;
  expect(details.open).toBe(false);
  expect(details.querySelector('[data-intelligence-part="entryFailureCode"]')?.textContent).toBe('already_terminal');
  // The refused row keeps its own delete, so the user can retry exactly that row.
  expect(rows[0].querySelector('[data-intelligence-part="entryFailure"]')?.querySelectorAll('button')).toHaveLength(0);
  expect(rows[0].querySelectorAll('button')).toHaveLength(1);
  expect(mocks.listEntries).toHaveBeenCalledTimes(1);
});

it('localizes the other per-entry refusal and keeps its stable pair in the row details', async () => {
  mocks.listEntries.mockResolvedValue([entry()]);
  mocks.deleteEntry.mockRejectedValue({ code: 'partition_unavailable', detail: 'no_partition' });
  await render();
  await click(all('entry')[0].querySelector('button'));
  const failure = all('entry')[0].querySelector('[data-intelligence-part="entryFailure"]');
  expect(failure?.querySelector('[data-intelligence-part="entryFailureReason"]')?.textContent)
    .toBe('intelligence.entries.withdrawFailed(intelligence.entries.failure.partition_unavailable)');
  // The stable pair, detail included, stays inside that row's own technical details.
  expect(failure?.querySelector('[data-intelligence-part="entryFailureCode"]')?.textContent)
    .toBe('partition_unavailable: no_partition');
  expect(all('entry')).toHaveLength(1);
  expect(part('entriesUnavailableReason')).toBeNull();
});

it('keeps the row line when the withdrawal confirmation is dismissed', async () => {
  mocks.listEntries.mockResolvedValue([entry()]);
  mocks.deleteEntry.mockRejectedValueOnce({ code: 'not_found', detail: null });
  await render();
  await click(all('entry')[0].querySelector('button'));
  expect(all('entry')[0].getAttribute('data-entry-failed')).toBe('true');
  // Dismissing sends nothing, so the last refusal stays readable on the row.
  mocks.confirm.mockResolvedValue(false);
  await click(all('entry')[0].querySelector('button'));
  expect(mocks.confirm).toHaveBeenCalledTimes(2);
  expect(mocks.deleteEntry).toHaveBeenCalledTimes(1);
  expect(all('entry')[0].getAttribute('data-entry-failed')).toBe('true');
  expect(all('entry')[0].querySelector('[data-intelligence-part="entryFailureReason"]')?.textContent)
    .toBe('intelligence.entries.withdrawFailed(intelligence.entries.failure.not_found)');
});

it('clears the row inline refusal when the user retries that delete', async () => {
  mocks.listEntries.mockResolvedValue([entry({ revision: 2 })]);
  mocks.deleteEntry.mockRejectedValueOnce({ code: 'not_found', detail: null });
  await render();
  await click(all('entry')[0].querySelector('button'));
  expect(all('entry')[0].getAttribute('data-entry-failed')).toBe('true');
  mocks.deleteEntry.mockResolvedValue(undefined);
  await click(all('entry')[0].querySelector('button'));
  expect(mocks.deleteEntry).toHaveBeenLastCalledWith('project-a', 'entry-1', 2);
  expect(all('entry')[0].getAttribute('data-entry-state')).toBe('withdrawn');
  expect(all('entry')[0].querySelector('[data-intelligence-part="entryFailure"]')).toBeNull();
  expect(mocks.listEntries).toHaveBeenCalledTimes(1);
});

it('clears the row inline refusal when the list is read again', async () => {
  mocks.listEntries.mockResolvedValue([entry({ entryId: 'entry-1' }),
    entry({ entryId: 'entry-2', statement: 'the API stays stable', revision: 4 })]);
  mocks.deleteEntry.mockRejectedValueOnce({ code: 'not_human_entry', detail: null });
  await render();
  await click(all('entry')[0].querySelector('button'));
  expect(all('entry')[0].querySelector('[data-intelligence-part="entryFailure"]')).not.toBeNull();
  expect(mocks.listEntries).toHaveBeenCalledTimes(1);
  // A withdrawal refused because the partition moved lists again, and that read answers
  // for every row, so the line the first refusal left on entry-1 goes away with it.
  mocks.deleteEntry.mockRejectedValueOnce({ code: 'revision_conflict', detail: null });
  await click(all('entry')[1].querySelector('button'));
  expect(mocks.listEntries).toHaveBeenCalledTimes(2);
  expect(part('entriesChanged')?.textContent).toBe('intelligence.entries.changed');
  expect(all('entry')[0].querySelector('[data-intelligence-part="entryFailure"]')).toBeNull();
  expect(all('entry')[0].getAttribute('data-entry-failed')).toBe('false');
  expect(all('entry')).toHaveLength(2);
});

it('sends neither the confirmation nor the withdrawal once the tab is no longer active', async () => {
  mocks.listEntries.mockResolvedValue([entry()]);
  await render();
  const control = all('entry')[0].querySelector('button');
  await render(false);
  await click(control);
  expect(mocks.confirm).not.toHaveBeenCalled();
  expect(mocks.deleteEntry).not.toHaveBeenCalled();
  expect(all('entry')[0].getAttribute('data-entry-state')).toBe('active');
});

it('never reads entries when the host holds no surface or the surface is a peer', async () => {
  mocks.status.mockResolvedValue(status({ surfaceAvailable: false, hostState: 'unavailable',
    unavailability: 'host_not_compiled', scopes: [] }));
  await render();
  expect(mocks.listEntries).not.toHaveBeenCalled();
  expect(part('entries')).toBeNull();

  // A resolved status on a peer surface still reads nothing: both entry commands are
  // local-only, so the block answers the localized unsupported line instead of a call.
  await act(async () => { root.render(<span />); });
  await act(async () => { activateSurface('peer:second'); });
  mocks.status.mockResolvedValue(status());
  await render();
  expect(mocks.listEntries).not.toHaveBeenCalled();
  expect(part('entriesUnsupportedRemote')?.textContent).toBe('intelligence.unsupportedRemote');
  expect(part('entry')).toBeNull();
});

it('offers the enable action on a local surface whose switch is off and asks the page for the dialog', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...row, tier: 'off', availability: 'available',
    controlFault: null, degraded: false, bindingReviewRequired: false, migration: null }] }));
  await render();
  const action = part('enable') as HTMLButtonElement;
  expect(action.textContent).toBe('intelligence.enable.action');
  expect(action.disabled).toBe(false);
  expect(part('enableBlocked')).toBeNull();
  await click(action);
  expect(enableRequested).toHaveBeenCalledTimes(1);
});

it('keeps the enable action disabled with its reason and hides it where the host cannot enable', async () => {
  const off = (overrides: Record<string, unknown> = {}) => status({ scopes: [{ ...row, tier: 'off',
    availability: 'available', controlFault: null, bindingReviewRequired: false, migration: null, ...overrides }] });
  // A different row only paints on a fresh read, so each case mounts the section again.
  const remount = async (value: unknown) => {
    await act(async () => { root.render(<span />); });
    mocks.status.mockResolvedValue(value);
    await render();
  };
  await remount(off({ availability: 'model_ref_unresolved' }));
  const blocked = part('enable') as HTMLButtonElement;
  expect(blocked.disabled).toBe(true);
  expect(part('enableBlocked')?.textContent)
    .toBe('intelligence.enable.unavailable(intelligence.availability.model_ref_unresolved)');
  await click(blocked);
  expect(enableRequested).not.toHaveBeenCalled();

  // A control fault explains itself with its own stable code.
  await remount(off({ controlFault: 'control_record_corrupt' }));
  expect((part('enable') as HTMLButtonElement).disabled).toBe(true);
  expect(part('enableBlocked')?.textContent).toBe('intelligence.enable.unavailable(control_record_corrupt)');

  // A tier that is not `off` has nothing to switch on.
  await remount(status({ scopes: [{ ...row, tier: 'intelligent' }] }));
  expect(part('enable')).toBeNull();
  expect(part('enableBlocked')).toBeNull();

  // A peer surface never offers the local-only commands behind this action.
  await act(async () => { root.render(<span />); });
  await act(async () => { activateSurface('peer:second'); });
  mocks.status.mockResolvedValue(off());
  await render();
  expect(part('enable')).toBeNull();
  expect(part('enableBlocked')).toBeNull();
});

it('repeats the partition-pending outcome and re-reads when the page reports a confirmed enable', async () => {
  await render(true, { partitionPending: true });
  expect(part('partitionPending')?.textContent).toBe('intelligence.enable.partitionPending');
  expect(mocks.status).toHaveBeenCalledTimes(1);
  // The page bumps the token after a confirmed enable, so the card reads the host again
  // instead of deriving a tier of its own from the report.
  await render(true, { reloadToken: 1, partitionPending: true });
  expect(mocks.status).toHaveBeenCalledTimes(2);
  expect(part('partitionPending')?.textContent).toBe('intelligence.enable.partitionPending');
  await render(true, { reloadToken: 1 });
  expect(part('partitionPending')).toBeNull();
});

// The two switch actions are one slot: the tier decides which of them the header carries,
// and a Peer surface carries neither because every command behind them is local-only.
it('offers only the switch action the row tier asks for, and neither on a peer surface', async () => {
  const remount = async (value: unknown) => {
    await act(async () => { root.render(<span />); });
    mocks.status.mockResolvedValue(value);
    await render();
  };
  await remount(status({ scopes: [switchable] }));
  expect((part('disable') as HTMLButtonElement).textContent).toBe('intelligence.disable.action');
  expect((part('disable') as HTMLButtonElement).disabled).toBe(false);
  expect(part('enable')).toBeNull();

  await remount(status({ scopes: [{ ...switchable, tier: 'off' }] }));
  expect((part('enable') as HTMLButtonElement).textContent).toBe('intelligence.enable.action');
  expect(part('disable')).toBeNull();

  await act(async () => { root.render(<span />); });
  await act(async () => { activateSurface('peer:second'); });
  mocks.status.mockResolvedValue(status({ scopes: [switchable] }));
  await render();
  expect(part('enable')).toBeNull();
  expect(part('disable')).toBeNull();
});

it('keeps the OFF action disabled with its reason when the row cannot be switched off', async () => {
  const remount = async (value: unknown) => {
    await act(async () => { root.render(<span />); });
    mocks.status.mockResolvedValue(value);
    await render();
  };
  // A control fault says why with its own stable code.
  await remount(status({ scopes: [{ ...switchable, controlFault: 'control_record_corrupt' }] }));
  expect((part('disable') as HTMLButtonElement).disabled).toBe(true);
  expect(part('disableBlocked')?.textContent).toBe('intelligence.disable.unavailable(control_record_corrupt)');
  await click(part('disable'));
  expect(mocks.confirm).not.toHaveBeenCalled();
  expect(mocks.disable).not.toHaveBeenCalled();

  // Without a generation this card never read, the host would compare a value that does
  // not exist, so the action says that instead of guessing one.
  await remount(status({ scopes: [{ ...switchable, generation: null }] }));
  expect((part('disable') as HTMLButtonElement).disabled).toBe(true);
  expect(part('disableBlocked')?.textContent)
    .toBe('intelligence.disable.unavailable(intelligence.disable.generationUnknown)');
  expect(part('enableBlocked')).toBeNull();
});

it('confirms the OFF, sends the generation the row holds and re-reads the state it left', async () => {
  mocks.status.mockResolvedValueOnce(status({ scopes: [switchable] }));
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'off' }] }));
  mocks.listEntries.mockResolvedValue([entry()]);
  await render();
  expect((part('disable') as HTMLButtonElement).disabled).toBe(false);
  await click(part('disable'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: 'intelligence.disable.confirmTitle', message: 'intelligence.disable.confirmMessage',
    type: 'warning', confirmDanger: true, confirmText: 'intelligence.disable.confirm',
  }));
  expect(mocks.disable).toHaveBeenCalledExactlyOnceWith('project-a', 5);
  // The card reads the host again instead of deriving off from the report.
  expect(mocks.status).toHaveBeenCalledTimes(2);
  expect(part('tier')?.textContent).toBe('intelligence.tier.off');
  expect(part('disableNotice')?.getAttribute('data-disable-notice')).toBe('disabled');
  expect(part('disableNotice')?.textContent).toBe('intelligence.disable.notice.disabled');
  // An off tier is the one state that offers Enable, so the switch reads as switched.
  expect(part('enable')).not.toBeNull();
  expect(part('disable')).toBeNull();
  // The entry list is not refetched: the switch moved, the entries did not.
  expect(mocks.listEntries).toHaveBeenCalledTimes(1);
});

it('sends no OFF when the confirmation is dismissed', async () => {
  mocks.confirm.mockResolvedValue(false);
  mocks.status.mockResolvedValue(status({ scopes: [switchable] }));
  await render();
  await click(part('disable'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.disable).not.toHaveBeenCalled();
  expect(mocks.status).toHaveBeenCalledTimes(1);
  expect(part('disable')?.hasAttribute('disabled')).toBe(false);
  expect(part('disableNotice')).toBeNull();
  expect(part('tier')?.textContent).toBe('intelligence.tier.intelligent');
});

it('reads the record again and says it changed when the generation moved', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [switchable] }));
  mocks.disable.mockRejectedValue({ code: 'stale_generation', detail: null });
  mocks.listEntries.mockResolvedValue([entry()]);
  await render();
  await click(part('disable'));
  expect(mocks.disable).toHaveBeenCalledExactlyOnceWith('project-a', 5);
  expect(mocks.status).toHaveBeenCalledTimes(2);
  expect(part('disableNotice')?.getAttribute('data-disable-notice')).toBe('changed');
  expect(part('disableNotice')?.textContent).toBe('intelligence.disable.notice.changed');
  // A moved record is not a failure of the workspace: the card still paints its state.
  expect(part('unavailableReason')).toBeNull();
  expect(part('tier')).not.toBeNull();
  expect(part('enable')).toBeNull();
  // The re-read is quiet, so the entry list it did not change is not read again.
  expect(mocks.listEntries).toHaveBeenCalledTimes(1);
  expect(all('entry')).toHaveLength(1);
});

// `stopping` is the host's own answer to a write that reaches it mid-drain; `host_closed`
// is the desktop command's answer once no host is held. Both mean the same thing here.
it.each([
  ['stopping', null],
  ['host_closed', 'drain_timed_out'],
])('answers a stopping host (%s) with the localized line and no raw code', async (code, detail) => {
  mocks.status.mockResolvedValue(status({ scopes: [switchable] }));
  mocks.disable.mockRejectedValue({ code, detail });
  await render();
  await click(part('disable'));
  const notice = part('disableNotice');
  expect(notice?.getAttribute('data-disable-notice')).toBe('hostStopping');
  expect(notice?.textContent).toBe('intelligence.disable.notice.hostStopping');
  expect(notice?.textContent).not.toContain(code);
  if (detail) expect(notice?.textContent).not.toContain(detail);
  // A draining host is not a workspace failure: no failure rendering, and no immediate
  // re-read either, because the next read hides the section on its own.
  expect(part('unavailableReason')).toBeNull();
  expect(part('tier')).not.toBeNull();
  expect(mocks.status).toHaveBeenCalledTimes(1);
  // The line survives until a read succeeds.
  await render(true, { reloadToken: 1 });
  expect(mocks.status).toHaveBeenCalledTimes(2);
  expect(part('disableNotice')).toBeNull();
  expect(part('tier')).not.toBeNull();
});

it('says once that the host is still releasing the workspace, without polling', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [] }));
  mocks.scopeStatus.mockResolvedValue(switchable);
  await render();
  expect(mocks.status).toHaveBeenCalledTimes(1);
  expect(mocks.scopeStatus).toHaveBeenCalledTimes(1);
  await click(part('disable'));
  expect(mocks.disable).toHaveBeenCalledExactlyOnceWith('project-a', 5);
  // Exactly one re-read: the notice is derived from that answer, never from a timer.
  expect(mocks.status).toHaveBeenCalledTimes(2);
  expect(mocks.scopeStatus).toHaveBeenCalledTimes(2);
  expect(part('disableNotice')?.getAttribute('data-disable-notice')).toBe('stillStopping');
  expect(part('disableNotice')?.textContent).toBe('intelligence.disable.notice.stillStopping');
  await flush();
  await flush();
  expect(mocks.status).toHaveBeenCalledTimes(2);
  expect(mocks.scopeStatus).toHaveBeenCalledTimes(2);
  expect(part('disableNotice')?.getAttribute('data-disable-notice')).toBe('stillStopping');
});

it('drops the releasing line once the host finally reads off', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [] }));
  mocks.scopeStatus.mockResolvedValue(switchable);
  await render();
  await click(part('disable'));
  expect(part('disableNotice')?.getAttribute('data-disable-notice')).toBe('stillStopping');
  // The host finishes releasing the scope, and the next read of this card sees off. The
  // line described a moment that is over, so it must not sit beside the Enable action.
  mocks.scopeStatus.mockResolvedValue({ ...switchable, tier: 'off' });
  await render(true, { reloadToken: 1 });
  expect(part('tier')?.textContent).toBe('intelligence.tier.off');
  expect(part('enable')).not.toBeNull();
  expect(part('disableNotice')).toBeNull();
});

it('drops the partition-pending line once the switch reads off', async () => {
  // The page keeps the flag until the next enable, so the tier is what decides.
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, tier: 'off' }] }));
  await render(true, { partitionPending: true });
  expect(part('partitionPending')).toBeNull();
  expect(part('enable')).not.toBeNull();

  mocks.status.mockResolvedValue(status({ scopes: [switchable] }));
  await render(true, { partitionPending: true, reloadToken: 1 });
  expect(part('partitionPending')?.textContent).toBe('intelligence.enable.partitionPending');
});

it('keeps the accepted OFF out of the notice line when its re-read fails, and retries', async () => {
  mocks.status.mockResolvedValueOnce(status({ scopes: [switchable] }));
  mocks.status.mockResolvedValue(status({ scopes: [] }));
  mocks.scopeStatus.mockRejectedValueOnce({ code: 'REQUEST_TIMEOUT', message: 'Request timeout' });
  await render();
  expect(mocks.scopeStatus).not.toHaveBeenCalled();
  await click(part('disable'));
  expect(mocks.scopeStatus).toHaveBeenCalledTimes(1);
  // A failed confirmation read is a failure of that read, never a "still releasing" claim.
  expect(part('disableNotice')).toBeNull();
  expect(container.querySelector('[role="alert"]')?.textContent)
    .toContain('intelligence.unavailable(REQUEST_TIMEOUT)');
  expect(part('unavailableReason')).not.toBeNull();
  // The retry reads again, and that answer is what paints the switched-off card.
  mocks.scopeStatus.mockResolvedValue({ ...switchable, tier: 'off' });
  await click(container.querySelector('[role="alert"] button'));
  expect(part('unavailableReason')).toBeNull();
  expect(part('tier')?.textContent).toBe('intelligence.tier.off');
  expect(part('enable')).not.toBeNull();
  expect(part('disableNotice')?.getAttribute('data-disable-notice')).not.toBe('stillStopping');
});

it('sends no OFF when the tab is deactivated while the confirmation is open', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [switchable] }));
  let release!: (value: boolean) => void;
  mocks.confirm.mockReturnValue(new Promise<boolean>(resolve => { release = resolve; }));
  await render();
  await act(async () => { (part('disable') as HTMLElement).click(); });
  // The tab leaves before the user answers, so the confirmation that comes back late
  // belongs to a card that may not write any more.
  await render(false);
  await act(async () => { release(true); });
  await flush();
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.disable).not.toHaveBeenCalled();
  expect(mocks.status).toHaveBeenCalledTimes(1);
});

it('does not leave the OFF action loading when the tab leaves during the write', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [switchable] }));
  let finish!: (value: unknown) => void;
  mocks.disable.mockReturnValue(new Promise(resolve => { finish = resolve; }));
  await render();
  await act(async () => { (part('disable') as HTMLElement).click(); });
  // While the write is in flight the action reports itself busy and refuses a second one.
  const busy = part('disable') as HTMLButtonElement;
  expect(busy.getAttribute('data-loading')).toBe('true');
  expect(busy.getAttribute('aria-busy')).toBe('true');
  expect(busy.disabled).toBe(true);
  await render(false);
  await act(async () => { finish({ generation: 6, changed: true }); });
  await flush();
  expect(mocks.disable).toHaveBeenCalledTimes(1);
  // Reactivating must not inherit a spinner from a write whose card is gone.
  await render(true);
  const idle = part('disable') as HTMLButtonElement;
  expect(idle.getAttribute('data-loading')).toBe('false');
  expect(idle.getAttribute('aria-busy')).toBeNull();
  expect(idle.disabled).toBe(false);
  expect(part('disableNotice')).toBeNull();
});

it('sends exactly one OFF when the action is clicked twice while it is in flight', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [switchable] }));
  let release!: (value: boolean) => void;
  mocks.confirm.mockReturnValue(new Promise<boolean>(resolve => { release = resolve; }));
  await render();
  const action = part('disable') as HTMLElement;
  await act(async () => { action.click(); action.click(); });
  await act(async () => { release(true); });
  await flush();
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.disable).toHaveBeenCalledTimes(1);
  expect(mocks.status).toHaveBeenCalledTimes(2);
});

it('reports any other OFF refusal with the localized reason and its technical details', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [switchable] }));
  mocks.disable.mockRejectedValue({ code: 'control_record_missing', detail: null });
  await render();
  await click(part('disable'));
  const alert = container.querySelector('[role="alert"]');
  expect(alert?.textContent).toContain('intelligence.unavailable(control_record_missing)');
  expect(part('tier')).toBeNull();
  expect(part('disableNotice')).toBeNull();
});

/** A second project of the same page, with the row a fresh OFF workspace projects. */
const otherWorkspace: WorkspaceInfo = { ...workspace, id: 'project-b', name: 'Project B', rootPath: '/b' };
const otherRow: WorkspaceIntelligenceScopeStatus = { workspaceId: 'project-b', tier: 'off',
  availability: 'available', controlFault: null, degraded: false, hostState: 'disabled', block: null,
  bindingReviewRequired: false, migration: null, generation: null };

it('keeps a late answer read for the previous project out of the project that replaced it', async () => {
  // Regression: a card that fenced a settled read by "still mounted and this surface is still
  // current" would paint the previous project's row in the next project's card, because both
  // checks stay true across a project switch on one surface. Only the per-read order drops it.
  let settlePrevious!: (value: unknown) => void;
  mocks.status.mockReturnValueOnce(new Promise(resolve => { settlePrevious = resolve; }));
  await render();
  mocks.status.mockResolvedValue(status({ scopes: [otherRow] }));
  await act(async () => { root.render(<WorkspaceIntelligenceSection workspace={otherWorkspace}
    scope={getActiveSurfaceScope()} isActive onEnableRequested={enableRequested} />); });
  await flush();
  expect(part('tier')?.textContent).toBe('intelligence.tier.off');
  expect(part('migration')).toBeNull();

  await act(async () => { settlePrevious(status()); });
  await flush();
  // The late answer for the first project carried an intelligent tier, a migration summary, a
  // degraded availability and a control fault. None of them may appear under the second one.
  expect(part('tier')?.textContent).toBe('intelligence.tier.off');
  expect(part('migration')).toBeNull();
  expect(part('degraded')).toBeNull();
  expect(part('controlFault')).toBeNull();
  expect(mocks.listEntries).toHaveBeenLastCalledWith('project-b');
});

// The saved policy one scope's control record may carry, built from the host's own codes.
// `present` and every state here describe stored configuration, never running state.
const savedPolicy = (overrides: Partial<WorkspaceIntelligenceSavedPolicy> = {}): WorkspaceIntelligenceSavedPolicy => ({
  present: true,
  domains: [
    { domain: 'memory', state: 'off', autonomy: null, fault: null },
    { domain: 'cron', state: 'off', autonomy: null, fault: null },
    { domain: 'collaboration', state: 'off', autonomy: null, fault: null },
  ],
  approval: { mode: 'off', fault: null },
  ...overrides,
});
/** Mounts the section again with another host answer, so a new row paints on a fresh read. */
async function remountScope(value: unknown) {
  await act(async () => { root.render(<span />); });
  mocks.status.mockResolvedValue(value);
  await render();
}

it('reports an absent persisted cursor as a saved-state fact without claiming a partition', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, cursor: { state: 'absent', fault: null } }] }));
  await render();
  const line = part('cursor');
  expect(line?.tagName).toBe('P');
  expect(line?.getAttribute('data-cursor-state')).toBe('absent');
  expect(line?.textContent).toBe('intelligence.cursor.labelintelligence.cursor.absent');
  // Nothing is stored, so there is no code to show and no value to invent either.
  expect(line?.querySelector('code')).toBeNull();
});

it('reports a persisted cursor as a state and never as a value', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, cursor: { state: 'persisted', fault: null } }] }));
  await render();
  const line = part('cursor');
  expect(line?.getAttribute('data-cursor-state')).toBe('persisted');
  expect(line?.textContent).toBe('intelligence.cursor.labelintelligence.cursor.persisted');
  // The DTO carries no cursor text, path or partition key, so none can be rendered.
  expect(line?.querySelector('code')).toBeNull();
});

it('names the stable fault code beside a cursor this host could not read', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable,
    cursor: { state: 'unavailable', fault: 'cursor_record_corrupt' } }] }));
  await render();
  const line = part('cursor');
  expect(line?.getAttribute('data-cursor-state')).toBe('unavailable');
  expect(line?.textContent).toBe('intelligence.cursor.labelintelligence.cursor.unavailablecursor_record_corrupt');
  const code = line?.querySelector('code');
  expect(code?.textContent).toBe('cursor_record_corrupt');
  expect(code?.className).toBe('project-intelligence__code');
});

it('reports a host that sends no cursor field as not reported instead of inventing a state', async () => {
  // `switchable` is what a host built before the cursor read existed sends: no field at all.
  await render();
  const line = part('cursor');
  expect(line?.getAttribute('data-cursor-state')).toBe('not_reported');
  expect(line?.textContent).toBe('intelligence.cursor.labelintelligence.cursor.notReported');
  expect(line?.querySelector('code')).toBeNull();
  // Neither state the host did not answer is painted in its place.
  expect(line?.textContent).not.toContain('intelligence.cursor.persisted');
  expect(line?.textContent).not.toContain('intelligence.cursor.absent');
  expect(line?.textContent).not.toContain('intelligence.cursor.unavailable');
});

it('lists the saved domains in the host order with their state and autonomy localized', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, policy: savedPolicy({
    domains: [
      { domain: 'memory', state: 'active', autonomy: 'recommend', fault: null },
      { domain: 'cron', state: 'off', autonomy: null, fault: null },
      { domain: 'collaboration', state: 'active', autonomy: 'preauthorized_auto', fault: null },
    ],
    approval: { mode: 'recommend', fault: null },
  }) }] }));
  await render();
  const block = part('policy');
  expect(block?.tagName).toBe('DL');
  expect(block?.getAttribute('data-policy-present')).toBe('true');
  // The header says these are saved settings; it never says that anything runs.
  expect(part('policyLabel')?.textContent).toBe('intelligence.policy.label');
  const rows = all('domain');
  expect(rows.map(node => node.getAttribute('data-domain'))).toEqual(['memory', 'cron', 'collaboration']);
  expect(rows.map(node => node.querySelector('dt')?.textContent)).toEqual([
    'intelligence.domain.memory', 'intelligence.domain.cron', 'intelligence.domain.collaboration',
  ]);
  expect(rows.map(node => node.querySelector('dd')?.textContent)).toEqual([
    'intelligence.domain.active · intelligence.autonomy.recommend',
    'intelligence.domain.off',
    'intelligence.domain.active · intelligence.autonomy.preauthorized_auto',
  ]);
  // The approval row states its saved mode alone, with no "not executed" line for this mode.
  expect(part('approval')?.getAttribute('data-approval-mode')).toBe('recommend');
  expect(part('approval')?.textContent).toBe('intelligence.approval.labelintelligence.approval.recommend');
  expect(part('policyNotInEffect')).toBeNull();
});

it('renders the saved auto-timeout mode with the not-executed line and no duration', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable,
    policy: savedPolicy({ approval: { mode: 'auto_timeout', fault: null } }) }] }));
  await render();
  const approval = part('approval');
  expect(approval?.getAttribute('data-approval-mode')).toBe('auto_timeout');
  expect(approval?.textContent).toBe(
    'intelligence.approval.labelintelligence.approval.auto_timeout · intelligence.approval.notExecuted',
  );
  // The host projects no duration, so nothing here renders a number the payload does not carry.
  const text = approval?.textContent ?? '';
  expect(text).not.toMatch(/\d/);
  expect(approval?.querySelector('code')).toBeNull();
});

it('shows a saved policy this host could not project as neither domains nor approval modes', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable, policy: null }] }));
  await render();
  const block = part('policy');
  expect(block?.getAttribute('data-policy-present')).toBe('unreadable');
  expect(block?.textContent).toBe('intelligence.policy.labelintelligence.policy.unreadable');
  // `null` is not the closed policy: no domain row and no approval row is invented for it.
  expect(part('policyLabel')).toBeNull();
  expect(all('domain')).toHaveLength(0);
  expect(part('approval')).toBeNull();
  expect(part('policyNotInEffect')).toBeNull();
  expect(block?.textContent).not.toContain('intelligence.domain.');
});

it('reports a host that sends no policy field as not reported instead of a closed policy', async () => {
  await render();
  const block = part('policy');
  expect(block?.getAttribute('data-policy-present')).toBe('not_reported');
  expect(block?.textContent).toBe('intelligence.policy.labelintelligence.policy.notReported');
  expect(part('policyLabel')).toBeNull();
  expect(all('domain')).toHaveLength(0);
  expect(part('approval')).toBeNull();
  expect(block?.textContent).not.toContain('intelligence.domain.');
});

it('says a saved active domain is not in effect only while the scope reads off', async () => {
  const activePolicy = savedPolicy({
    domains: [
      { domain: 'memory', state: 'active', autonomy: 'low_risk_auto', fault: null },
      { domain: 'cron', state: 'off', autonomy: null, fault: null },
      { domain: 'collaboration', state: 'off', autonomy: null, fault: null },
    ],
  });
  await remountScope(status({ scopes: [{ ...switchable, tier: 'off', policy: activePolicy }] }));
  expect(part('policyNotInEffect')?.textContent).toBe('intelligence.policy.notInEffect');
  // The saved rows still render: the line adds one fact, it does not replace them.
  expect(all('domain')).toHaveLength(3);
  expect(all('domain')[0].querySelector('dd')?.textContent)
    .toBe('intelligence.domain.active · intelligence.autonomy.low_risk_auto');
  // The same saved policy under a tier that is not off carries no such line.
  await remountScope(status({ scopes: [{ ...switchable, tier: 'baseline', policy: activePolicy }] }));
  expect(part('policyNotInEffect')).toBeNull();
  expect(all('domain')).toHaveLength(3);
});

it('renders the cursor and policy facts with no control of any kind', async () => {
  mocks.status.mockResolvedValue(status({ scopes: [{ ...switchable,
    cursor: { state: 'unavailable', fault: 'cursor_record_corrupt' },
    policy: savedPolicy({
      domains: [
        { domain: 'memory', state: 'active', autonomy: 'recommend', fault: null },
        { domain: 'cron', state: 'unreadable', autonomy: null, fault: 'domain_state_unknown' },
        { domain: 'collaboration', state: 'off', autonomy: null, fault: null },
      ],
      approval: { mode: 'unreadable', fault: 'approval_mode_unknown' },
    }) }] }));
  await render();
  const interactive = 'button, input, select, textarea, a, details, summary,'
    + ' [role="switch"], [role="checkbox"], [role="slider"]';
  for (const name of ['cursor', 'policy']) {
    const node = part(name);
    expect(node).not.toBeNull();
    expect(node!.querySelectorAll(interactive)).toHaveLength(0);
  }
  // The two fault codes are the only raw text the block adds, and they are plain code.
  expect(part('policy')?.querySelectorAll('code')).toHaveLength(2);
});

