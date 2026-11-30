import { api } from './ApiClient';

/**
 * Typed boundary for the nine workspace-intelligence Desktop commands.
 *
 * Every shape below mirrors one `openbitfun_core` DTO that serializes in
 * camelCase, so a surface reads exactly what the facade projected. The codes in
 * `tier`, `availability`, `controlFault`, `hostState` and `block` stay the
 * host's stable vocabulary: the known values are listed for autocomplete, the
 * `(string & {})` arm keeps the type open, and a surface localizes only the
 * values it knows instead of narrowing what a newer host may answer.
 *
 * Seven of the nine belong to the scope lifecycle and its legacy preview; the other two
 * are the human-entry pair, `workspace_intelligence_list_entries` (a read) and
 * `workspace_intelligence_delete_entry` (a withdrawal that leaves the row listed).
 * All nine are `Unsupported` / `OperatorOnly` in the Product Operation Registry, so
 * a Peer or remote host refuses every one of them and no surface may treat a remote
 * answer as local state.
 *
 * Each method performs one `api.invoke`. No method retries, caches, deduplicates
 * or decides policy: the caller owns the surface fence and the retry entry.
 */
export type WorkspaceIntelligenceTier = 'off' | 'baseline' | 'intelligent' | (string & {});
export type WorkspaceIntelligenceAvailability =
  | 'available'
  | 'model_ref_unresolved'
  | 'control_unreadable'
  | (string & {});
export type WorkspaceIntelligenceAssignmentKind = 'keep_shared' | 'assign_to' | 'defer_recall';
export type WorkspaceIntelligenceConfirmOutcome =
  | 'enabled'
  | 'enabled_partition_pending'
  | 'already_confirmed'
  | (string & {});

/** How many assignments of each kind one stored migration decision holds. */
export interface WorkspaceIntelligenceAssignmentCounts {
  keepShared: number;
  assignTo: number;
  deferRecall: number;
}

/** The stored migration decision, projected to its identity and shape. */
export interface WorkspaceIntelligenceMigrationReport {
  idempotencyKey: string;
  decidedAtUnixMs: number;
  assignmentCounts: WorkspaceIntelligenceAssignmentCounts;
}

/**
 * What this build declares for one delivery profile, as the host writes it.
 *
 * `supported` is true when this build's own composition root starts a host for the
 * profile's delivery surface. An unwired or refused profile answers `supported: false`
 * with a stable reason code (`profile_not_wired`, or the delivery admission rule's own
 * `profile_*` code) and never an empty success, so the reason is never absent there.
 */
export type WorkspaceIntelligenceProfileWiring =
  | { supported: true }
  | { supported: false; reason: string };

/** One delivery profile's declaration, as the status carries it. */
export interface WorkspaceIntelligenceProfileDeclaration {
  /** Stable profile id: `desktop`, `cli` or `server`. */
  profile: string;
  wiring: WorkspaceIntelligenceProfileWiring;
}

/**
 * Whether one exact scope currently holds a persisted cognition cursor.
 *
 * It is a state, never a value: the cursor text, the incarnation token, the cognition
 * root, the record path and the partition key never leave the core, so a surface that
 * renders this reports only that a cursor is (or is not) stored and no more.
 *
 * `absent` states only that this read observed no cursor value. It is deliberately not
 * proof of an accepted close, of a reset or a delete, of recovery after a restart, and not
 * even proof that a partition exists. `unavailable` names the store's own stable fault
 * code, never a path or an error message.
 */
export interface WorkspaceIntelligencePersistedCursor {
  /** `persisted`, `absent` or `unavailable`. */
  state: 'persisted' | 'absent' | 'unavailable' | (string & {});
  /** Stable code of why the cursor could not be read, when it could not. */
  fault: string | null;
}

/** One enhancement domain's SAVED configuration, as the host projected it. */
export interface WorkspaceIntelligenceDomainPolicy {
  /** Stable policy key: `memory`, `cron` or `collaboration`. */
  domain: 'memory' | 'cron' | 'collaboration' | (string & {});
  /**
   * Saved state: `off`, `active` or `unreadable`. `off` is a real stored state here, not
   * the fail-closed placeholder the scope's `tier` uses, and a domain this build cannot
   * interpret reads `unreadable` with its own diagnostic code.
   */
  state: 'off' | 'active' | 'unreadable' | (string & {});
  /**
   * The configured autonomy upper bound, and only while `state` is `active`. It says what
   * the stored setting permits, never that anything ran under it.
   */
  autonomy: 'recommend' | 'low_risk_auto' | 'preauthorized_auto' | (string & {}) | null;
  /** Stable policy diagnostic code, and only while `state` is `unreadable`. */
  fault: string | null;
}

/** The approval block's SAVED configuration, as the host projected it. */
export interface WorkspaceIntelligenceApprovalPolicy {
  /**
   * `off`, `recommend`, `auto_timeout` or `unreadable`. The stored `auto_timeout`
   * duration is deliberately not projected, so no countdown and no timer semantics can
   * reach a surface.
   */
  mode: 'off' | 'recommend' | 'auto_timeout' | 'unreadable' | (string & {});
  /** Stable policy diagnostic code, and only while `mode` is `unreadable`. */
  fault: string | null;
}

/**
 * The saved policy of one scope's control record, projected.
 *
 * Every field describes saved configuration, never running state: no row carries an
 * "in effect" flag, because whether a configured row is in effect today is a fact of the
 * scope's own `tier` and is derived by the surface from it. Nothing here says that an
 * agent acts, that a domain runs or that an approval happened.
 */
export interface WorkspaceIntelligenceSavedPolicy {
  /**
   * True when the record carries a policy payload at all. A record without one is the
   * legacy and closed shape rather than a fault: its three domains and its approval block
   * are all `off`.
   */
  present: boolean;
  /** The three domains, always in the stable memory/cron/collaboration order. */
  domains: WorkspaceIntelligenceDomainPolicy[];
  /** The approval block of the same record. */
  approval: WorkspaceIntelligenceApprovalPolicy;
}

/** One workspace's projection: the tier and the availability are two columns. */
export interface WorkspaceIntelligenceScopeStatus {
  workspaceId: string;
  /**
   * Derived tier. `off` alone does not mean the workspace is switched off: with
   * `availability = control_unreadable` it is only the fail-closed placeholder,
   * so operability is read from `availability` and `controlFault`.
   */
  tier: WorkspaceIntelligenceTier;
  availability: WorkspaceIntelligenceAvailability;
  controlFault: string | null;
  degraded: boolean;
  hostState: string | null;
  block: string | null;
  /**
   * True when the host latched this scope as awaiting a new control authority: its
   * stored execution binding is unverified, malformed, unsupported or changed. The
   * latch is the host's own admission observation and only a strictly newer control
   * generation carrying a matching stored binding drops it. Display-only here: the
   * section shows the state, offers no review action, and a read rewrites or adopts
   * nothing.
   */
  bindingReviewRequired: boolean;
  migration: WorkspaceIntelligenceMigrationReport | null;
  generation: number | null;
  /**
   * Whether this exact scope currently holds a persisted cognition cursor.
   *
   * State only: the cursor value, the incarnation token, the cognition root, the record
   * path and the partition key never travel here, so no surface can render, echo or
   * reconstruct one from this field.
   *
   * Optional because a host built before this read existed sends none. A missing value
   * means "this host did not report it", which is a different statement from `absent`
   * (this read observed no cursor) and from `unavailable` (the record could not be read):
   * a surface reports the field as not reported instead of inventing a state.
   */
  cursor?: WorkspaceIntelligencePersistedCursor;
  /**
   * The saved policy of this scope's control record, when one could be projected.
   *
   * Optional for the same reason `cursor` is: a host built before this projection sends
   * no field at all, and that absence is not a policy either.
   *
   * `null` means no policy could be projected: the scope, its anchor or the catalogue was
   * refused, or the record exists but this build cannot decode it. It is deliberately NOT
   * the closed policy, so a surface must never render it as "every domain off" — an
   * unreadable record is not a switched-off workspace.
   */
  policy?: WorkspaceIntelligenceSavedPolicy | null;
}

/** One host-and-scope snapshot, as a surface renders it. */
export interface WorkspaceIntelligenceAppStatus {
  hostState: string;
  reason: string | null;
  /**
   * False when this host cannot answer for a workspace at all. `unavailability`
   * names the class (`host_not_compiled`, `host_not_installed`, `host_closed`,
   * `host_skipped`) and `reason` the decision behind it.
   */
  surfaceAvailable: boolean;
  unavailability: string | null;
  /** One row per enumerated scope, in the host's own order. */
  scopes: WorkspaceIntelligenceScopeStatus[];
  /**
   * What this build wired for the three P3 delivery profiles (`desktop`, `cli`,
   * `server`), in declaration order. It is a fact of the build, not of the running
   * host, so it travels with every status. A host built before the declaration existed
   * sends none, which is why this stays optional: a surface renders the rows it was
   * given instead of inventing a profile.
   */
  profiles?: WorkspaceIntelligenceProfileDeclaration[];
}

/** The stable fingerprint of one legacy source. */
export interface WorkspaceIntelligenceFingerprint {
  rowCount: number;
  rowsDigest: string;
  schemaShape: string;
  derivedTreeHash: string;
  notesTreeHash: string;
  dbPresent: boolean;
}

/** One legacy row attributed to the previewed workspace. */
export interface WorkspaceIntelligenceLegacyAttributedRow {
  threadId: string;
  sourceUpdatedAt: number;
  contentHash: string;
}

/** One legacy item no workspace could claim. */
export interface WorkspaceIntelligenceLegacyUnattributedRow {
  kind: string;
  key: string;
  reason: string;
}

/** One read-only preview of a workspace's legacy Memory source. */
export interface WorkspaceIntelligenceLegacyPreview {
  fingerprint: WorkspaceIntelligenceFingerprint;
  attributed: WorkspaceIntelligenceLegacyAttributedRow[];
  unattributed: WorkspaceIntelligenceLegacyUnattributedRow[];
  diagnostics: string[];
}

/** One legacy row or note the user assigned in a migration decision. */
export interface WorkspaceIntelligenceAssignment {
  kind: WorkspaceIntelligenceAssignmentKind;
  key: string;
  /** Target workspace of an `assign_to` assignment. */
  workspace: string | null;
}

/** One migration decision as an application submits it. */
export interface WorkspaceIntelligenceMigrationDecision {
  idempotencyKey: string;
  decidedAtUnixMs: number;
  source: WorkspaceIntelligenceFingerprint;
  assignments: WorkspaceIntelligenceAssignment[];
}

/** What one confirmed enable produced. */
export interface WorkspaceIntelligenceConfirmReport {
  outcome: WorkspaceIntelligenceConfirmOutcome;
  generation: number | null;
  intelligent: boolean | null;
}

/** What one OFF mutation produced. */
export interface WorkspaceIntelligenceDisableReport {
  generation: number;
  changed: boolean;
}

/** Whether the queued preparation was really revoked. */
export interface WorkspaceIntelligenceCancelEnableResponse {
  cancelled: boolean;
}

/**
 * One stored human entry of one workspace, as a surface renders it.
 *
 * Only the columns a surface needs travel: the statement, the two open codes, the
 * revision the delete compares and the observation time. A withdrawal is visible
 * through `state` and the revision bump, never through a second timestamp, because
 * the store keeps one observation time and no update time.
 */
export interface WorkspaceIntelligenceEntryReport {
  /** Stable identity of the stored record, as `deleteEntry` names it. */
  entryId: string;
  /**
   * Stored kind code. This build writes `goal`; the value stays open, so a surface
   * localizes the kinds it knows and renders every other code as its raw text.
   */
  kind: string;
  /**
   * Stored lifecycle state code, verbatim. This build writes `active` for a new
   * human entry and `withdrawn` for a deleted one; another build may store any
   * other code the cognition contract defines, so a surface localizes the codes it
   * knows, renders the rest as their raw text and offers a delete only for the
   * states a withdrawal may actually leave ({@link isDeletableEntryState}).
   */
  state: string;
  /** Stored revision, which `deleteEntry` compares exactly. */
  revision: number;
  /** The statement the user entered, stored verbatim. */
  statement: string;
  /** Observation time of the stored row, in Unix milliseconds. */
  observedAtUnixMs: number;
}

/**
 * The three stored states a withdrawal may leave (`retire_human_entry` in Core
 * refuses every other state as `already_terminal`).
 *
 * The comparison is exact and fails closed: the store answers `state` verbatim, so
 * an unknown code — or a known code this build does not spell that way — is not
 * deletable. A destructive affordance must never appear for a row the host would
 * refuse to withdraw.
 */
const DELETABLE_ENTRY_STATES = new Set(['active', 'pending', 'conflict']);

/** Whether this stored state permits the delete affordance. */
export function isDeletableEntryState(state: string): boolean {
  return DELETABLE_ENTRY_STATES.has(state);
}

/**
 * The codes `ApiClient` answers a rejected Desktop command with.
 *
 * Every one is a `createApiError` call site there (`COMMAND_FAILED` and
 * `REQUEST_TIMEOUT` in `executeTauriCommand`, `REQUEST_TIMEOUT` and
 * `HTTP_REQUEST_FAILED` in `executeHttpRequest`, `UNKNOWN_ERROR` in
 * `normalizeError`), so a node named by one of them describes the transport,
 * never the product decision behind the answer.
 */
const TRANSPORT_FAILURE_CODES = new Set([
  'COMMAND_FAILED',
  'REQUEST_TIMEOUT',
  'HTTP_REQUEST_FAILED',
  'UNKNOWN_ERROR',
]);

/**
 * The prose a Peer or remote host keeps a command with (`PeerRefusal::message`
 * in `contracts/product-domains`). These strings stay byte-stable on the wire,
 * so a surface recognises the refusal instead of inlining the host's English
 * into localized copy.
 */
const PEER_REFUSAL_TEXTS = [
  / is local-only and cannot run on peer\b/,
  / is not supported on [\w.]+ peer host\b/,
  / is unknown to this OpenBitFun [\w.]+ peer host version\b/,
];

/** `peer_unsupported`, `model_routing_v1_unsupported`, … */
const UNSUPPORTED_CODE = /(?:^|_)unsupported$/;

/**
 * The stable pair one failing command answers, plus the transport's own text.
 *
 * `code` is the value a surface branches on. `detail` is the stable code of
 * whatever decided that answer and is filled only when `code` names a class
 * (`host_closed` with `drain_timed_out`, `host_skipped` with the skip's code).
 * Neither of those two fields ever holds a path, a scope, a token or an error
 * text. `message` is that error text when the rejection carried prose (a Peer
 * host refusing before dispatch, a closed transport): it is rendered only
 * inside the technical-details disclosure, never inlined into localized copy.
 */
export interface WorkspaceIntelligenceCommandFailure {
  code: string;
  detail: string | null;
  message: string | null;
}

/** Which side refused a read: this host's own failure, or the connected device. */
export type WorkspaceIntelligenceRefusalKind = 'host' | 'unsupported_remote';

interface RejectionScan {
  /** The first node shaped like the host's answer: a code plus the always-serialized `detail` key. */
  pair: { code: string; detail: string | null } | null;
  /** The first code that is not one of the transport's own names. */
  specific: string | null;
  /** The transport code a wrapper carried, i.e. the outermost answer `ApiClient` gave. */
  transport: string | null;
  /** The first plain-prose text the rejection carried. */
  message: string | null;
}

function scanRejections(error: unknown): RejectionScan {
  const scan: RejectionScan = { pair: null, specific: null, transport: null, message: null };
  const pending: unknown[] = [error];
  const seen = new Set<object>();
  for (let inspected = 0; pending.length > 0 && inspected < 24; inspected += 1) {
    const current = pending.shift();
    if (typeof current === 'string') {
      const trimmed = current.trim();
      if (trimmed.startsWith('{')) {
        try {
          pending.push(JSON.parse(trimmed));
          continue;
        } catch {
          // Plain prose stays scan.message below.
        }
      }
      if (!scan.message && trimmed) scan.message = trimmed;
      continue;
    }
    if (!current || typeof current !== 'object' || seen.has(current)) continue;
    seen.add(current);
    const record = current as Record<string, unknown>;
    if (typeof record.code === 'string' && record.code.length > 0) {
      if (!scan.pair && 'detail' in record) {
        scan.pair = {
          code: record.code,
          detail: typeof record.detail === 'string' ? record.detail : null,
        };
      }
      if (!scan.specific && !TRANSPORT_FAILURE_CODES.has(record.code)) scan.specific = record.code;
      if (!scan.transport && TRANSPORT_FAILURE_CODES.has(record.code)) scan.transport = record.code;
    }
    for (const next of [record.data, record.cause, record.error, record.details, record.originalError, record.message]) {
      if (next !== undefined && next !== null) pending.push(next);
    }
  }
  return scan;
}

function transportText(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === 'string') return error;
  if (error && typeof error === 'object' && typeof (error as { message?: unknown }).message === 'string') {
    return (error as { message: string }).message;
  }
  return '';
}

/**
 * Read the stable `{ code, detail }` pair a failing command rejects with.
 *
 * A Desktop command serializes that pair as its error value (`detail` is always
 * written, null when the code is already the most specific one), so it arrives
 * either as the rejection itself, inside `data`/`details`, or as JSON nested in
 * a transport `message`/`error`. `ApiClient` wraps every rejected command as a
 * `COMMAND_FAILED` (or `REQUEST_TIMEOUT`) error with the original rejection in
 * `details.originalError`, so a transport code is returned only when no more
 * specific code travels at all — a Peer host that refuses the command before
 * dispatch keeps its own message as `message` next to the transport code.
 *
 * This deliberately does not reuse `createTauriCommandError`, which keeps only
 * the message and would drop the code these commands answer with.
 */
export function workspaceIntelligenceFailure(error: unknown): WorkspaceIntelligenceCommandFailure {
  const scan = scanRejections(error);
  if (scan.pair) return { code: scan.pair.code, detail: scan.pair.detail, message: scan.message };
  if (scan.specific) return { code: scan.specific, detail: null, message: scan.message };
  const fallback = scan.transport ?? transportText(error);
  return { code: fallback.trim() || 'command_failed', detail: null, message: scan.message };
}

/**
 * Whether a failure came from the connected device refusing the command, or
 * from this host failing to answer it. Only the first case answers the
 * localized unsupported copy: the refusing host's own English text stays in
 * `failure.message` for the technical-details disclosure.
 */
export function workspaceIntelligenceRefusalKind(
  failure: WorkspaceIntelligenceCommandFailure,
): WorkspaceIntelligenceRefusalKind {
  const code = failure.code.trim().toLowerCase();
  if (UNSUPPORTED_CODE.test(code)) return 'unsupported_remote';
  const text = [failure.code, failure.detail, failure.message].filter(Boolean).join('\n');
  return PEER_REFUSAL_TEXTS.some(pattern => pattern.test(text)) ? 'unsupported_remote' : 'host';
}

export class WorkspaceIntelligenceAPI {
  getStatus(): Promise<WorkspaceIntelligenceAppStatus> {
    return api.invoke<WorkspaceIntelligenceAppStatus>('workspace_intelligence_get_status', {});
  }

  getScopeStatus(workspaceId: string): Promise<WorkspaceIntelligenceScopeStatus> {
    return api.invoke<WorkspaceIntelligenceScopeStatus>('workspace_intelligence_get_scope_status', {
      request: { workspaceId },
    });
  }

  previewLegacy(workspaceId: string): Promise<WorkspaceIntelligenceLegacyPreview> {
    return api.invoke<WorkspaceIntelligenceLegacyPreview>('workspace_intelligence_preview_legacy', {
      request: { workspaceId },
    });
  }

  prepareEnable(workspaceId: string): Promise<void> {
    return api.invoke<void>('workspace_intelligence_prepare_enable', { request: { workspaceId } });
  }

  cancelEnable(workspaceId: string): Promise<WorkspaceIntelligenceCancelEnableResponse> {
    return api.invoke<WorkspaceIntelligenceCancelEnableResponse>('workspace_intelligence_cancel_enable', {
      request: { workspaceId },
    });
  }

  confirmEnable(
    workspaceId: string,
    decision: WorkspaceIntelligenceMigrationDecision,
  ): Promise<WorkspaceIntelligenceConfirmReport> {
    return api.invoke<WorkspaceIntelligenceConfirmReport>('workspace_intelligence_confirm_enable', {
      request: { workspaceId, decision },
    });
  }

  disable(workspaceId: string, expectedGeneration: number): Promise<WorkspaceIntelligenceDisableReport> {
    return api.invoke<WorkspaceIntelligenceDisableReport>('workspace_intelligence_disable', {
      request: { workspaceId, expectedGeneration },
    });
  }

  /**
   * Lists the human entries of one workspace, withdrawn ones included.
   *
   * A workspace with no anchor or no partition answers an empty array rather than an
   * error, so an empty list means "nothing stored", never "the read failed".
   */
  listEntries(workspaceId: string): Promise<WorkspaceIntelligenceEntryReport[]> {
    return api.invoke<WorkspaceIntelligenceEntryReport[]>('workspace_intelligence_list_entries', {
      request: { workspaceId },
    });
  }

  /**
   * Withdraws one human entry under the revision the caller read.
   *
   * The command answers void, not the withdrawn row: the host stores `withdrawn`, the
   * revision the caller handed back plus one and the stable reason `user_deleted`,
   * and keeps the statement and observation time untouched. A caller that must render
   * the withdrawn row therefore projects that transition itself or lists again; a
   * stored revision that moved answers `revision_conflict` and writes nothing, and a
   * state a withdrawal cannot leave answers `already_terminal`.
   */
  deleteEntry(workspaceId: string, entryId: string, expectedRevision: number): Promise<void> {
    return api.invoke<void>('workspace_intelligence_delete_entry', {
      request: { workspaceId, entryId, expectedRevision },
    });
  }
}

export const workspaceIntelligenceAPI = new WorkspaceIntelligenceAPI();
