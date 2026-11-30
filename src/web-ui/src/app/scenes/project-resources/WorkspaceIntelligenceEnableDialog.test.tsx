/** @vitest-environment jsdom */
import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { resetDeviceSurfaceForTest } from '@/infrastructure/peer-device/deviceSurface';
import type { WorkspaceIntelligenceFingerprint,
  WorkspaceIntelligenceLegacyPreview } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import { WorkspaceIntelligenceEnableDialog } from './WorkspaceIntelligenceEnableDialog';

const mocks = vi.hoisted(() => ({ preview: vi.fn(), prepare: vi.fn(), cancel: vi.fn(), confirmEnable: vi.fn(),
  confirm: vi.fn() }));
vi.mock('@/infrastructure/i18n', () => ({
  useI18n: () => ({
    t: (key: string, options?: Record<string, unknown>) => options ? `${key}(${Object.values(options).join('|')})` : key,
    formatNumber: String,
  }),
}));
vi.mock('@/infrastructure/confirm-dialog', () => ({ confirmDialog: mocks.confirm }));
vi.mock('@/infrastructure/api/service-api/WorkspaceIntelligenceAPI', async importOriginal => {
  const actual = await importOriginal<typeof import('@/infrastructure/api/service-api/WorkspaceIntelligenceAPI')>();
  return { ...actual, workspaceIntelligenceAPI: { previewLegacy: mocks.preview, prepareEnable: mocks.prepare,
    cancelEnable: mocks.cancel, confirmEnable: mocks.confirmEnable } };
});

const fingerprint: WorkspaceIntelligenceFingerprint = { rowCount: 0, rowsDigest: 'rows', schemaShape: 'shape',
  derivedTreeHash: 'derived', notesTreeHash: 'notes', dbPresent: false };
const preview = (overrides: Partial<WorkspaceIntelligenceLegacyPreview> = {}): WorkspaceIntelligenceLegacyPreview => ({
  fingerprint, attributed: [], unattributed: [], diagnostics: [], ...overrides,
});
const legacyPreview = preview({
  fingerprint: { ...fingerprint, rowCount: 3, dbPresent: true },
  attributed: [{ threadId: 'thread-1', sourceUpdatedAt: 1_700_000_000, contentHash: 'hash-1' }],
  unattributed: [
    { kind: 'legacy_row', key: 'thread-9', reason: 'unnormalizable_path' },
    { kind: 'ad_hoc_note', key: 'notes/todo.md', reason: 'no_workspace_field' },
  ],
});
const report = { outcome: 'enabled', generation: 7, intelligent: false };
const onClose = vi.fn();
const onEnabled = vi.fn();
let container: HTMLDivElement;
let root: Root;
const part = (name: string) => document.querySelector(`[data-intelligence-enable-part="${name}"]`);
const all = (name: string) => [...document.querySelectorAll(`[data-intelligence-enable-part="${name}"]`)];
const button = (name: string) => part(name) as HTMLButtonElement | null;
const flush = () => act(async () => { for (let tick = 0; tick < 8; tick += 1) await Promise.resolve(); });
async function render() {
  await act(async () => {
    root.render(<WorkspaceIntelligenceEnableDialog workspaceId="project-a" workspaceName="Project A" isOpen
      onClose={onClose} onEnabled={onEnabled} />);
  });
  await flush();
}
async function click(control: Element | null | undefined) {
  expect(control).toBeTruthy();
  await act(async () => { (control as HTMLElement).click(); });
  await flush();
}
const group = (index: number) => all('choiceGroup')[index];
const radio = (index: number, value: string) => group(index).querySelector<HTMLInputElement>(`input[value="${value}"]`);
async function chooseLegacyRows() {
  await click(radio(0, 'keep_shared'));
  await click(radio(1, 'defer_recall'));
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  resetDeviceSurfaceForTest();
  vi.clearAllMocks();
  mocks.preview.mockResolvedValue(preview());
  mocks.prepare.mockResolvedValue(undefined);
  mocks.cancel.mockResolvedValue({ cancelled: true });
  mocks.confirmEnable.mockResolvedValue(report);
  mocks.confirm.mockResolvedValue(true);
  container = document.createElement('div');
  document.body.append(container);
  root = createRoot(container);
});
afterEach(() => { act(() => root.unmount()); container.remove(); resetDeviceSurfaceForTest(); });

it('confirms a source with nothing to migrate through the shared dialog and enables with no assignment', async () => {
  await render();
  expect(mocks.preview).toHaveBeenCalledExactlyOnceWith('project-a');
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: 'intelligence.enable.confirmTitle(Project A)',
    message: 'intelligence.enable.confirmMessage',
    type: 'warning',
    confirmText: 'intelligence.enable.confirm',
  }));
  expect(mocks.prepare).toHaveBeenCalledExactlyOnceWith('project-a');
  expect(mocks.confirmEnable).toHaveBeenCalledTimes(1);
  const [workspaceId, decision] = mocks.confirmEnable.mock.calls[0];
  expect(workspaceId).toBe('project-a');
  expect(decision.assignments).toEqual([]);
  expect(decision.source).toEqual(fingerprint);
  expect(typeof decision.decidedAtUnixMs).toBe('number');
  expect(decision.idempotencyKey.length).toBeGreaterThan(0);
  // The host prepares before it confirms, so the queued tenure is never left behind.
  expect(mocks.prepare.mock.invocationCallOrder[0]).toBeLessThan(mocks.confirmEnable.mock.invocationCallOrder[0]);
  expect(onEnabled).toHaveBeenCalledExactlyOnceWith(report);
  expect(onClose).toHaveBeenCalledTimes(1);
  expect(mocks.cancel).not.toHaveBeenCalled();
});

it('sends one decision per unattributed item and never preselects one', async () => {
  mocks.preview.mockResolvedValue(legacyPreview);
  await render();
  expect(part('attributedSummary')?.textContent).toBe('intelligence.enable.attributed(1)');
  expect(all('unattributedKey').map(node => node.textContent)).toEqual(['thread-9', 'notes/todo.md']);
  expect(all('unattributedKind').map(node => node.textContent))
    .toEqual(['intelligence.enable.kind.legacy_row', 'intelligence.enable.kind.ad_hoc_note']);
  expect(all('unattributedReason').map(node => node.textContent))
    .toEqual(['intelligence.enable.reason.unnormalizable_path', 'intelligence.enable.reason.no_workspace_field']);
  expect(all('choiceGroup')).toHaveLength(2);
  for (const index of [0, 1]) {
    const inputs = [...group(index).querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    expect(inputs.map(input => input.value)).toEqual(['keep_shared', 'defer_recall', 'assign_to']);
    expect(inputs.map(input => input.disabled)).toEqual([false, false, true]);
    expect(group(index).querySelectorAll('input:checked')).toHaveLength(0);
  }
  // The unsent third decision explains itself instead of vanishing.
  expect(radio(0, 'assign_to')?.closest('label')?.textContent).toContain('intelligence.enable.choice.assignToLater');
  expect(button('confirm')?.disabled).toBe(true);

  await click(radio(0, 'keep_shared'));
  expect(button('confirm')?.disabled).toBe(true);
  await click(radio(1, 'defer_recall'));
  expect(button('confirm')?.disabled).toBe(false);
  expect(mocks.confirm).not.toHaveBeenCalled();

  await click(button('confirm'));
  const [, decision] = mocks.confirmEnable.mock.calls[0];
  expect(decision.assignments).toEqual([
    { kind: 'keep_shared', key: 'thread-9', workspace: null },
    { kind: 'defer_recall', key: 'notes/todo.md', workspace: null },
  ]);
  expect(decision.source).toEqual(legacyPreview.fingerprint);
  expect(onEnabled).toHaveBeenCalledExactlyOnceWith(report);
  expect(onClose).toHaveBeenCalledTimes(1);
});

it('reads the preview again and drops every choice when the legacy source moved', async () => {
  mocks.preview.mockResolvedValue(legacyPreview);
  mocks.confirmEnable.mockRejectedValue({ code: 'source_changed', detail: null });
  await render();
  await chooseLegacyRows();
  await click(button('confirm'));
  expect(mocks.confirmEnable).toHaveBeenCalledTimes(1);
  expect(part('sourceChanged')?.textContent).toBe('intelligence.enable.sourceChanged');
  expect(mocks.preview).toHaveBeenCalledTimes(2);
  expect(all('choiceGroup')).toHaveLength(2);
  // A choice made on a source that no longer exists cannot be carried over.
  expect(group(0).querySelectorAll('input:checked')).toHaveLength(0);
  expect(group(1).querySelectorAll('input:checked')).toHaveLength(0);
  expect(button('confirm')?.disabled).toBe(true);
  expect(onEnabled).not.toHaveBeenCalled();
  expect(onClose).not.toHaveBeenCalled();
});

it('keeps a refused confirmation open with the localized reason and the raw message in the details', async () => {
  const message = 'the host refused the confirmation';
  mocks.preview.mockResolvedValue(legacyPreview);
  mocks.confirmEnable.mockRejectedValue({ code: 'COMMAND_FAILED', message,
    details: { originalError: { code: 'authority_changed', detail: 'binding_moved' } } });
  await render();
  await chooseLegacyRows();
  await click(button('confirm'));
  const alert = part('failureReason')?.closest('[role="alert"]');
  expect(alert?.textContent).toContain('intelligence.enable.failed(authority_changed: binding_moved)');
  expect(alert?.textContent).not.toContain(message);
  expect(part('refusalMessage')?.textContent).toBe(message);
  expect((part('failureDetails') as HTMLDetailsElement).open).toBe(false);
  expect(document.querySelector('[role="dialog"]')).not.toBeNull();
  expect(button('retry')).not.toBeNull();
  expect(mocks.cancel).not.toHaveBeenCalled();
  expect(onEnabled).not.toHaveBeenCalled();
  expect(onClose).not.toHaveBeenCalled();
});

it('releases a queued preparation when the dialog closes after a failure', async () => {
  mocks.preview.mockResolvedValue(legacyPreview);
  mocks.confirmEnable.mockRejectedValue({ code: 'authority_changed', detail: null });
  await render();
  await chooseLegacyRows();
  await click(button('confirm'));
  expect(mocks.prepare).toHaveBeenCalledTimes(1);
  await click(button('cancel'));
  expect(mocks.cancel).toHaveBeenCalledExactlyOnceWith('project-a');
  expect(onClose).toHaveBeenCalledTimes(1);
});

it('closes on Escape without preparing or enabling anything while the decisions are open', async () => {
  mocks.preview.mockResolvedValue(legacyPreview);
  await render();
  await act(async () => {
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
  });
  await flush();
  expect(onClose).toHaveBeenCalledTimes(1);
  // Nothing was prepared yet, so there is no queued tenure to release.
  expect(mocks.prepare).not.toHaveBeenCalled();
  expect(mocks.cancel).not.toHaveBeenCalled();
  expect(onEnabled).not.toHaveBeenCalled();
});

it('refuses to close while the confirmation is still in flight', async () => {
  let settle!: (value: unknown) => void;
  mocks.confirmEnable.mockReturnValue(new Promise(resolve => { settle = resolve; }));
  await render();
  expect(mocks.prepare).toHaveBeenCalledTimes(1);
  expect(part('close')?.hasAttribute('disabled')).toBe(true);
  await click(part('close'));
  await act(async () => {
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
  });
  await flush();
  expect(mocks.cancel).not.toHaveBeenCalled();
  expect(onClose).not.toHaveBeenCalled();
  await act(async () => { settle(report); });
  await flush();
  expect(onEnabled).toHaveBeenCalledExactlyOnceWith(report);
  expect(onClose).toHaveBeenCalledTimes(1);
  expect(mocks.cancel).not.toHaveBeenCalled();
});

it('releases a queued preparation when the page unmounts the dialog before the confirmation settles', async () => {
  let settle!: (value: unknown) => void;
  mocks.confirmEnable.mockReturnValue(new Promise(resolve => { settle = resolve; }));
  await render();
  // The prepare went through and the confirmation is still open, so the host holds the
  // tenure while the page can still take this dialog away (tab deactivation, keyed
  // project switch). Unmounting must release it even though nobody clicked close.
  expect(mocks.prepare).toHaveBeenCalledTimes(1);
  expect(mocks.cancel).not.toHaveBeenCalled();
  await act(async () => { root.unmount(); });
  expect(mocks.cancel).toHaveBeenCalledExactlyOnceWith('project-a');
  expect(onClose).not.toHaveBeenCalled();
  // A fresh root keeps the shared teardown valid, and the answer that arrives after the
  // unmount is fenced: it enables nothing and releases nothing twice.
  container.remove();
  container = document.createElement('div');
  document.body.append(container);
  root = createRoot(container);
  await act(async () => { settle(report); });
  await flush();
  expect(mocks.cancel).toHaveBeenCalledTimes(1);
  expect(onEnabled).not.toHaveBeenCalled();
});

it('treats an already enabled workspace as an accepted confirmation instead of a failure', async () => {
  // A confirmation this surface sent can be applied while its answer never arrives (a
  // transport timeout is enough). The retry then answers `already_enabled`, which is the
  // state the dialog asked for, so it must not render a Retry that can only fail again.
  mocks.confirmEnable.mockRejectedValue({ code: 'already_enabled', detail: null });
  await render();
  expect(onEnabled).toHaveBeenCalledExactlyOnceWith({ outcome: 'already_confirmed', generation: null, intelligent: null });
  expect(onClose).toHaveBeenCalledTimes(1);
  expect(part('failureReason')).toBeNull();
  expect(document.querySelector('[role="alert"]')).toBeNull();
  expect(button('retry')).toBeNull();
  expect(mocks.cancel).not.toHaveBeenCalled();
});

it('moves the focus into the open dialog and hands it back when the page closes it', async () => {
  // Regression: a dialog that opens without moving the focus leaves the keyboard on the page
  // behind it, so the first Tab and the Escape that has to cancel this dialog never reach it;
  // and one that closes without restoring the focus drops the user back to the document body
  // instead of the control they opened it from.
  mocks.preview.mockResolvedValue(legacyPreview);
  const trigger = document.createElement('button');
  trigger.textContent = 'intelligence.enable.action';
  document.body.append(trigger);
  trigger.focus();
  expect(document.activeElement).toBe(trigger);

  await render();
  const surface = document.querySelector('[role="dialog"]');
  expect(surface).not.toBeNull();
  expect(surface!.contains(document.activeElement)).toBe(true);
  expect(document.activeElement).not.toBe(trigger);

  // Escape cancels the open decisions from inside the dialog, so nothing is prepared.
  await act(async () => {
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
  });
  await flush();
  expect(onClose).toHaveBeenCalledTimes(1);
  expect(mocks.prepare).not.toHaveBeenCalled();

  // The page takes the dialog away, and the trigger it was opened from has the focus again.
  await act(async () => { root.render(<span />); });
  await flush();
  expect(document.activeElement).toBe(trigger);
  trigger.remove();
});
