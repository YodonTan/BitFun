/** @vitest-environment jsdom */
/**
 * The learned-rule block while a governance pass is still running.
 *
 * A pass runs inside the host and the frontend cannot cancel one, so this block owns three facts:
 * a workspace's own in-flight item is never submitted twice (not on A -> B -> A, not on a remount
 * of the surface), another workspace is never blocked by it, and an answer that arrives after the
 * user moved on belongs to the workspace that asked for it. A real transport timeout is reported
 * as what it is - the frontend stopped waiting and cancelled nothing - and the host's `scope_busy`
 * answer reads as its own sentence on every path that can meet it.
 *
 * These are behavior tests, not probes. No fixture carries user content: every value is a synthetic
 * code or count, no rule text, no prompt, no answer, no path, no token and no model reference
 * travels through a fixture, and no test writes to the console.
 */
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { getActiveSurfaceScope, resetDeviceSurfaceForTest } from '@/infrastructure/peer-device/deviceSurface';
import type { WorkspaceIntelligenceOfflineMerge,
  WorkspaceIntelligenceRuleCandidates,
  WorkspaceIntelligenceScanReport } from '@/infrastructure/api/service-api/WorkspaceIntelligenceAPI';
import { WorkspaceIntelligenceRules } from './WorkspaceIntelligenceRules';

const mocks = vi.hoisted(() => ({ scanRules: vi.fn(), rescanRules: vi.fn(), listRuleCandidates: vi.fn(),
  decideRuleCandidate: vi.fn(), mergeRuleCandidates: vi.fn(), rollbackRuleMerge: vi.fn(),
  addWorkspaceIntelligenceRule: vi.fn(), confirm: vi.fn() }));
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
    mergeRuleCandidates: mocks.mergeRuleCandidates, rollbackRuleMerge: mocks.rollbackRuleMerge,
    addWorkspaceIntelligenceRule: mocks.addWorkspaceIntelligenceRule } };
});

const list = (overrides: Partial<WorkspaceIntelligenceRuleCandidates> = {}): WorkspaceIntelligenceRuleCandidates => ({
  pending: [], effective: [], retired: [], revoked: [], ...overrides,
});
const scan = (overrides: Partial<WorkspaceIntelligenceScanReport> = {}): WorkspaceIntelligenceScanReport => ({
  code: 'generated', modelId: null, sessionsListed: 1, sessionsScanned: 1, promptsExamined: 0,
  answersExamined: 0, promptsSent: 0, answersSent: 0, promptsExcluded: 0, candidates: 0,
  sessionsSettled: 1, sessionsPending: 0, released: 0, releaseCode: null, dedupCode: null,
  storeCode: null, ...overrides,
});
const merge = (overrides: Partial<WorkspaceIntelligenceOfflineMerge> = {}): WorkspaceIntelligenceOfflineMerge => ({
  code: 'merged', mergeId: 'merge-test', applied: [], proposals: [], rolledBack: false, ...overrides,
});
const englishRules = (): Record<string, unknown> => {
  // The runner's working directory is `src/web-ui`, so the owning surface's catalog is read from
  // the locale tree rather than through the lazy i18n runtime.
  const path = resolve(process.cwd(), 'src/locales/en-US/scenes/project-resources.json');
  return JSON.parse(readFileSync(path, 'utf8')).intelligence.rules as Record<string, unknown>;
};

/** The catalog sentences this block's own tests read, in one locale. */
interface BusyCatalog {
  model: { code: Record<string, string> };
  rules: { refusal: Record<string, string>; human: Record<string, string>;
    merge: { code: Record<string, string> }; code: Record<string, string>;
    noBackgroundLearning: string };
}
const busyCatalog = (locale: string): BusyCatalog =>
  (JSON.parse(readFileSync(resolve(process.cwd(),
    `src/locales/${locale}/scenes/project-resources.json`), 'utf8')) as { intelligence: BusyCatalog }).intelligence;

/** The rejection a transport deadline produces: a transport code and no product pair. */
const clientTimeout = () => Object.assign(new Error('Request timeout'), {
  code: 'REQUEST_TIMEOUT',
  details: { originalError: { message: 'Request timeout' } },
});

let container: HTMLDivElement;
let root: Root;
const part = (name: string) => container.querySelector(`[data-intelligence-part="${name}"]`);
const all = (name: string) => [...container.querySelectorAll(`[data-intelligence-part="${name}"]`)];
const flush = () => act(async () => { for (let tick = 0; tick < 6; tick += 1) await Promise.resolve(); });
async function render(workspaceId = 'project-a', isActive = true) {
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
const scanButton = () => part('scan') as HTMLButtonElement;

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

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  resetDeviceSurfaceForTest();
});

// Browsing another project is not a continuation of the previous project's pass: the browsed
// workspace is usable at once, and the previous project's late answer neither paints here nor
// releases this workspace's own pass.
it('does not block the browsed workspace on a pass of the previous one', async () => {
  let settlePrevious!: (value: unknown) => void;
  mocks.scanRules.mockImplementationOnce(() => new Promise(resolve => { settlePrevious = resolve; }));
  await render('project-a');
  await click(scanButton());
  expect(mocks.scanRules).toHaveBeenCalledTimes(1);

  await render('project-b');
  expect(scanButton().disabled).toBe(false);
  expect(part('rules')?.getAttribute('aria-busy')).toBe('false');

  // The browsed workspace starts its own pass, which is still running when the previous answers.
  mocks.scanRules.mockImplementationOnce(() => new Promise(() => {}));
  await click(scanButton());
  expect(mocks.scanRules).toHaveBeenLastCalledWith('project-b');

  await act(async () => { settlePrevious(scan()); });
  await flush();
  expect(part('scanReport')).toBeNull();
  expect(scanButton().disabled).toBe(true);
});

// Coming back to a workspace whose pass is still running shows that pass as running: the same item
// is not submitted again, and the host's answer is this workspace's own report.
it('does not submit the same pass twice when the user browses A -> B -> A', async () => {
  let settleScan!: (value: unknown) => void;
  mocks.scanRules.mockImplementationOnce(() => new Promise(resolve => { settleScan = resolve; }));
  await render('project-a');
  await click(scanButton());
  await render('project-b');
  await render('project-a');

  expect(scanButton().disabled).toBe(true);
  await click(scanButton());
  expect(mocks.scanRules).toHaveBeenCalledTimes(1);

  await act(async () => { settleScan(scan({ code: 'generated', candidates: 1 })); });
  await flush();
  expect(part('scanReport')?.getAttribute('data-scan-code')).toBe('generated');
  expect(scanButton().disabled).toBe(false);
});

// One workspace still runs one action at a time: a second action of the same workspace is not sent
// while its first one is in flight.
it('keeps one workspace to one action at a time', async () => {
  mocks.scanRules.mockImplementationOnce(() => new Promise(() => {}));
  await render('project-a');
  await click(scanButton());
  await click(part('rescan'));
  await click(part('merge'));
  expect(mocks.scanRules).toHaveBeenCalledTimes(1);
  expect(mocks.rescanRules).not.toHaveBeenCalled();
  expect(mocks.mergeRuleCandidates).not.toHaveBeenCalled();
});

// A real transport timeout is reported as what it is: the frontend stopped waiting, cancelled
// nothing and retried nothing. The block stays usable instead of claiming a cancellation it never
// performed.
it('reports a real transport timeout without claiming a cancellation', async () => {
  mocks.scanRules.mockRejectedValueOnce(clientTimeout());
  await render('project-a');
  await click(scanButton());

  expect(part('rulesFailure')?.textContent).toBe('intelligence.unavailable(REQUEST_TIMEOUT)');
  expect(part('transportTimeout')?.textContent).toBe('intelligence.rules.failure.transportTimeout');
  // No rendered line claims that anything was cancelled, and nothing was sent a second time.
  expect(container.textContent).not.toMatch(/cancel/i);
  expect(mocks.scanRules).toHaveBeenCalledTimes(1);
  expect(scanButton().disabled).toBe(false);
});

// The host's own `scope_busy` answer reads as its own sentence on every path that can meet it: a
// scan report, a merge report, a refused pass and a refused rule write.
it('localizes scope_busy on every path that can meet it', async () => {
  mocks.scanRules.mockResolvedValueOnce(scan({ code: 'scope_busy' }));
  await render('project-a');
  await click(scanButton());
  expect(part('scanCode')?.textContent).toBe('intelligence.rules.code.scope_busy');

  await act(async () => { root.render(<span />); });
  mocks.mergeRuleCandidates.mockResolvedValueOnce(merge({ code: 'scope_busy', mergeId: '' }));
  await render('project-a');
  await click(part('merge'));
  expect(part('mergeOutcome')?.textContent).toBe('intelligence.rules.merge.code.scope_busy');

  // A pass the host refuses outright is a product state, not a fault of the call.
  await act(async () => { root.render(<span />); });
  mocks.scanRules.mockRejectedValueOnce({ code: 'scope_busy', detail: null });
  await render('project-a');
  await click(scanButton());
  const refusal = part('rulesRefusal');
  expect(refusal?.getAttribute('role')).toBe('status');
  expect(refusal?.querySelector('[data-intelligence-part="refusalText"]')?.textContent)
    .toBe('intelligence.rules.refusal.scope_busy');
  expect(refusal?.querySelector('[data-intelligence-part="refusalCode"]')?.textContent).toBe('scope_busy');
  expect(part('rulesFailure')).toBeNull();

  // A rule the user wrote is refused the same way, and writes nothing.
  await act(async () => { root.render(<span />); });
  mocks.addWorkspaceIntelligenceRule.mockResolvedValueOnce({ code: 'scope_busy', rule: null });
  await render('project-a');
  const input = part('humanRule')?.querySelector('input') as HTMLInputElement;
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
  await act(async () => {
    setter.call(input, 'a rule the user typed');
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await flush();
  await click(part('humanAdd'));
  expect(part('humanAnswer')?.textContent).toContain('intelligence.rules.human.busy');
});

// `stopping` is the host's own answer to a command that reaches it while it drains, and this round
// made it reachable for this block: a scan report, a rescan report and a rule the user wrote all
// read the one sentence that already exists for a stopping host instead of a raw code.
it('answers a stopping host with the host-stopping sentence on every path that can meet it', async () => {
  mocks.scanRules.mockResolvedValueOnce(scan({ code: 'stopping' }));
  await render('project-a');
  await click(scanButton());
  expect(part('scanCode')?.textContent).toBe('intelligence.disable.notice.hostStopping');

  await act(async () => { root.render(<span />); });
  mocks.rescanRules.mockResolvedValueOnce({ code: 'stopping', sidecar: { code: 'not_attempted' },
    answers: { code: 'not_attempted' } });
  await render('project-a');
  await click(part('rescan'));
  expect(part('rescanCode')?.textContent).toBe('intelligence.disable.notice.hostStopping');

  await act(async () => { root.render(<span />); });
  mocks.addWorkspaceIntelligenceRule.mockResolvedValueOnce({ code: 'stopping', rule: null });
  await render('project-a');
  const input = part('humanRule')?.querySelector('input') as HTMLInputElement;
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
  await act(async () => {
    setter.call(input, 'a rule the user typed');
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await flush();
  await click(part('humanAdd'));
  expect(part('humanAnswer')?.textContent).toContain('intelligence.disable.notice.hostStopping');
  expect(part('humanAnswerCode')?.textContent).toBe('stopping');
});

// Only a pass of this very project answers `scope_busy`, so no sentence may say that the host - or
// every project on it - is the busy one.
it('spells scope_busy as this project in every catalog, never as the host', () => {
  const namesProject: Record<string, RegExp> = {
    'en-US': /this project/i, 'zh-CN': /本项目|该项目/, 'zh-TW': /本專案|此專案/,
  };
  for (const [locale, project] of Object.entries(namesProject)) {
    const catalog = busyCatalog(locale);
    const sentences = [catalog.model.code.scope_busy, catalog.rules.refusal.scope_busy,
      catalog.rules.human.busy, catalog.rules.merge.code.scope_busy, catalog.rules.code.scope_busy];
    for (const text of sentences) {
      expect(text, locale).toMatch(project);
      expect(text, locale)
        .not.toMatch(/host is running|宿主|主機|全局|全域|globally|every project|all projects/i);
    }
  }
});

// Only a scan calls the model to learn. A rescan resets the progress the stores remember and
// learns nothing itself, so the sentence that states what learns rules may not name it as one, and
// it has to say that a scan is what reads the input again.
it('states in every catalog that only a scan learns and a rescan only resets progress', () => {
  const facts: Record<string, { learns: RegExp; resets: RegExp; nothing: RegExp; again: RegExp;
    merge: RegExp; scheduled: RegExp; wrong: RegExp }> = {
    'en-US': {
      learns: /learned only when you run a scan/i,
      resets: /rescan only resets/i,
      nothing: /learns nothing itself/i,
      again: /run scan again/i,
      merge: /merged only when you press merge/i,
      scheduled: /on a schedule/i,
      wrong: /scan or a rescan/i,
    },
    'zh-CN': {
      learns: /只有你发起扫描时才会学习规则/,
      resets: /重新扫描只会重置/,
      nothing: /自身不会学习/,
      again: /再点一次运行扫描/,
      merge: /只有你点击合并时才会进行合并/,
      scheduled: /不会定时/,
      wrong: /扫描或重新扫描/,
    },
    'zh-TW': {
      learns: /只有你發起掃描時才會學習規則/,
      resets: /重新掃描只會重置/,
      nothing: /本身不會學習/,
      again: /再點一次執行掃描/,
      merge: /只有你點擊合併時才會進行合併/,
      scheduled: /不會定時/,
      wrong: /掃描或重新掃描/,
    },
  };
  for (const [locale, expected] of Object.entries(facts)) {
    const text = busyCatalog(locale).rules.noBackgroundLearning;
    expect(text, locale).toMatch(expected.learns);
    expect(text, locale).toMatch(expected.resets);
    expect(text, locale).toMatch(expected.nothing);
    expect(text, locale).toMatch(expected.again);
    expect(text, locale).toMatch(expected.merge);
    expect(text, locale).toMatch(expected.scheduled);
    expect(text, locale).not.toMatch(expected.wrong);
  }
});

// The sentences themselves carry the facts, in the catalog the surface reads.
it('spells the timeout and the busy answer in the catalog', () => {
  const rules = englishRules() as { failure: Record<string, string>; refusal: Record<string, string>;
    human: Record<string, string>; merge: { code: Record<string, string> } };
  const timeout = rules.failure.transportTimeout;
  expect(timeout).toMatch(/stopped waiting/i);
  expect(timeout).toMatch(/nothing was cancelled|not cancelled/i);
  expect(timeout).toMatch(/may still be running/i);
  expect(timeout).toMatch(/nothing was retried|not retried|no automatic retry/i);
  for (const text of [rules.refusal.scope_busy, rules.merge.code.scope_busy]) {
    expect(text).toMatch(/pass/i);
    expect(text).toMatch(/nothing was (started|applied|changed)/i);
  }
  expect(rules.human.busy).toMatch(/no rule was written|nothing was written/i);
});

// Verification: a list read issued for the previous workspace cannot replace the browsed one.
it('keeps a late list read of the previous workspace from replacing the browsed one', async () => {
  let settlePreviousList!: (value: WorkspaceIntelligenceRuleCandidates) => void;
  mocks.listRuleCandidates.mockImplementationOnce(() => new Promise(resolve => { settlePreviousList = resolve; }));
  await render('project-a');
  mocks.listRuleCandidates.mockResolvedValue(list({
    effective: [{ candidateId: 'rule-b', ruleText: 'b', sourceKind: 'prompt', modelId: 'm',
      controlGeneration: 1, decidedAtRevision: null, lastMergeId: null, reasonCode: null }],
  }));
  await render('project-b');
  expect(all('effectiveRule')).toHaveLength(1);

  await act(async () => {
    settlePreviousList(list({
      effective: [{ candidateId: 'rule-a', ruleText: 'a', sourceKind: 'prompt', modelId: 'm',
        controlGeneration: 1, decidedAtRevision: null, lastMergeId: null, reasonCode: null }],
    }));
  });
  await flush();

  expect(all('effectiveRule').map(row => row.getAttribute('data-candidate-id'))).toEqual(['rule-b']);
});

// Verification: a pass that answers after the block is gone writes nothing and reads nothing more.
it('sends nothing and paints nothing after the block is unmounted while a pass is running', async () => {
  let settleHost!: (value: unknown) => void;
  mocks.scanRules.mockImplementationOnce(() => new Promise(resolve => { settleHost = resolve; }));
  await render('project-a');
  await click(scanButton());

  await act(async () => { root.render(<span />); });
  await act(async () => { settleHost(scan()); });
  await flush();

  expect(mocks.scanRules).toHaveBeenCalledTimes(1);
  expect(mocks.listRuleCandidates).toHaveBeenCalledTimes(1);
  expect(container.textContent).toBe('');
});
