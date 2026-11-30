/** @vitest-environment jsdom */
import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { activateSurface, getActiveSurfaceScope, resetDeviceSurfaceForTest } from '@/infrastructure/peer-device/deviceSurface';
import { WorkspaceKind, WorkspaceType, type WorkspaceInfo } from '@/shared/types';
import type { WorkspaceIntelligenceScopeStatus } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import { WorkspaceIntelligenceSection } from './WorkspaceIntelligenceSection';

const mocks = vi.hoisted(() => ({ status: vi.fn(), scopeStatus: vi.fn() }));
vi.mock('@/infrastructure/i18n', () => ({
  useI18n: () => ({
    t: (key: string, options?: Record<string, unknown>) => options ? `${key}(${Object.values(options).join('|')})` : key,
    formatNumber: String,
  }),
}));
vi.mock('@/infrastructure/api/service-api/WorkspaceIntelligenceAPI', async importOriginal => {
  const actual = await importOriginal<typeof import('@/infrastructure/api/service-api/WorkspaceIntelligenceAPI')>();
  return { ...actual, workspaceIntelligenceAPI: { getStatus: mocks.status, getScopeStatus: mocks.scopeStatus } };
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
let container: HTMLDivElement;
let root: Root;
const part = (name: string) => container.querySelector(`[data-intelligence-part="${name}"]`);
async function render(isActive = true) {
  const scope = getActiveSurfaceScope();
  await act(async () => { root.render(<WorkspaceIntelligenceSection workspace={workspace} scope={scope} isActive={isActive} />); });
  await act(async () => { await Promise.resolve(); });
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  resetDeviceSurfaceForTest();
  vi.clearAllMocks();
  mocks.status.mockResolvedValue(status());
  mocks.scopeStatus.mockResolvedValue(row);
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
