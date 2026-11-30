/** @vitest-environment jsdom */
import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { activateSurface, getActiveSurfaceScope, resetDeviceSurfaceForTest } from '@/infrastructure/peer-device/deviceSurface';
import { WorkspaceKind, WorkspaceType, type WorkspaceInfo } from '@/shared/types';
import type { WorkspaceIntelligenceEntryReport,
  WorkspaceIntelligenceScopeStatus } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import { WorkspaceIntelligenceSection } from './WorkspaceIntelligenceSection';

const mocks = vi.hoisted(() => ({ status: vi.fn(), scopeStatus: vi.fn(), listEntries: vi.fn(), deleteEntry: vi.fn(),
  confirm: vi.fn() }));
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
    listEntries: mocks.listEntries, deleteEntry: mocks.deleteEntry } };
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
const entry = (overrides: Partial<WorkspaceIntelligenceEntryReport> = {}): WorkspaceIntelligenceEntryReport => ({
  entryId: 'entry-1', kind: 'goal', state: 'active', revision: 1,
  statement: 'ship the scoped read', observedAtUnixMs: 1_700_000_000_000, ...overrides,
});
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
  mocks.deleteEntry.mockResolvedValue(undefined);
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
  const message = "command 'workspace_intelligence_delete_entry' is local-only and cannot run on peer";
  mocks.listEntries.mockResolvedValue([entry()]);
  mocks.deleteEntry.mockRejectedValue({ code: 'COMMAND_FAILED', message, details: { originalError: message } });
  await render();
  await click(all('entry')[0].querySelector('button'));
  const alert = container.querySelector('[role="alert"]');
  expect(alert?.textContent).toContain('intelligence.unsupportedRemote');
  expect(alert?.textContent).not.toContain('local-only');
  expect(part('refusalMessage')?.textContent).toBe(message);
  expect(all('entry')).toHaveLength(0);
  await click(alert?.querySelector('button'));
  expect(mocks.listEntries).toHaveBeenCalledTimes(2);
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
