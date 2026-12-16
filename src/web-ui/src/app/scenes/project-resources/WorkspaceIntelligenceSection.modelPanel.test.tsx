/** @vitest-environment jsdom */
/**
 * The governance model row while one of its writes is still running.
 *
 * A bind and a clear write the browsed workspace's own control record, so this row owns the same
 * three facts the rules block owns: a workspace's in-flight write is never submitted twice (not on
 * A -> B -> A), another workspace is never blocked by it, and an answer that arrives after the user
 * moved on belongs to the workspace that asked for it. The host's `scope_busy` answer reads as its
 * own sentence here too.
 *
 * No fixture carries user content: every value is a synthetic code, id or count, and no test writes
 * to the console.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { getActiveSurfaceScope, resetDeviceSurfaceForTest } from '@/infrastructure/peer-device/deviceSurface';
import { WorkspaceKind, WorkspaceType, type WorkspaceInfo } from '@/shared/types';
import type { WorkspaceIntelligenceModelOptions,
  WorkspaceIntelligenceScopeStatus } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import { WorkspaceIntelligenceSection } from './WorkspaceIntelligenceSection';

const mocks = vi.hoisted(() => ({ status: vi.fn(), scopeStatus: vi.fn(), listEntries: vi.fn(), deleteEntry: vi.fn(),
  disable: vi.fn(), confirm: vi.fn(), scanRules: vi.fn(), rescanRules: vi.fn(), listRuleCandidates: vi.fn(),
  decideRuleCandidate: vi.fn(), mergeRuleCandidates: vi.fn(), rollbackRuleMerge: vi.fn(),
  addWorkspaceIntelligenceRule: vi.fn(), listModels: vi.fn(), setModel: vi.fn(), clearModel: vi.fn() }));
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
    scanRules: mocks.scanRules, rescanRules: mocks.rescanRules, listRuleCandidates: mocks.listRuleCandidates,
    decideRuleCandidate: mocks.decideRuleCandidate, mergeRuleCandidates: mocks.mergeRuleCandidates,
    rollbackRuleMerge: mocks.rollbackRuleMerge, addWorkspaceIntelligenceRule: mocks.addWorkspaceIntelligenceRule,
    listWorkspaceIntelligenceModels: mocks.listModels, setWorkspaceIntelligenceModel: mocks.setModel,
    clearWorkspaceIntelligenceModel: mocks.clearModel } };
});

const workspaceOf = (id: string): WorkspaceInfo => ({ id, name: id, rootPath: `/${id}`,
  workspaceKind: WorkspaceKind.Normal, workspaceType: WorkspaceType.SingleProject, languages: [], tags: [],
  openedAt: '', lastAccessed: '' });
/** A row this host governs, with no control fault, so the model row offers its two actions. */
const rowOf = (id: string): WorkspaceIntelligenceScopeStatus => ({
  workspaceId: id, tier: 'baseline', availability: 'available', controlFault: null, degraded: false,
  hostState: 'ready', block: null, bindingReviewRequired: false, migration: null, generation: 5,
});
const models = (): WorkspaceIntelligenceModelOptions => ({ models: [
  { modelId: 'model-1', displayName: 'Model One', enabled: true },
  { modelId: 'model-2', displayName: 'Model Two', enabled: false },
] });
/** A row whose governance model is bound, so the row offers the clear action as well. */
const boundRow = (id: string): WorkspaceIntelligenceScopeStatus => ({ ...rowOf(id), tier: 'intelligent',
  model: { modelId: 'model-1', modelName: 'Model One' } });

let container: HTMLDivElement;
let root: Root;
const enableRequested = vi.fn();
const part = (name: string) => container.querySelector(`[data-intelligence-part="${name}"]`);
const flush = () => act(async () => { for (let tick = 0; tick < 6; tick += 1) await Promise.resolve(); });
const select = () => part('modelSelect')?.querySelector('select') as HTMLSelectElement;

async function render(workspaceId = 'project-a',
  row: WorkspaceIntelligenceScopeStatus = rowOf(workspaceId)) {
  mocks.status.mockResolvedValue({ hostState: 'ready', reason: null, surfaceAvailable: true,
    unavailability: null, scopes: [row] });
  const scope = getActiveSurfaceScope();
  await act(async () => {
    root.render(<WorkspaceIntelligenceSection workspace={workspaceOf(workspaceId)} scope={scope} isActive
      onEnableRequested={enableRequested} />);
  });
  await flush();
}
async function pick(modelId: string) {
  const native = select();
  expect(native).toBeTruthy();
  native.value = modelId;
  await act(async () => { native.dispatchEvent(new Event('change', { bubbles: true })); });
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
  mocks.scopeStatus.mockResolvedValue(rowOf('project-a'));
  mocks.listEntries.mockResolvedValue([]);
  mocks.listRuleCandidates.mockResolvedValue({ pending: [], effective: [], retired: [] });
  mocks.listModels.mockResolvedValue(models());
  mocks.setModel.mockResolvedValue({ code: 'bound', scope: { ...rowOf('project-a'), tier: 'intelligent',
    model: { modelId: 'model-1', modelName: 'Model One' } } });
  mocks.clearModel.mockResolvedValue({ code: 'cleared', scope: rowOf('project-a') });
  mocks.confirm.mockResolvedValue(true);
  container = document.createElement('div');
  document.body.append(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  resetDeviceSurfaceForTest();
});

// A bind of the previous project is that project's write: the browsed workspace keeps its own
// selector, and the late answer neither paints here nor makes this card read its model list again.
it('does not block the browsed workspace on a bind of the previous one', async () => {
  let settleBind!: (value: unknown) => void;
  mocks.setModel.mockImplementationOnce(() => new Promise(resolve => { settleBind = resolve; }));
  await render('project-a');
  await pick('model-1');
  expect(mocks.setModel).toHaveBeenCalledTimes(1);

  await render('project-b');
  expect(select().disabled).toBe(false);
  const readsForB = mocks.listModels.mock.calls.length;

  await act(async () => {
    settleBind({ code: 'bound', scope: { ...rowOf('project-a'), tier: 'intelligent',
      model: { modelId: 'model-1', modelName: 'Model One' } } });
  });
  await flush();
  expect(part('modelNotice')).toBeNull();
  expect(part('modelValue')?.textContent).toBe('intelligence.model.noneSelected');
  expect(mocks.listModels).toHaveBeenCalledTimes(readsForB);
});

// Coming back to a workspace whose bind is still running does not submit that bind again.
it('does not submit the same bind twice when the user browses A -> B -> A', async () => {
  mocks.setModel.mockImplementationOnce(() => new Promise(() => {}));
  await render('project-a');
  await pick('model-1');
  await render('project-b');
  await render('project-a');

  expect(select().disabled).toBe(true);
  await pick('model-1');
  expect(mocks.setModel).toHaveBeenCalledTimes(1);
});

// The host's own answer reads as its own sentence, on the answer path and on the refusal path.
it('localizes scope_busy on the model row', async () => {
  mocks.setModel.mockResolvedValueOnce({ code: 'scope_busy', scope: rowOf('project-a') });
  await render('project-a');
  await pick('model-1');
  expect(part('modelNotice')?.getAttribute('data-model-code')).toBe('scope_busy');
  expect(part('modelNotice')?.textContent).toBe('intelligence.model.code.scope_busy');

  await act(async () => { root.render(<span />); });
  mocks.setModel.mockRejectedValueOnce({ code: 'scope_busy', detail: null });
  await render('project-a');
  await pick('model-1');
  expect(part('modelFailureReason')?.textContent).toBe('intelligence.model.code.scope_busy');
});

// A draining host answers a bind with `stopping`, which this round made reachable here: the row
// shows the sentence the section already shows for a stopping host instead of a raw code.
it('answers a stopping host with the host-stopping sentence', async () => {
  mocks.setModel.mockResolvedValueOnce({ code: 'stopping', scope: rowOf('project-a') });
  await render('project-a');
  await pick('model-1');
  expect(part('modelNotice')?.getAttribute('data-model-code')).toBe('stopping');
  expect(part('modelNotice')?.textContent).toBe('intelligence.disable.notice.hostStopping');
});

// The confirmation is part of the write: while it is open both controls are disabled, so a second
// click is refused by the control itself instead of silently doing nothing.
it('disables the selector and the clear control while a clear confirmation is open', async () => {
  let settleConfirm!: (value: boolean) => void;
  mocks.confirm.mockImplementationOnce(() => new Promise<boolean>(resolve => { settleConfirm = resolve; }));
  await render('project-a', boundRow('project-a'));

  await click(part('modelClear'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(select().disabled).toBe(true);
  expect((part('modelClear') as HTMLButtonElement).disabled).toBe(true);

  // A second click opens no second confirmation and sends no clear.
  await click(part('modelClear'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.clearModel).not.toHaveBeenCalled();

  await act(async () => { settleConfirm(true); });
  await flush();
  expect(mocks.clearModel).toHaveBeenCalledTimes(1);
  // The write settled, so the selector is usable again.
  expect(select().disabled).toBe(false);
});
