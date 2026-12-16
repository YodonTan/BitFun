/**
 * The long governance passes: what the frontend waits for, and what it may send twice.
 *
 * A scan and a merge run a governance model inside the host, so the host itself bounds them (one
 * generation and one classification are each bounded, and a scan walks two of them plus its own
 * IO). A rescan runs no model at all - it only resets the progress the stores remember - and shares
 * their deadline and their per-workspace item because it is the same kind of write the frontend
 * cannot cancel. The frontend must therefore wait for the host's own answer instead of abandoning a
 * pass it cannot cancel, and it must never send the same pass twice for one workspace - not when
 * the user browses A -> B -> A, and not when the surface remounts while the pass is still running.
 *
 * These are behavior tests, not probes: they state what the boundary must keep doing. No fixture
 * carries user content - every value is a synthetic code or count, no rule text, no prompt, no
 * answer, no path, no token and no model reference travels through a fixture, and no test writes to
 * the console.
 */
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { activateSurface, LOCAL_SURFACE_ID } from '@/infrastructure/peer-device/deviceSurface';

const adapterMocks = vi.hoisted(() => ({
  request: vi.fn(),
  listen: vi.fn(() => () => {}),
  connect: vi.fn(async () => {}),
  disconnect: vi.fn(async () => {}),
  isConnected: vi.fn(() => true),
}));

vi.mock('../adapters', async () => {
  const actual = await vi.importActual<typeof import('../adapters')>('../adapters');
  return {
    getTransportAdapter: () => adapterMocks,
    isPeerLocalOnlyCommand: () => false,
    isExpectedTauriRequestError: actual.isExpectedTauriRequestError,
  };
});

vi.mock('@/shared/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() }),
}));

vi.mock('@/shared/utils/startupTrace', () => ({
  estimateJsonBytes: vi.fn(() => 1),
  isRemoteTraceRequest: vi.fn(() => false),
  startupTrace: { recordApiCall: vi.fn() },
}));

import { workspaceIntelligenceAPI, workspaceIntelligenceFailure } from './WorkspaceIntelligenceAPI';

/** The synthetic workspace ids every test uses; they name no real project. */
const WORKSPACE_A = 'workspace-a';
const WORKSPACE_B = 'workspace-b';

/**
 * How long the fake host takes to answer: longer than two bounded model segments, which is the
 * slowest a real scan gets before its own IO. A rescan runs no model and never needs this long; it
 * is measured here only because it shares the one deadline.
 */
const SLOW_HOST_MS = 250_000;

/** What the shared request deadline was before the long passes got a budget of their own. */
const DEFAULT_DEADLINE_MS = 30_000;

/** One synthetic answer per command, carrying codes and counts only. */
const HOST_ANSWERS = {
  scanRules: { code: 'generated', modelId: null, sessionsListed: 1, sessionsScanned: 1,
    promptsExamined: 0, answersExamined: 0, promptsSent: 0, answersSent: 0, promptsExcluded: 0,
    candidates: 0, sessionsSettled: 1, sessionsPending: 0, released: 0, releaseCode: null,
    dedupCode: null, storeCode: null },
  rescanRules: { code: 'reset', sidecar: { state: 'reset', code: 'reset', revision: 1 },
    answers: { state: 'reset', code: 'reset', revision: 1 } },
  mergeRuleCandidates: { code: 'merged', mergeId: 'merge-test', applied: [], proposals: [],
    rolledBack: false },
} as const;

type PassCommand = keyof typeof HOST_ANSWERS;

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (error: unknown) => void;
}

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

/** Whether a call has settled yet, without consuming its answer. */
function settled(call: Promise<unknown>): () => boolean {
  let done = false;
  void call.then(() => { done = true; }, () => { done = true; });
  return () => done;
}

beforeEach(() => {
  activateSurface(LOCAL_SURFACE_ID);
  vi.clearAllMocks();
  vi.useFakeTimers();
});

afterEach(() => {
  vi.useRealTimers();
});

// A pass the host is still running stays the caller's call. The frontend cannot cancel one, so
// giving up early only tells the user it failed while the host keeps holding its pass.
it.each(['scanRules', 'rescanRules', 'mergeRuleCandidates'] as const)(
  'waits for a slow %s pass instead of abandoning it before the host answers',
  async command => {
    const host = deferred<unknown>();
    adapterMocks.request.mockImplementationOnce(() => host.promise);
    const call = workspaceIntelligenceAPI[command](WORKSPACE_A);
    const isSettled = settled(call);

    await vi.advanceTimersByTimeAsync(DEFAULT_DEADLINE_MS);
    expect(isSettled()).toBe(false);
    // The host's own bound is two model segments plus IO, and the pass is still running inside it.
    await vi.advanceTimersByTimeAsync(SLOW_HOST_MS - DEFAULT_DEADLINE_MS - 1_000);
    expect(isSettled()).toBe(false);

    host.resolve(HOST_ANSWERS[command]);
    await expect(call).resolves.toEqual(HOST_ANSWERS[command]);
    // One pass, one request: nothing is retried behind the caller's back.
    expect(adapterMocks.request).toHaveBeenCalledTimes(1);
  },
);

// One workspace, one pass, one request - however often the surface asks for it while the pass is
// still running. Browsing away and back, or remounting, must not submit the same item twice.
it('sends one request per workspace and command while that pass is still running', async () => {
  const scanA = deferred<unknown>();
  const scanB = deferred<unknown>();
  adapterMocks.request.mockImplementationOnce(() => scanA.promise)
    .mockImplementationOnce(() => scanB.promise);
  const first = workspaceIntelligenceAPI.scanRules(WORKSPACE_A);
  const again = workspaceIntelligenceAPI.scanRules(WORKSPACE_A);

  // A remounted surface asking for the same pass gets the running one, not a second request.
  expect(again).toBe(first);
  expect(adapterMocks.request).toHaveBeenCalledTimes(1);
  expect(adapterMocks.request).toHaveBeenLastCalledWith('scan_rules', { request: { workspaceId: WORKSPACE_A } },
    expect.anything());

  // Another workspace is its own item: it is neither deduplicated nor blocked by the first one.
  const other = workspaceIntelligenceAPI.scanRules(WORKSPACE_B);
  expect(other).not.toBe(first);
  expect(adapterMocks.request).toHaveBeenCalledTimes(2);
  expect(adapterMocks.request).toHaveBeenLastCalledWith('scan_rules', { request: { workspaceId: WORKSPACE_B } },
    expect.anything());

  scanA.resolve(HOST_ANSWERS.scanRules);
  scanB.resolve(HOST_ANSWERS.scanRules);
  await expect(first).resolves.toEqual(HOST_ANSWERS.scanRules);
  await expect(other).resolves.toEqual(HOST_ANSWERS.scanRules);

  // A settled pass is no longer in flight, so a later pass of the same workspace is a new request.
  adapterMocks.request.mockResolvedValueOnce(HOST_ANSWERS.scanRules);
  await expect(workspaceIntelligenceAPI.scanRules(WORKSPACE_A)).resolves.toEqual(HOST_ANSWERS.scanRules);
  expect(adapterMocks.request).toHaveBeenCalledTimes(3);
});

// A merge and a scan of one workspace are different items, so one running does not answer for the
// other.
it('keeps different commands of one workspace apart', async () => {
  const scan = deferred<unknown>();
  const merge = deferred<unknown>();
  adapterMocks.request.mockImplementationOnce(() => scan.promise)
    .mockImplementationOnce(() => merge.promise);
  const scanning = workspaceIntelligenceAPI.scanRules(WORKSPACE_A);
  const merging = workspaceIntelligenceAPI.mergeRuleCandidates(WORKSPACE_A);

  expect(merging).not.toBe(scanning);
  expect(adapterMocks.request).toHaveBeenCalledTimes(2);

  scan.resolve(HOST_ANSWERS.scanRules);
  merge.resolve(HOST_ANSWERS.mergeRuleCandidates);
  await expect(scanning).resolves.toEqual(HOST_ANSWERS.scanRules);
  await expect(merging).resolves.toEqual(HOST_ANSWERS.mergeRuleCandidates);
});

// A refusal is the host's own answer and is never re-sent.
it('does not retry a pass the host refused', async () => {
  adapterMocks.request.mockRejectedValueOnce({ code: 'scope_busy', detail: null });
  const failure = await workspaceIntelligenceAPI.scanRules(WORKSPACE_A).then(() => null, error => error);
  // The transport wraps the host's pair, so the refusal is read the way a surface reads it.
  expect(workspaceIntelligenceFailure(failure).code).toBe('scope_busy');
  expect(adapterMocks.request).toHaveBeenCalledTimes(1);
});

// The budget belongs to the long passes alone: a short read keeps the shared deadline, so this
// change never widens every command.
it('leaves the shared deadline on the short reads', async () => {
  const host = deferred<unknown>();
  adapterMocks.request.mockImplementationOnce(() => host.promise);
  const call = workspaceIntelligenceAPI.listRuleCandidates(WORKSPACE_A);
  const isSettled = settled(call);

  await vi.advanceTimersByTimeAsync(DEFAULT_DEADLINE_MS);
  expect(isSettled()).toBe(true);
  await expect(call).rejects.toMatchObject({ code: 'REQUEST_TIMEOUT' });
  expect(adapterMocks.request).toHaveBeenCalledTimes(1);
});
