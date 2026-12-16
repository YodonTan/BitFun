import { beforeEach, describe, expect, it, vi } from 'vitest';
import { isDeletableEntryState, WORKSPACE_INTELLIGENCE_PASS_TIMEOUT_MS, workspaceIntelligenceAPI, workspaceIntelligenceFailure, workspaceIntelligenceRefusalKind }
  from './WorkspaceIntelligenceAPI';

const invoke = vi.hoisted(() => vi.fn());
vi.mock('./ApiClient', () => ({ api: { invoke } }));

const decision = {
  idempotencyKey: 'decision-1',
  decidedAtUnixMs: 1_700_000_000_000,
  source: {
    rowCount: 2,
    rowsDigest: 'digest',
    schemaShape: 'shape',
    derivedTreeHash: 'derived',
    notesTreeHash: 'notes',
    dbPresent: true,
  },
  assignments: [
    { kind: 'keep_shared' as const, key: 'row-1', workspace: null },
    { kind: 'assign_to' as const, key: 'row-2', workspace: 'workspace-b' },
  ],
};

describe('workspace intelligence command boundary', () => {
  beforeEach(() => { invoke.mockReset(); invoke.mockResolvedValue(undefined); });

  it('probes the host status without a request payload', async () => {
    await workspaceIntelligenceAPI.getStatus();
    expect(invoke).toHaveBeenCalledExactlyOnceWith('workspace_intelligence_get_status', {});
  });

  it('reads one workspace scope by catalogue id', async () => {
    await workspaceIntelligenceAPI.getScopeStatus('workspace-a');
    expect(invoke).toHaveBeenCalledExactlyOnceWith('workspace_intelligence_get_scope_status', {
      request: { workspaceId: 'workspace-a' },
    });
  });

  it('sends the legacy preview, preparation and cancellation as workspace-scoped requests', async () => {
    await workspaceIntelligenceAPI.previewLegacy('workspace-a');
    expect(invoke).toHaveBeenLastCalledWith('workspace_intelligence_preview_legacy', {
      request: { workspaceId: 'workspace-a' },
    });
    await workspaceIntelligenceAPI.prepareEnable('workspace-a');
    expect(invoke).toHaveBeenLastCalledWith('workspace_intelligence_prepare_enable', {
      request: { workspaceId: 'workspace-a' },
    });
    await workspaceIntelligenceAPI.cancelEnable('workspace-a');
    expect(invoke).toHaveBeenLastCalledWith('workspace_intelligence_cancel_enable', {
      request: { workspaceId: 'workspace-a' },
    });
  });

  it('confirms the decision it previewed without rewriting it', async () => {
    await workspaceIntelligenceAPI.confirmEnable('workspace-a', decision);
    expect(invoke).toHaveBeenCalledExactlyOnceWith('workspace_intelligence_confirm_enable', {
      request: { workspaceId: 'workspace-a', decision },
    });
  });

  it('switches off under the generation the caller read', async () => {
    await workspaceIntelligenceAPI.disable('workspace-a', 7);
    expect(invoke).toHaveBeenCalledExactlyOnceWith('workspace_intelligence_disable', {
      request: { workspaceId: 'workspace-a', expectedGeneration: 7 },
    });
  });

  it('lists one workspace entries as a workspace-scoped request', async () => {
    await workspaceIntelligenceAPI.listEntries('workspace-a');
    expect(invoke).toHaveBeenCalledExactlyOnceWith('workspace_intelligence_list_entries', {
      request: { workspaceId: 'workspace-a' },
    });
  });

  it('deletes one entry under the exact revision the caller read', async () => {
    await workspaceIntelligenceAPI.deleteEntry('workspace-a', 'entry-1', 3);
    expect(invoke).toHaveBeenCalledExactlyOnceWith('workspace_intelligence_delete_entry', {
      request: { workspaceId: 'workspace-a', entryId: 'entry-1', expectedRevision: 3 },
    });
  });

  // The rules group keeps the unprefixed command names it landed under, so a rename of the
  // surface wrapper must never rename the wire boundary with it. Both passes run a governance
  // model inside the host for as long as that model needs and cannot be cancelled from here, so
  // each one carries a deadline of its own instead of the client default that stopped waiting
  // while the host was still working.
  it('runs one scan and one rescan as workspace-scoped requests with their own deadline', async () => {
    await workspaceIntelligenceAPI.scanRules('workspace-a');
    expect(invoke).toHaveBeenLastCalledWith('scan_rules', { request: { workspaceId: 'workspace-a' } },
      { timeout: WORKSPACE_INTELLIGENCE_PASS_TIMEOUT_MS });
    await workspaceIntelligenceAPI.rescanRules('workspace-a');
    expect(invoke).toHaveBeenLastCalledWith('rescan_rules', { request: { workspaceId: 'workspace-a' } },
      { timeout: WORKSPACE_INTELLIGENCE_PASS_TIMEOUT_MS });
  });

  // The governance model is one workspace-scoped choice: the listing asks which models the
  // host offers, the bind names exactly one model id, and the clear names no model at all.
  it('lists the selectable models, binds one model and clears the bound one', async () => {
    await workspaceIntelligenceAPI.listWorkspaceIntelligenceModels('workspace-a');
    expect(invoke).toHaveBeenLastCalledWith('list_workspace_intelligence_models', {
      request: { workspaceId: 'workspace-a' },
    });
    await workspaceIntelligenceAPI.setWorkspaceIntelligenceModel('workspace-a', 'model-1');
    expect(invoke).toHaveBeenLastCalledWith('set_workspace_intelligence_model', {
      request: { workspaceId: 'workspace-a', modelId: 'model-1' },
    });
    await workspaceIntelligenceAPI.clearWorkspaceIntelligenceModel('workspace-a');
    expect(invoke).toHaveBeenLastCalledWith('clear_workspace_intelligence_model', {
      request: { workspaceId: 'workspace-a' },
    });
    expect(invoke).toHaveBeenCalledTimes(3);
  });

  // A rule a human writes is one command with the text as typed: the host approves it on write,
  // so there is no candidate id and no decision to send.
  it('adds one rule a human typed as a workspace-scoped request', async () => {
    await workspaceIntelligenceAPI.addWorkspaceIntelligenceRule('workspace-a', 'Always run the narrow suite.');
    expect(invoke).toHaveBeenCalledExactlyOnceWith('add_workspace_intelligence_rule', {
      request: { workspaceId: 'workspace-a', text: 'Always run the narrow suite.' },
    });
  });

  it('lists one workspace candidates as a workspace-scoped request', async () => {
    await workspaceIntelligenceAPI.listRuleCandidates('workspace-a');
    expect(invoke).toHaveBeenCalledExactlyOnceWith('list_rule_candidates', {
      request: { workspaceId: 'workspace-a' },
    });
  });

  // A boolean could not say "withdraw the approval this rule already has", so the boundary
  // carries the decision value itself and never folds one decision into another.
  it('decides one candidate with the exact id and the decision value', async () => {
    for (const decision of ['approve', 'reject', 'revoke'] as const) {
      await workspaceIntelligenceAPI.decideRuleCandidate('workspace-a', 'candidate-1', decision);
      expect(invoke).toHaveBeenLastCalledWith('decide_rule_candidate', {
        request: { workspaceId: 'workspace-a', candidateId: 'candidate-1', decision },
      });
    }
    expect(invoke).toHaveBeenCalledTimes(3);
  });

  // The merge and its undo are one command each: the merge names the workspace, the rollback
  // names the merge id the answer reported, and neither sends a policy of its own. The merge is
  // the third pass that runs the governance model inside the host, so it carries the same
  // deadline of its own; the rollback is not a model pass and keeps the client default.
  it('merges one workspace candidates and rolls one merge back by its id', async () => {
    await workspaceIntelligenceAPI.mergeRuleCandidates('workspace-a');
    expect(invoke).toHaveBeenLastCalledWith('merge_rule_candidates', {
      request: { workspaceId: 'workspace-a' },
    }, { timeout: WORKSPACE_INTELLIGENCE_PASS_TIMEOUT_MS });
    await workspaceIntelligenceAPI.rollbackRuleMerge('workspace-a', 'merge-1');
    expect(invoke).toHaveBeenLastCalledWith('rollback_rule_merge', {
      request: { workspaceId: 'workspace-a', mergeId: 'merge-1' },
    });
    expect(invoke).toHaveBeenCalledTimes(2);
  });
});

describe('workspace intelligence entry deletion gate', () => {
  // The store answers the state verbatim, so the gate is exact and fails closed:
  // a destructive control appears only for the states a withdrawal may leave.
  it('offers deletion only for the three states a withdrawal may leave', () => {
    for (const state of ['active', 'pending', 'conflict']) {
      expect(isDeletableEntryState(state), state).toBe(true);
    }
    for (const state of ['withdrawn', 'superseded', 'invalidated', 'expired', 'unknown_retained', 'unknown', '']) {
      expect(isDeletableEntryState(state), state).toBe(false);
    }
    expect(isDeletableEntryState('Active')).toBe(false);
    expect(isDeletableEntryState(' active')).toBe(false);
  });
});

describe('workspace intelligence failure codes', () => {
  it('reads the serialized pair a command rejects with', () => {
    expect(workspaceIntelligenceFailure({ code: 'host_closed', detail: 'drain_timed_out' }))
      .toEqual({ code: 'host_closed', detail: 'drain_timed_out', message: null });
    expect(workspaceIntelligenceFailure({ code: 'workspace_not_found', detail: null }))
      .toEqual({ code: 'workspace_not_found', detail: null, message: null });
  });

  it('reads a pair nested in a transport wrapper or a serialized message', () => {
    const payload = { code: 'control_changed', detail: null };
    expect(workspaceIntelligenceFailure({ data: payload }))
      .toEqual({ code: 'control_changed', detail: null, message: null });
    expect(workspaceIntelligenceFailure(new Error(JSON.stringify(payload))))
      .toEqual({ code: 'control_changed', detail: null, message: null });
    expect(workspaceIntelligenceFailure({ details: { originalError: JSON.stringify(payload) } }))
      .toEqual({ code: 'control_changed', detail: null, message: null });
  });

  // ApiClient answers every rejected Desktop command with its own code and puts
  // the host's pair in `details.originalError`, so the wrapper must not win.
  it('reads the host pair ApiClient wrapped instead of its own transport code', () => {
    const failure = workspaceIntelligenceFailure({
      code: 'COMMAND_FAILED',
      message: 'drain_timed_out',
      details: { originalError: { code: 'host_closed', detail: 'drain_timed_out' } },
    });
    expect(failure).toEqual({ code: 'host_closed', detail: 'drain_timed_out', message: 'drain_timed_out' });
    expect(workspaceIntelligenceRefusalKind(failure)).toBe('host');
  });

  it('keeps a Peer refusal as transport text and recognises it as unsupported remotely', () => {
    const refusal = "command 'workspace_intelligence_get_status' is local-only and cannot run on peer";
    const failure = workspaceIntelligenceFailure({
      code: 'COMMAND_FAILED',
      message: refusal,
      details: { originalError: refusal },
    });
    expect(failure).toEqual({ code: 'COMMAND_FAILED', detail: null, message: refusal });
    expect(workspaceIntelligenceRefusalKind(failure)).toBe('unsupported_remote');

    // The adapter's own rejection carries no code at all, only its message.
    const raw = Object.assign(new Error(refusal), { name: 'PeerProductCommandError', isPeerProductError: true });
    const unenveloped = workspaceIntelligenceFailure(raw);
    expect(unenveloped).toEqual({ code: refusal, detail: null, message: refusal });
    expect(workspaceIntelligenceRefusalKind(unenveloped)).toBe('unsupported_remote');

    const cli = workspaceIntelligenceFailure({
      code: 'COMMAND_FAILED',
      message: "command 'workspace_intelligence_get_status' is not supported on CLI peer host: "
        + 'the CLI peer host has no handler for this command',
      details: { originalError: 'the CLI peer host has no handler for this command' },
    });
    expect(cli).toEqual({ code: 'COMMAND_FAILED', detail: null, message: expect.stringContaining('is not supported on CLI peer host') });
    expect(workspaceIntelligenceRefusalKind(cli)).toBe('unsupported_remote');

    expect(workspaceIntelligenceRefusalKind(workspaceIntelligenceFailure({ code: 'peer_unsupported', detail: null })))
      .toBe('unsupported_remote');
  });

  it('keeps the transport code and its message when no code travels', () => {
    expect(workspaceIntelligenceFailure(new Error("command 'workspace_intelligence_get_status' is local-only and cannot run on peer")))
      .toEqual({ code: "command 'workspace_intelligence_get_status' is local-only and cannot run on peer", detail: null,
        message: "command 'workspace_intelligence_get_status' is local-only and cannot run on peer" });
    const timeout = workspaceIntelligenceFailure({ code: 'REQUEST_TIMEOUT', message: 'Request timeout' });
    expect(timeout).toEqual({ code: 'REQUEST_TIMEOUT', detail: null, message: 'Request timeout' });
    expect(workspaceIntelligenceRefusalKind(timeout)).toBe('host');
    expect(workspaceIntelligenceFailure(undefined)).toEqual({ code: 'command_failed', detail: null, message: null });
  });
});
