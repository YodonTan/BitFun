/** @vitest-environment jsdom */
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { activateSurface, getActiveSurfaceScope, resetDeviceSurfaceForTest } from '@/infrastructure/peer-device/deviceSurface';
import type { WorkspaceIntelligenceOfflineMerge,
  WorkspaceIntelligenceRescanReport,
  WorkspaceIntelligenceRuleCandidate,
  WorkspaceIntelligenceRuleCandidates,
  WorkspaceIntelligenceScanReport } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import { WorkspaceIntelligenceRules } from './WorkspaceIntelligenceRules';

const mocks = vi.hoisted(() => ({ scanRules: vi.fn(), rescanRules: vi.fn(), listRuleCandidates: vi.fn(),
  decideRuleCandidate: vi.fn(), mergeRuleCandidates: vi.fn(), rollbackRuleMerge: vi.fn(),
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
  return { ...actual, workspaceIntelligenceAPI: { scanRules: mocks.scanRules, rescanRules: mocks.rescanRules,
    listRuleCandidates: mocks.listRuleCandidates, decideRuleCandidate: mocks.decideRuleCandidate,
    mergeRuleCandidates: mocks.mergeRuleCandidates, rollbackRuleMerge: mocks.rollbackRuleMerge } };
});

const candidate = (overrides: Partial<WorkspaceIntelligenceRuleCandidate> = {}): WorkspaceIntelligenceRuleCandidate => ({
  candidateId: 'candidate-1', ruleText: 'Prefer the shared read helper.', sourceKind: 'prompt',
  modelId: 'gpt-5', controlGeneration: 3, decidedAtRevision: null, lastMergeId: null, reasonCode: null,
  ...overrides,
});
const list = (overrides: Partial<WorkspaceIntelligenceRuleCandidates> = {}): WorkspaceIntelligenceRuleCandidates => ({
  pending: [], effective: [], retired: [], revoked: [], ...overrides,
});
const scan = (overrides: Partial<WorkspaceIntelligenceScanReport> = {}): WorkspaceIntelligenceScanReport => ({
  code: 'generated', modelId: 'gpt-5', sessionsListed: 3, sessionsScanned: 2, promptsExamined: 5,
  answersExamined: 1, promptsSent: 4, answersSent: 1, promptsExcluded: 0, candidates: 2,
  sessionsSettled: 1, sessionsPending: 1, released: 0, releaseCode: null, dedupCode: 'dedup_failed',
  storeCode: null, ...overrides,
});
const rescan = (overrides: Partial<WorkspaceIntelligenceRescanReport> = {}): WorkspaceIntelligenceRescanReport => ({
  code: 'reset', sidecar: { state: 'reset', code: 'reset', revision: 9 },
  answers: { state: 'refused', code: 'store_unavailable', revision: null }, ...overrides,
});
const merge = (overrides: Partial<WorkspaceIntelligenceOfflineMerge> = {}): WorkspaceIntelligenceOfflineMerge => ({
  code: 'merged', mergeId: 'merge-1', applied: [], proposals: [], rolledBack: false, ...overrides,
});
const englishRules = (): Record<string, unknown> => {
  // The runner's working directory is `src/web-ui`, so the owning surface's catalog is read from
  // the locale tree rather than through the lazy i18n runtime.
  const path = resolve(process.cwd(), 'src/locales/en-US/scenes/project-resources.json');
  return JSON.parse(readFileSync(path, 'utf8')).intelligence.rules as Record<string, unknown>;
};
let container: HTMLDivElement;
let root: Root;
const part = (name: string) => container.querySelector(`[data-intelligence-part="${name}"]`);
const all = (name: string) => [...container.querySelectorAll(`[data-intelligence-part="${name}"]`)];
const flush = () => act(async () => { for (let tick = 0; tick < 6; tick += 1) await Promise.resolve(); });
async function render(isActive = true, workspaceId = 'project-a') {
  const scope = getActiveSurfaceScope();
  await act(async () => {
    root.render(<WorkspaceIntelligenceRules workspaceId={workspaceId} scope={scope} isActive={isActive} />);
  });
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
  mocks.listRuleCandidates.mockResolvedValue(list());
  mocks.confirm.mockResolvedValue(true);
  container = document.createElement('div');
  document.body.append(container);
  root = createRoot(container);
});
afterEach(() => { act(() => root.unmount()); container.remove(); resetDeviceSurfaceForTest(); });

it('lists every pending candidate with its source kind and model, and sends nothing', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({ pending: [candidate(),
    candidate({ candidateId: 'candidate-2', ruleText: 'Cite the owning module.', sourceKind: 'answer',
      modelId: 'claude-4' })] }));
  await render();
  expect(mocks.listRuleCandidates).toHaveBeenCalledExactlyOnceWith('project-a');
  expect(all('candidate')).toHaveLength(2);
  expect(part('candidateListTitle')?.textContent).toBe('intelligence.rules.candidateListTitle(2)');
  const rows = all('candidate');
  expect(rows[0].getAttribute('data-candidate-id')).toBe('candidate-1');
  expect(rows[0].getAttribute('data-source-kind')).toBe('prompt');
  expect(rows[0].querySelector('[data-intelligence-part="candidateRule"]')?.textContent)
    .toBe('Prefer the shared read helper.');
  expect(rows[0].querySelector('[data-intelligence-part="candidateSource"]')?.textContent)
    .toBe('intelligence.rules.sourceKind.prompt');
  expect(rows[1].querySelector('[data-intelligence-part="candidateSource"]')?.textContent)
    .toBe('intelligence.rules.sourceKind.answer');
  expect(rows[1].querySelector('[data-intelligence-part="candidateModel"]')?.textContent)
    .toBe('intelligence.rules.modelValue(claude-4)');
  // A proposal carries the two decisions a proposal may take, and no revoke.
  expect(rows[0].querySelectorAll('[data-intelligence-part="approve"], [data-intelligence-part="reject"]'))
    .toHaveLength(2);
  expect(rows[0].querySelector('[data-intelligence-part="revoke"]')).toBeNull();
  expect(mocks.scanRules).not.toHaveBeenCalled();
  expect(mocks.rescanRules).not.toHaveBeenCalled();
  expect(mocks.decideRuleCandidate).not.toHaveBeenCalled();
  expect(mocks.confirm).not.toHaveBeenCalled();
});

it('states the empty list as the empty state instead of an error', async () => {
  await render();
  expect(part('candidatesEmpty')?.textContent).toBe('intelligence.rules.empty');
  expect(part('candidate')).toBeNull();
  expect(part('effectiveTitle')).toBeNull();
  expect(part('retiredTitle')).toBeNull();
  expect(container.querySelector('[role="alert"]')).toBeNull();
  expect(mocks.scanRules).not.toHaveBeenCalled();
});

it('offers a revoke on the rules that are in force and nowhere else', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({ pending: [candidate()],
    effective: [candidate({ candidateId: 'rule-1', ruleText: 'Always run the narrow suite.' })] }));
  mocks.decideRuleCandidate.mockResolvedValue({ candidateId: 'rule-1', code: 'revoked',
    state: 'revoked', revision: 5, effective: false });
  await render();
  expect(part('effectiveTitle')?.textContent).toBe('intelligence.rules.effectiveTitle(1)');
  const rules = all('effectiveRule');
  expect(rules).toHaveLength(1);
  expect(rules[0].getAttribute('data-candidate-id')).toBe('rule-1');
  expect(rules[0].querySelector('[data-intelligence-part="effectiveRuleText"]')?.textContent)
    .toBe('Always run the narrow suite.');
  expect(rules[0].querySelectorAll('[data-intelligence-part="revoke"]')).toHaveLength(1);
  expect(rules[0].querySelector('[data-intelligence-part="approve"]')).toBeNull();
  expect(rules[0].querySelector('[data-intelligence-part="reject"]')).toBeNull();
  await click(rules[0].querySelector('[data-intelligence-part="revoke"]'));
  // The revoke is the only decision of the two groups that confirms first, and it names the
  // rule it takes out of force.
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: 'intelligence.rules.revokeTitle',
    message: 'intelligence.rules.revokeMessage(Always run the narrow suite.)',
    type: 'warning',
    confirmDanger: true,
    confirmText: 'intelligence.rules.revokeConfirm',
  }));
});

it('runs one scan and reports the codes and counts the pass answered', async () => {
  mocks.scanRules.mockResolvedValue(scan());
  await render();
  await click(part('scan'));
  expect(mocks.scanRules).toHaveBeenCalledExactlyOnceWith('project-a');
  expect(part('scanReport')?.getAttribute('data-scan-code')).toBe('generated');
  expect(part('scanCode')?.textContent).toBe('intelligence.rules.code.generated');
  expect(part('scanModel')?.textContent).toBe('gpt-5');
  expect(part('scanSessions')?.textContent).toBe('intelligence.rules.sessionsValue(3|2)');
  expect(part('scanPrompts')?.textContent).toBe('intelligence.rules.sentValue(4|5)');
  expect(part('scanAnswers')?.textContent).toBe('intelligence.rules.sentValue(1|1)');
  expect(part('scanCandidates')?.textContent).toBe('2');
  expect(part('scanDedupCode')?.textContent).toBe('dedup_failed');
  expect(part('scanReleaseCode')?.textContent).toBe('intelligence.rules.none');
  // A pass records candidates, so the block reads the list again afterwards.
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(2);
});

it('keeps an unknown scan code as its raw text instead of folding it into a sentence', async () => {
  mocks.scanRules.mockResolvedValue(scan({ code: 'resolver_timeout', modelId: null, candidates: 0,
    dedupCode: null, releaseCode: 'release_deferred', storeCode: 'sidecar_locked' }));
  await render();
  await click(part('scan'));
  expect(part('scanCode')?.textContent).toBe('resolver_timeout');
  expect(part('scanModel')).toBeNull();
  expect(part('scanDedupCode')?.textContent).toBe('intelligence.rules.none');
  expect(part('scanReleaseCode')?.textContent).toBe('release_deferred');
  expect(part('scanStoreCode')?.textContent).toBe('sidecar_locked');
});

it('says the subtitle that rules are learned only when the user asks', async () => {
  await render();
  const subtitle = part('rulesNoBackgroundLearning');
  // The block must state the explicit-action fact itself, so it cannot be read as learning that
  // runs on its own; it sits under the description in the same subtitle slot.
  expect(subtitle?.textContent).toBe('intelligence.rules.noBackgroundLearning');
  expect(part('rulesDescription')?.nextElementSibling).toBe(subtitle);
});

it('resets the learning progress alone without reading the candidate list again', async () => {
  mocks.rescanRules.mockResolvedValue(rescan());
  await render();
  expect(part('rescanHint')?.textContent).toBe('intelligence.rules.rescanHint');
  await click(part('rescan'));
  expect(mocks.rescanRules).toHaveBeenCalledExactlyOnceWith('project-a');
  expect(part('rescanReport')?.getAttribute('data-rescan-code')).toBe('reset');
  expect(part('rescanCode')?.textContent).toBe('intelligence.rules.code.reset');
  expect(part('rescanSidecar')?.textContent).toBe('reset');
  expect(part('rescanAnswers')?.textContent).toBe('store_unavailable');
  // The candidates a rescan preserves were never re-read, so no row could move.
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(1);
});

it('approves one proposal with the exact request and replaces the list it refetched', async () => {
  mocks.listRuleCandidates.mockResolvedValueOnce(list({ pending: [candidate()] }))
    .mockResolvedValueOnce(list({ effective: [candidate()] }));
  mocks.decideRuleCandidate.mockResolvedValue({ candidateId: 'candidate-1', code: 'approved',
    state: 'approved', revision: 4, effective: true });
  await render();
  expect(all('candidate')).toHaveLength(1);
  await click(part('approve'));
  expect(mocks.decideRuleCandidate).toHaveBeenCalledExactlyOnceWith('project-a', 'candidate-1', 'approve');
  // No confirmation guards an approval: only a revoke takes a rule out of force.
  expect(mocks.confirm).not.toHaveBeenCalled();
  // The row is not moved by this block: the host stops listing it as a proposal and lists it as
  // a rule in force, which is what the read that follows renders.
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(2);
  expect(all('candidate')).toHaveLength(0);
  expect(all('effectiveRule')).toHaveLength(1);
  expect(part('decision')?.getAttribute('data-decision-code')).toBe('approved');
  expect(part('decision')?.getAttribute('data-decision-state')).toBe('approved');
  expect(part('decision')?.getAttribute('data-decision-effective')).toBe('true');
  expect(part('decision')?.textContent).toBe('intelligence.rules.decision.effective');
});

it('rejects one proposal with the reject decision', async () => {
  mocks.listRuleCandidates.mockResolvedValueOnce(list({ pending: [candidate()] })).mockResolvedValueOnce(list());
  mocks.decideRuleCandidate.mockResolvedValue({ candidateId: 'candidate-1', code: 'rejected',
    state: 'rejected', revision: 4, effective: false });
  await render();
  await click(part('reject'));
  expect(mocks.decideRuleCandidate).toHaveBeenCalledExactlyOnceWith('project-a', 'candidate-1', 'reject');
  expect(mocks.confirm).not.toHaveBeenCalled();
  expect(part('decision')?.textContent).toBe('intelligence.rules.decision.rejected');
  expect(part('decision')?.getAttribute('data-decision-state')).toBe('rejected');
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(2);
});

it('revokes a rule in force and reports the withdrawal instead of a rejection', async () => {
  const rule = candidate({ candidateId: 'rule-1', ruleText: 'Always run the narrow suite.' });
  mocks.listRuleCandidates.mockResolvedValueOnce(list({ effective: [rule] })).mockResolvedValueOnce(list());
  mocks.decideRuleCandidate.mockResolvedValue({ candidateId: 'rule-1', code: 'revoked',
    state: 'revoked', revision: 5, effective: false });
  await render();
  expect(all('effectiveRule')).toHaveLength(1);
  await click(part('revoke'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.decideRuleCandidate).toHaveBeenCalledExactlyOnceWith('project-a', 'rule-1', 'revoke');
  // The withdrawn rule is in no group afterwards, so only the decision line reports it.
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(2);
  expect(all('effectiveRule')).toHaveLength(0);
  expect(all('candidate')).toHaveLength(0);
  expect(part('effectiveTitle')).toBeNull();
  expect(part('decision')?.getAttribute('data-decision-code')).toBe('revoked');
  expect(part('decision')?.getAttribute('data-decision-state')).toBe('revoked');
  expect(part('decision')?.getAttribute('data-decision-effective')).toBe('false');
  expect(part('decision')?.textContent).toBe('intelligence.rules.decision.revoked');
});

it('sends no revoke when the confirmation is dismissed', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({ effective: [candidate({ candidateId: 'rule-1' })] }));
  mocks.confirm.mockResolvedValue(false);
  await render();
  await click(part('revoke'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.decideRuleCandidate).not.toHaveBeenCalled();
  expect(part('decision')).toBeNull();
  expect(all('effectiveRule')).toHaveLength(1);
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(1);
});

it('shows a retired duplicate as a proposal that is not in force, never as a rule', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({
    pending: [],
    effective: [candidate({ candidateId: 'rule-1', ruleText: 'Always run the narrow suite.' })],
    retired: [candidate({ candidateId: 'proposal-2', ruleText: 'Run only the narrow suite.',
      reasonCode: 'duplicate_of' })],
  }));
  await render();
  expect(part('retiredTitle')?.textContent).toBe('intelligence.rules.retiredTitle(1)');
  expect(part('retiredHint')?.textContent).toBe('intelligence.rules.retiredHint');
  const retired = all('retiredProposal');
  expect(retired).toHaveLength(1);
  expect(retired[0].getAttribute('data-candidate-id')).toBe('proposal-2');
  expect(retired[0].querySelector('[data-intelligence-part="retiredRuleText"]')?.textContent)
    .toBe('Run only the narrow suite.');
  // The verdict that kept it out of force is stated instead of being dropped.
  expect(retired[0].querySelector('[data-intelligence-part="retiredReason"]')?.textContent)
    .toBe('intelligence.rules.reason.duplicate_of');
  // It carries no merge, so the row says so rather than vanishing or offering an undo.
  expect(retired[0].querySelector('[data-intelligence-part="neverMerged"]')?.textContent)
    .toBe('intelligence.rules.merge.neverMerged');
  expect(retired[0].querySelector('[data-intelligence-part="rollbackRow"]')).toBeNull();
  // A proposal is not decided from this group: no approve and no reject on it.
  expect(retired[0].querySelectorAll('[data-intelligence-part="approve"], [data-intelligence-part="reject"]'))
    .toHaveLength(0);
  expect(all('effectiveRule')).toHaveLength(1);
  expect(all('effectiveRule')[0].getAttribute('data-candidate-id')).toBe('rule-1');
  expect(part('decision')).toBeNull();
});

it('shows a withdrawn rule read-only at the revision it was withdrawn at', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({
    revoked: [candidate({ candidateId: 'rule-9', ruleText: 'Always run the narrow suite.',
      sourceKind: 'answer', decidedAtRevision: 7 })],
  }));
  await render();
  const group = part('revokedGroup') as HTMLDetailsElement;
  expect(group).toBeTruthy();
  // Collapsed: the withdrawn rows are history, not part of the working set.
  expect(group.open).toBe(false);
  expect(part('revokedTitle')?.textContent).toBe('intelligence.rules.revokedTitle(1)');
  expect(part('revokedHint')?.textContent).toBe('intelligence.rules.revokedHint');
  const row = part('revokedRule');
  expect(row?.getAttribute('data-candidate-id')).toBe('rule-9');
  expect(row?.getAttribute('data-decided-at-revision')).toBe('7');
  expect(part('revokedRuleText')?.textContent).toBe('Always run the narrow suite.');
  expect(part('revokedSource')?.textContent).toBe('intelligence.rules.sourceKind.answer');
  expect(part('revokedRevision')?.textContent).toBe('intelligence.rules.revokedAt(7)');
  // A withdrawal is final here: no approve, reject, revive or rollback on this row.
  expect(group.querySelectorAll('button')).toHaveLength(0);
  expect(mocks.decideRuleCandidate).not.toHaveBeenCalled();
});

it('says a withdrawn rule reported no revision instead of inventing one', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({
    revoked: [candidate({ candidateId: 'rule-9', decidedAtRevision: null })],
  }));
  await render();
  const row = part('revokedRule');
  expect(row?.hasAttribute('data-decided-at-revision')).toBe(false);
  expect(part('revokedRevision')?.textContent).toBe('intelligence.rules.revokedAtUnknown');
});

it('shows no withdrawn group at all when nothing was withdrawn', async () => {
  await render();
  expect(part('revokedGroup')).toBeNull();
  expect(part('revokedTitle')).toBeNull();
});

it('offers to roll back the merge a retired proposal came from', async () => {
  mocks.listRuleCandidates.mockResolvedValueOnce(list({
    effective: [candidate({ candidateId: 'rule-1', lastMergeId: 'merge-7' })],
    retired: [candidate({ candidateId: 'proposal-2', lastMergeId: 'merge-7',
      reasonCode: 'equivalent_to' })],
  })).mockResolvedValueOnce(list({ pending: [candidate({ candidateId: 'proposal-2' })] }));
  mocks.rollbackRuleMerge.mockResolvedValue(merge({ code: 'rolled_back', mergeId: 'merge-7',
    applied: ['rule-1'], rolledBack: true }));
  await render();
  // No merge ran in this session: the row's own merge id is what makes the undo reachable.
  expect(all('mergedRule')).toHaveLength(0);
  const row = all('retiredProposal')[0];
  const action = row.querySelector('[data-intelligence-part="rollbackRow"]');
  expect(action?.getAttribute('data-merge-id')).toBe('merge-7');
  expect(action?.getAttribute('aria-label')).toBe('intelligence.rules.merge.rollbackRowAria(merge-7)');
  await click(action);
  // The confirmation names the merge and counts only the rules that are in force for it: the
  // retired proposal itself is not one of them.
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: 'intelligence.rules.merge.rollbackTitle',
    message: 'intelligence.rules.merge.rollbackMessage(1|merge-7)',
    type: 'warning',
    confirmDanger: true,
    confirmText: 'intelligence.rules.merge.rollbackConfirm',
  }));
  expect(mocks.rollbackRuleMerge).toHaveBeenCalledExactlyOnceWith('project-a', 'merge-7');
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(2);
});

it('offers no rollback on a proposal whose merge left nothing in force', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({
    effective: [],
    retired: [candidate({ candidateId: 'proposal-2', lastMergeId: 'merge-9',
      reasonCode: 'duplicate_of' })],
  }));
  await render();
  const row = all('retiredProposal')[0];
  // The merge applied nothing, so an undo could only write a no-op: no control is offered.
  expect(row.querySelector('[data-intelligence-part="rollbackRow"]')).toBeNull();
  expect(mocks.confirm).not.toHaveBeenCalled();
  expect(mocks.rollbackRuleMerge).not.toHaveBeenCalled();
  // The row names a merge, so it is not a "never merged" row either.
  expect(row.querySelector('[data-intelligence-part="neverMerged"]')).toBeNull();
  expect(part('mergeResult')).toBeNull();
});

it('offers the undo of a fully applied merge from the rule that is in force', async () => {
  mocks.listRuleCandidates.mockResolvedValueOnce(list({
    effective: [candidate({ candidateId: 'rule-9', ruleText: 'Always run the narrow suite.',
      lastMergeId: 'merge-9' })],
  })).mockResolvedValueOnce(list({ pending: [candidate({ candidateId: 'rule-9' })] }));
  mocks.rollbackRuleMerge.mockResolvedValue(merge({ code: 'rolled_back', mergeId: 'merge-9',
    applied: ['rule-9'], rolledBack: true }));
  await render();
  // No merge ran in this session and nothing is retired: the rule in force carries the merge id,
  // which is the only handle an undo of a fully applied merge has.
  expect(all('mergedRule')).toHaveLength(0);
  expect(all('retiredProposal')).toHaveLength(0);
  const action = all('effectiveRule')[0].querySelector('[data-intelligence-part="rollbackRow"]');
  expect(action?.getAttribute('data-merge-id')).toBe('merge-9');
  expect(action?.getAttribute('aria-label')).toBe('intelligence.rules.merge.rollbackRowAria(merge-9)');
  await click(action);
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: 'intelligence.rules.merge.rollbackTitle',
    message: 'intelligence.rules.merge.rollbackMessage(1|merge-9)',
    type: 'warning',
    confirmDanger: true,
    confirmText: 'intelligence.rules.merge.rollbackConfirm',
  }));
  expect(mocks.rollbackRuleMerge).toHaveBeenCalledExactlyOnceWith('project-a', 'merge-9');
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(2);
  expect(all('effectiveRule')).toHaveLength(0);
});

it('says a retired proposal was never merged and offers no undo for it', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({
    retired: [candidate({ candidateId: 'proposal-2', lastMergeId: null })],
  }));
  await render();  const row = all('retiredProposal')[0];
  expect(row.querySelector('[data-intelligence-part="neverMerged"]')?.textContent)
    .toBe('intelligence.rules.merge.neverMerged');
  expect(row.querySelector('[data-intelligence-part="rollbackRow"]')).toBeNull();
  expect(mocks.rollbackRuleMerge).not.toHaveBeenCalled();
});

it('never says a candidate is in force unless the decision says it is', async () => {
  mocks.listRuleCandidates.mockResolvedValueOnce(list({ pending: [candidate()] })).mockResolvedValueOnce(list());
  // An approval the effective set does not list is still an approval, and is rendered as one.
  mocks.decideRuleCandidate.mockResolvedValue({ candidateId: 'candidate-1', code: 'approved',
    state: 'approved', revision: 4, effective: false });
  await render();
  await click(part('approve'));
  expect(part('decision')?.getAttribute('data-decision-effective')).toBe('false');
  expect(part('decision')?.textContent).toBe('intelligence.rules.decision.notEffective');
  expect(all('effectiveRule')).toHaveLength(0);
  expect(part('effectiveTitle')).toBeNull();
});

it('reports a refused decision as the store code that settled nothing', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({ pending: [candidate()] }));
  mocks.decideRuleCandidate.mockResolvedValue({ candidateId: 'candidate-1',
    code: 'duplicate_candidate_conflict', state: 'unchanged', revision: null, effective: false });
  await render();
  await click(part('approve'));
  // A refusal is an answer, not a failure: it keeps the status line and writes nothing.
  const decision = part('decision');
  expect(decision?.getAttribute('role')).toBe('status');
  expect(decision?.getAttribute('data-decision-code')).toBe('duplicate_candidate_conflict');
  expect(decision?.getAttribute('data-decision-state')).toBe('unchanged');
  expect(decision?.textContent).toBe('intelligence.rules.decision.duplicateCandidateConflict');
  expect(container.querySelector('[role="alert"]')).toBeNull();
  expect(all('candidate')).toHaveLength(1);
});

it('merges once, reports what the merge did, and names the rules it applied', async () => {
  mocks.listRuleCandidates.mockResolvedValueOnce(list({ pending: [candidate()] }))
    .mockResolvedValueOnce(list({ effective: [candidate()] }));
  mocks.mergeRuleCandidates.mockResolvedValue(merge({ applied: ['candidate-1'],
    proposals: [{ candidateId: 'candidate-2', reasonCode: 'duplicate_of' }] }));
  await render();
  await click(part('merge'));
  expect(mocks.mergeRuleCandidates).toHaveBeenCalledExactlyOnceWith('project-a');
  // Merging is not a destructive action on a rule, so it sends without a confirmation.
  expect(mocks.confirm).not.toHaveBeenCalled();
  expect(part('mergeResult')?.getAttribute('data-merge-code')).toBe('merged');
  expect(part('mergeOutcome')?.getAttribute('role')).toBe('status');
  expect(part('mergeOutcome')?.textContent).toBe('intelligence.rules.merge.code.merged');
  expect(part('mergeCounts')?.getAttribute('data-merge-applied')).toBe('1');
  expect(part('mergeCounts')?.getAttribute('data-merge-proposals')).toBe('1');
  expect(part('mergeCounts')?.textContent).toBe('intelligence.rules.merge.counts(1|1)');
  expect(part('mergeReplay')).toBeNull();
  // The applied id is named from the listing the block already holds, not from the answer.
  expect(part('mergedTitle')?.textContent).toBe('intelligence.rules.merge.appliedTitle(1)');
  expect(all('mergedRule')).toHaveLength(1);
  expect(part('mergedRuleText')?.textContent).toBe('Prefer the shared read helper.');
  // The listing is read again, so the rule shows up in force only because the host lists it.
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(2);
  expect(all('effectiveRule')).toHaveLength(1);
  expect(container.querySelector('[role="alert"]')).toBeNull();
});

it('offers the rollback on the merge result row and lists every reason code it kept', async () => {
  mocks.listRuleCandidates.mockResolvedValueOnce(list({ pending: [candidate()] }))
    .mockResolvedValueOnce(list({
      effective: [candidate({ candidateId: 'candidate-1', lastMergeId: 'merge-1' })],
      retired: [candidate({ candidateId: 'candidate-2', ruleText: 'Cite the owning module.',
        reasonCode: 'duplicate_of', lastMergeId: 'merge-1' })],
    }));
  mocks.mergeRuleCandidates.mockResolvedValue(merge({ applied: ['candidate-1'],
    proposals: [{ candidateId: 'candidate-2', reasonCode: 'duplicate_of' },
      { candidateId: 'candidate-3', reasonCode: 'equivalent_to' },
      { candidateId: 'candidate-4', reasonCode: 'conflicts_with' }] }));
  mocks.rollbackRuleMerge.mockResolvedValue(merge({ code: 'rolled_back', mergeId: 'merge-1',
    applied: ['candidate-1'], rolledBack: true }));
  await render();
  // Nothing has answered a merge yet, so no result row and no rollback exist.
  expect(part('mergeResult')).toBeNull();
  expect(part('mergeRollback')).toBeNull();
  await click(part('merge'));
  expect(part('mergeProposalsTitle')?.textContent).toBe('intelligence.rules.merge.proposalsTitle(3)');
  const proposals = all('mergeProposal');
  expect(proposals).toHaveLength(3);
  expect(proposals.map(row => row.getAttribute('data-reason-code')))
    .toEqual(['duplicate_of', 'equivalent_to', 'conflicts_with']);
  expect(proposals.map(row => row.querySelector('[data-intelligence-part="mergeProposalCode"]')?.textContent))
    .toEqual(['intelligence.rules.reason.duplicate_of', 'intelligence.rules.reason.equivalent_to',
      'intelligence.rules.reason.conflicts_with']);
  // The proposal text comes from the listing the block holds, next to the reason.
  expect(proposals[0].querySelector('[data-intelligence-part="mergeProposalText"]')?.textContent)
    .toBe('Cite the owning module.');
  // A proposal the listing no longer names keeps its id rather than painting an empty cell.
  expect(proposals[1].querySelector('[data-intelligence-part="mergeProposalText"]')?.textContent)
    .toBe('candidate-3');
  // The rollback sits on the result row and counts the rules in force for the merge, not the
  // merge answer's own claim.
  const rollback = part('mergeRollback');
  expect(rollback?.getAttribute('data-merge-id')).toBe('merge-1');
  await click(rollback);
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: 'intelligence.rules.merge.rollbackTitle',
    message: 'intelligence.rules.merge.rollbackMessage(1|merge-1)',
    type: 'warning',
    confirmDanger: true,
    confirmText: 'intelligence.rules.merge.rollbackConfirm',
  }));
  expect(mocks.rollbackRuleMerge).toHaveBeenCalledExactlyOnceWith('project-a', 'merge-1');
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(3);
  expect(all('effectiveRule')).toHaveLength(0);
  expect(part('mergeResult')?.getAttribute('data-merge-code')).toBe('rolled_back');
  expect(part('mergeResult')?.getAttribute('data-merge-rolled-back')).toBe('true');
  expect(part('mergeOutcome')?.textContent).toBe('intelligence.rules.merge.code.rolled_back');
  // A rolled-back merge cannot be rolled back again.
  expect(part('mergeRollback')).toBeNull();
});

it('keeps an unknown proposal reason code as its raw text instead of dropping the line', async () => {
  mocks.mergeRuleCandidates.mockResolvedValue(merge({ code: 'nothing_applied', mergeId: '',
    proposals: [{ candidateId: 'candidate-5', reasonCode: 'unclassified_v2' }] }));
  await render();
  await click(part('merge'));
  const row = all('mergeProposal')[0];
  expect(row.getAttribute('data-reason-code')).toBe('unclassified_v2');
  expect(row.querySelector('[data-intelligence-part="mergeProposalCode"]')?.textContent)
    .toBe('unclassified_v2');
});

it('offers no rollback for a merge that applied nothing and says why', async () => {
  mocks.mergeRuleCandidates.mockResolvedValue(merge({ code: 'nothing_applied', mergeId: '',
    applied: [], proposals: [{ candidateId: 'candidate-2', reasonCode: 'duplicate_of' }] }));
  await render();
  await click(part('merge'));
  expect(part('mergeOutcome')?.textContent).toBe('intelligence.rules.merge.code.nothing_applied');
  expect(part('mergeCounts')?.textContent).toBe('intelligence.rules.merge.counts(0|1)');
  // The merge is in the audit log, but the answer hands out no id, so there is nothing to undo.
  expect(part('nothingToUndo')?.textContent).toBe('intelligence.rules.merge.nothingToUndo');
  expect(part('mergeRollback')).toBeNull();
  expect(container.querySelector('[role="alert"]')).toBeNull();
});

it('sends no rollback when its confirmation is dismissed', async () => {
  mocks.mergeRuleCandidates.mockResolvedValue(merge({ applied: ['candidate-1'] }));
  mocks.confirm.mockResolvedValue(false);
  await render();
  await click(part('merge'));
  await click(part('mergeRollback'));
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  expect(mocks.rollbackRuleMerge).not.toHaveBeenCalled();
  // The merge answer still stands; no rollback line replaces it.
  expect(part('mergeResult')?.getAttribute('data-merge-code')).toBe('merged');
  expect(part('mergeRollback')).not.toBeNull();
});

it('renders a merge with nothing pending as a result without an audit claim', async () => {
  mocks.mergeRuleCandidates.mockResolvedValue(merge({ code: 'no_pending_candidates', mergeId: '',
    applied: [], proposals: [] }));
  await render();
  await click(part('merge'));
  expect(part('mergeOutcome')?.getAttribute('role')).toBe('status');
  expect(part('mergeOutcome')?.textContent).toBe('intelligence.rules.merge.code.no_pending_candidates');
  expect(part('mergeCounts')?.textContent).toBe('intelligence.rules.merge.counts(0|0)');
  expect(container.querySelector('[role="alert"]')).toBeNull();
  // No document was written at all, so the block claims no audit entry either.
  expect(part('nothingToUndo')).toBeNull();
  expect(part('mergeRollback')).toBeNull();

  // A replay carries its id, so it may still be rolled back.
  await act(async () => { root.render(<span />); });
  mocks.mergeRuleCandidates.mockResolvedValue(merge({ code: 'already_merged', applied: ['candidate-1'] }));
  await render();
  await click(part('merge'));
  expect(part('mergeOutcome')?.textContent).toBe('intelligence.rules.merge.code.already_merged');
  expect(part('mergeReplay')?.textContent).toBe('intelligence.rules.merge.replayed');
  expect(part('mergeRollback')).not.toBeNull();
});

it('keeps an unknown merge code as its raw text inside one generic sentence', async () => {
  mocks.mergeRuleCandidates.mockResolvedValue(merge({ code: 'classifier_unavailable', mergeId: '' }));
  await render();
  await click(part('merge'));
  expect(part('mergeOutcome')?.textContent).toBe('intelligence.rules.merge.otherCode(classifier_unavailable)');
  expect(part('mergeResult')?.getAttribute('data-merge-code')).toBe('classifier_unavailable');
  expect(part('mergeRollback')).toBeNull();
});

it('renders a merge refusal as a plain line', async () => {
  mocks.mergeRuleCandidates.mockRejectedValue({ code: 'scope_not_intelligent', detail: null });
  await render();
  await click(part('merge'));
  const refusal = part('rulesRefusal');
  expect(refusal?.getAttribute('role')).toBe('status');
  expect(refusal?.textContent).toBe('intelligence.rules.refusal.scope_not_intelligent');
  expect(part('mergeResult')).toBeNull();
  expect(container.querySelector('[role="alert"]')).toBeNull();
});

it('disables the merge and the rollback while a request is in flight', async () => {
  mocks.mergeRuleCandidates.mockResolvedValue(merge({ applied: ['candidate-1'] }));
  await render();
  await click(part('merge'));
  let settle!: (value: unknown) => void;
  mocks.rollbackRuleMerge.mockReturnValue(new Promise(resolve => { settle = resolve; }));
  await act(async () => { (part('mergeRollback') as HTMLElement).click(); });
  await flush();
  expect(mocks.confirm).toHaveBeenCalledTimes(1);
  const mergeButton = part('merge') as HTMLButtonElement;
  const rollbackButton = part('mergeRollback') as HTMLButtonElement;
  expect(mergeButton.disabled).toBe(true);
  expect(rollbackButton.disabled).toBe(true);
  expect(rollbackButton.getAttribute('data-loading')).toBe('true');
  await click(mergeButton);
  await click(rollbackButton);
  expect(mocks.mergeRuleCandidates).toHaveBeenCalledTimes(1);
  expect(mocks.rollbackRuleMerge).toHaveBeenCalledTimes(1);
  await act(async () => { settle(merge({ code: 'rolled_back', applied: ['candidate-1'], rolledBack: true })); });
  await flush();
  expect((part('merge') as HTMLButtonElement).disabled).toBe(false);
});

it('renders a product refusal as a plain line and never as a failure', async () => {
  mocks.scanRules.mockRejectedValue({ code: 'scope_not_intelligent', detail: null });
  await render();
  await click(part('scan'));
  const refusal = part('rulesRefusal');
  expect(refusal?.getAttribute('role')).toBe('status');
  expect(refusal?.getAttribute('data-refusal-code')).toBe('scope_not_intelligent');
  expect(refusal?.textContent).toBe('intelligence.rules.refusal.scope_not_intelligent');
  expect(part('rulesFailure')).toBeNull();
  expect(container.querySelector('[role="alert"]')).toBeNull();
  expect(part('refusalDetails')).toBeNull();

  // The same product state answers the list read, and is still not an error.
  await act(async () => { root.render(<span />); });
  mocks.listRuleCandidates.mockRejectedValue({ code: 'remote_workspace_unsupported', detail: null });
  await render();
  const refused = part('listRefusal');
  expect(refused?.getAttribute('role')).toBe('status');
  expect(refused?.textContent).toBe('intelligence.rules.refusal.remote_workspace_unsupported');
  expect(container.querySelector('[role="alert"]')).toBeNull();
  expect(part('candidateListTitle')).toBeNull();
});

it('reports a refused list read as a failure, keeping the transport text out of the sentence', async () => {
  const message = "command 'list_rule_candidates' is local-only and cannot run on peer";
  mocks.listRuleCandidates.mockRejectedValue({ code: 'COMMAND_FAILED', message,
    details: { originalError: message } });
  await render();
  expect(part('listFailure')?.getAttribute('role')).toBe('alert');
  expect(part('listUnavailableReason')?.textContent).toBe('intelligence.unsupportedRemote');
  expect(part('refusalMessage')?.textContent).toBe(message);
  expect(part('candidateListTitle')).toBeNull();

  // A host fault of its own keeps its stable code instead of the unsupported copy.
  await act(async () => { root.render(<span />); });
  mocks.listRuleCandidates.mockRejectedValue({ code: 'control_unavailable', detail: null });
  await render();
  expect(part('listUnavailableReason')?.textContent).toBe('intelligence.unavailable(control_unavailable)');
  expect(part('listRefusal')).toBeNull();
  expect(part('refusalMessage')).toBeNull();
});

it('keeps any other failure to the stable code and its technical details', async () => {
  mocks.scanRules.mockRejectedValue({ code: 'model_unresolvable', detail: null,
    message: 'provider answered 404' });
  await render();
  await click(part('scan'));
  const failure = part('rulesFailure');
  expect(failure?.getAttribute('role')).toBe('alert');
  // The sentence carries the stable code and nothing of the transport's own text.
  expect(failure?.textContent).toBe('intelligence.unavailable(model_unresolvable)');
  expect(failure?.textContent).not.toContain('provider answered 404');
  expect(part('refusalMessage')?.textContent).toBe('provider answered 404');
});

it('disables both actions while a request is in flight and sends nothing twice', async () => {
  let settle!: (value: unknown) => void;
  mocks.scanRules.mockReturnValue(new Promise(resolve => { settle = resolve; }));
  await render();
  await click(part('scan'));
  const busyScan = part('scan') as HTMLButtonElement;
  const busyRescan = part('rescan') as HTMLButtonElement;
  expect(busyScan.disabled).toBe(true);
  expect(busyScan.getAttribute('data-loading')).toBe('true');
  expect(busyRescan.disabled).toBe(true);
  await click(busyScan);
  await click(busyRescan);
  expect(mocks.scanRules).toHaveBeenCalledTimes(1);
  expect(mocks.rescanRules).not.toHaveBeenCalled();
  await act(async () => { settle(scan()); });
  await flush();
  expect((part('scan') as HTMLButtonElement).disabled).toBe(false);
  expect((part('rescan') as HTMLButtonElement).disabled).toBe(false);
});

it('disables every decision while one decision is in flight', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({
    pending: [candidate(), candidate({ candidateId: 'candidate-2' })],
    effective: [candidate({ candidateId: 'rule-1' })],
  }));
  let settle!: (value: unknown) => void;
  mocks.decideRuleCandidate.mockReturnValue(new Promise(resolve => { settle = resolve; }));
  await render();
  const rows = all('candidate');
  await act(async () => { (rows[0].querySelector('[data-intelligence-part="approve"]') as HTMLElement).click(); });
  await flush();
  expect(mocks.decideRuleCandidate).toHaveBeenCalledExactlyOnceWith('project-a', 'candidate-1', 'approve');
  const approves = all('approve') as HTMLButtonElement[];
  const rejects = all('reject') as HTMLButtonElement[];
  const revokes = all('revoke') as HTMLButtonElement[];
  expect(approves.every(button => button.disabled)).toBe(true);
  expect(rejects.every(button => button.disabled)).toBe(true);
  expect(revokes.every(button => button.disabled)).toBe(true);
  // Only the pressed button carries the spinner.
  expect(approves[0].getAttribute('data-loading')).toBe('true');
  expect(rejects[0].getAttribute('data-loading')).toBe('false');
  expect(revokes[0].getAttribute('data-loading')).toBe('false');
  await act(async () => { settle({ candidateId: 'candidate-1', code: 'approved', state: 'approved',
    revision: 4, effective: true }); });
  await flush();
  expect(mocks.decideRuleCandidate).toHaveBeenCalledTimes(1);
});

it('never calls a rule command on a peer surface', async () => {
  await act(async () => { activateSurface('peer:second'); });
  await render();
  expect(part('rulesUnsupportedRemote')?.textContent).toBe('intelligence.unsupportedRemote');
  expect(mocks.listRuleCandidates).not.toHaveBeenCalled();
  expect(part('scan')).toBeNull();
  expect(part('rescan')).toBeNull();
  expect(part('revoke')).toBeNull();
});

it('sends nothing once the tab is no longer active', async () => {
  mocks.listRuleCandidates.mockResolvedValue(list({ pending: [candidate()] }));
  await render();
  const approve = part('approve');
  await render(false);
  await click(approve);
  expect(mocks.decideRuleCandidate).not.toHaveBeenCalled();
});

it('reads nothing for a tab that is not active', async () => {
  await render(false);
  expect(mocks.listRuleCandidates).not.toHaveBeenCalled();
  expect(part('scan')).not.toBeNull();
});

it('keeps the catalog free of the claim that a verdict withdraws an approved rule', () => {
  const rules = englishRules();
  const strings: string[] = [];
  const walk = (value: unknown) => {
    if (typeof value === 'string') strings.push(value);
    else if (value && typeof value === 'object') Object.values(value).forEach(walk);
  };
  walk(rules);
  expect(strings.length).toBeGreaterThan(40);
  for (const text of strings) {
    // A dedup verdict retires a proposal; only a revoke takes a rule that is in force out.
    expect(text).not.toMatch(/approved rule\b[^.]*\b(removed|withdrawn|retired|out of force)\b/i);
    expect(text).not.toMatch(/\bduplicate\b[^.]*\b(removes|withdraws|retires)\b[^.]*\bapproved\b/i);
  }
  // The withdrawal has to read as a withdrawal, not as a rejection or a deletion.
  expect(rules.decision as Record<string, string>).toHaveProperty('revoked');
  expect((rules.decision as Record<string, string>).revoked).toMatch(/withdrawn/i);
  expect((rules.decision as Record<string, string>).revoked).not.toMatch(/rejected/i);
  expect(rules.revokeMessage as string).toMatch(/withdrawn/i);
  expect(rules.revokeMessage as string).toContain('{{rule}}');
});
