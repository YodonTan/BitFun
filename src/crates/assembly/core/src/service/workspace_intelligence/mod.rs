//! Workspace intelligence tier derivation, internal control assembly and the
//! app-facing host facade.
//!
//! The pure, side-effect-free parts of the workspace intelligence control
//! contract live here: `mode` derives the tier from control facts, and
//! `read_contract` projects a persisted control record without writing,
//! repairing, or reorganizing it. No storage, IO, background work, or model
//! resolution lives in them.
//!
//! The feature-free `scope` module holds the host and workspace scope value types
//! and their single injective storage encoding. The `policy` module adds the pure,
//! fail-closed policy projection and merge rules. The feature-gated `control`
//! module adds the internal control handle over the authoritative store's own
//! compare-and-swap. The feature-gated `partition` module adds the internal
//! cognition partition handle over the authoritative per-scope partition store.
//!
//! The feature-free `cursor` module is the first slice of WP1.5: it decides one step
//! per source — duplicate, incremental from the marker the partition recorded, or a
//! snapshot reconcile that carries its gap — and refuses when the source's own facts
//! are missing or contradict each other. It orders no marker, proves no ordering,
//! writes no cursor, keeps no dedup window, adds no schema or store change and has no
//! caller in this tree. The partition holds one cursor, not one per source, so the
//! module names the source of each decision while marker affinity and multi-source
//! progress stay obligations of the persistence owner this tree does not provide.
//!
//! The `workspace-intelligence-host`-gated `session_source` module is the first real
//! source of WP1.5-b: it observes one already resolved Session storage root read-only
//! and derives a deterministic snapshot marker over the sessions it can see, with an
//! explicit incomplete state or typed read error instead of partial data. It writes
//! nothing, takes no index lock, creates no directory, keeps no state and reads no
//! clock. It always declares `SnapshotOnly`, so a reconcile carries its gap; it has
//! no consumer, writes no cursor and persists nothing. Its caller passes the Session
//! root: deriving that root from a workspace, and remote or assistant support, belong
//! to a later host wiring slice.
//!
//! The `workspace-intelligence-host`-gated `cursor_record` module is the pure half of a
//! persisted cursor: it encodes one source and one marker into the stored text and
//! decodes that text back, refusing an envelope that names another source and keeping
//! anything it did not write verbatim. It performs no IO, takes no lock, reads no
//! clock, has no consumer and writes no cursor. The governed advance that stores the
//! text lives in the services layer, and binding a cursor write to a cognition content
//! update in one transaction is an obligation of the later content store that this
//! tree does not provide: that advance opens and commits its own `IMMEDIATE`
//! transaction today, so a merged write must be a new primitive rather than a nested
//! call.
//!
//! The control and cognition modules are internal and have no production caller
//! outside the host facade, plus no entry point of their own, no legacy
//! confirmation gate, UI, command, registry or capability. The gated `host`
//! facade re-exported at the end of this module is the only app-facing entry
//! point, and the composition roots that call `bootstrap` are the app surfaces
//! that select this feature deliberately: in this tree the desktop host, the CLI
//! interactive and execution modes and the loopback app server are such callers,
//! each on the surface it really is. A surface that does not select it answers
//! `NotCompiled` instead of silently reporting success, and the unconditional
//! `profiles` module declares per profile which of the three wirings this build
//! has. A real enable later must pass a separately reviewed enable gate outside
//! this tree; nothing here turns workspace intelligence on, and no product
//! feature selects `workspace-intelligence-control`.
//!
//! The `partition` module itself adds no claim, cursor consumption or policy.
//! It persists only the partition root and the
//! `partition_state` shape, it is not selected by `default`, `product-full` or
//! `agent-runtime`, and a future real narrow consumer must select
//! `workspace-intelligence-cognition` explicitly in its own manifest.
//!
//! The gated `commit` module adds the internal governed owner-commit wrapper over
//! the services fence. It recovers the cognition partition of an already-enabled
//! scope only: no bootstrap/claim, no OFF-to-ON enabling path, and no model
//! resolution. It is not selected by `default`, `product-full` or `agent-runtime`.
//!
//! The gated `claim` module wraps the services owner-claim lifecycle for an
//! already-enabled scope: one OS lease per scope, a transactional incarnation
//! marker, and read-only tenure verification. The module itself adds no first
//! enable, no `allow_off`, no device or account identity source, no pending
//! cursor, no revision/epoch, no model run, no background worker and no registry;
//! the delivery-profile admission and the execution-binding change detection
//! that drive it live in the `host` facade. It is not selected by `default`,
//! `product-full` or `agent-runtime`.
//!
//! The unconditional `host` module is the workspace intelligence host handle:
//! bootstrap over one owner-decoded persisted catalog, per-scope lease tenure, a
//! typed status snapshot and a bounded shutdown. It is unconditional so
//! that a build without the feature can answer `NotCompiled` instead of
//! failing to link or silently reporting success. Its handle, its three app-facing
//! entry points and the plain status data around them are re-exported at the end of
//! this module as the one app-facing surface of this tree; every other type here
//! stays crate-internal. The handle additionally carries two crate-internal
//! preparation entry points (`pub(super)`, no app caller, no command and no registry
//! row): the anchor step can mint or adopt this host's storage anchor, and the
//! complete preparation composes it with a scope reservation and hands back a
//! queued, revocable permit that authorizes nothing. Neither entry point ever
//! enables a scope. The `catalog_readonly` module
//! (read-only persisted registry snapshot), the `host_binding` module (execution
//! binding resolution) and the `host_standby` module (bounded fallback wake-up)
//! are gated on `workspace-intelligence-host` together with the rest of the host
//! feature.
//!
//! The unconditional `profiles` module is the pure P3 delivery-profile
//! declaration: the exhaustive admission table, the per-build wiring fact and the
//! flat camelCase row the status projection carries. It owns no host, reads
//! nothing and starts nothing, and it stays feature-free so every build can
//! declare what its own composition roots wired.
//!
//! The `scoped_read` module is the WP2.1 read decision: which tier may read a
//! workspace's own cognition content, what one entry looks like, and which typed
//! diagnostic explains an empty read. It performs no IO and adds no fallback, so an
//! empty scoped read injects nothing rather than another workspace's content. Its IO
//! half is `scoped_read_io`, gated on the host feature because it reads the persisted
//! anchor and this host's control record: it reads the workspace's own v2 partition
//! and injects the rows the pure filter calls eligible.
//!
//! The `workspace-intelligence-host`-gated `model_resolver` module answers the one
//! question the app-facing status projection asks about a configured workspace model:
//! does the reference point at a model that exists and is enabled in the model library
//! this host can read? It is pure — it takes an already loaded snapshot, or `None` — and
//! it adds no fallback: an unknown, blank-ish, disabled, deleted, ambiguous or
//! unreadable-library reference stays `Intelligent` and degraded with the reference kept
//! verbatim, and it never reads a default slot, a session model or any other selector.
//! The library itself is read by the host status projection, at most once per projection
//! call and only for a tier that binds a model, so an `Off` or `Baseline` workspace reads
//! no configuration at all.
//!
//! The feature-free `entries_contract` module is the WP2.4 human entry contract: it
//! accepts or refuses one statement, owns the stable kind/state code table and decides
//! which stored rows may be injected. The gated `entries` module is its IO half and the
//! only content writer here: it writes one human entry through the services merged
//! entries-plus-cursor transaction, answers a repeated keyed submission with the entry
//! it already stored instead of a second row, and withdraws one entry under an exact
//! revision expectation. Neither module creates a partition, upgrades a v1 record,
//! derives a scope from a path, shares a record across workspaces or reaches a model.
//!
//! The feature-free `context_assembly` module is the WP4.0b-1 contract: which context segments one
//! request carries, in which order, and under which identity key. It renders no text, places no
//! `cache_control` breakpoint, creates no store, reads no store, calls no model and performs no
//! retrieval. It plans nothing for an `Off` or `Baseline` scope and nothing for an ordinary business
//! session, and approved rules stay in their own projection with only their version facts travelling
//! with a plan.
//!
//! The feature-free `context_snapshot` module is the WP4.0b-2 shared baseline: one bounded,
//! immutable version of what every session of one owner, one workspace and one authorization view may
//! share. It carries the role catalog with the public duties and boundaries, the slow project
//! cognition baseline, the catalog of rules, Skills and knowledge, and a bounded set of session
//! summaries - never a role's detailed template, never a rule body, never session-private material
//! and never pending content. Its identity keys are the `context_assembly` contract's own.
//!
//! The feature-free `session_context` module is the WP4.0b-3 session-private half: the head one
//! session activates, the shared baseline version it continues, the tail increments an ordinary
//! change makes necessary, and the records of the knowledge it was already shown. A new session
//! continues the baseline in force, an old one keeps its version and carries increments, and a
//! compaction swaps the baseline; a revocation, a control generation that moved, another owner,
//! workspace or authorization view and a declared sensitive invalidation drop everything instead of
//! appending text. A plan delivers nothing - only a confirmed send records a delivery - so an unsent
//! item is never deduplicated. It is as pure as the two modules above and adds no second cache: it
//! holds identities, digests and keys only.
//!
//! The feature-free `governance_task` module is the WP4.0c-1 (53A) contract of the long governance
//! activations: a submit answers a stable task id together with its workspace scope and activation
//! identity, a repeat submit is idempotent, two workspaces run in parallel, a cancel is an explicit
//! command, a terminal state is written once, a waiter that disconnects cancels nothing, events replay
//! from a bounded monotonic cursor with an explicit gap, and an interrupted record is imported
//! without replaying a side effect. It has no executor, scheduler or daemon yet: it records identity,
//! state and events and starts nothing, the host keeps its own scope exclusivity, and it still has no
//! caller in this tree.
//!
//! The gated `legacy_preview` module is the read-only WP2.3 preview of the legacy
//! Memory rows and files. It attributes a row only through the row's own
//! `workspace_path`, never derives a scope from a path, never creates, repairs or
//! drops anything, and takes no migration decision: the keep/skip/defer choice
//! belongs to the confirmation slice that consumes it. It is compiled only when the
//! cognition partition owner and the memory store owner are both selected, so a
//! build without either answers nothing here rather than reading a shape it cannot
//! validate.
//!
//! The `workspace-intelligence-host`-gated `status_readout` module is the WP3.4a
//! read-only status readout: whether one exact scope holds a persisted cognition
//! cursor, and the saved-policy projection of an already-parsed control record. It
//! composes the cognition store over this host's own root, reads one record read-only
//! and creates nothing, so an absent partition stays absent; the cursor text, the
//! incarnation token, the record path and the partition key never leave it, and the
//! approval mode travels without its stored timeout.
//!
//! This tree still adds no first enable of its own accord, no `allow_off`, no pending
//! cursor, no content mutation, no model run, no Tauri command, no Product Operation
//! Registry row and no UI. It adds the app-facing facade: one typed status projection and
//! the operations a surface drives, all of which still pass the host's own re-read,
//! re-admission and compare-and-swap. The Tauri commands, the registry rows and the UI are
//! later slices, so a real first enable still has to pass the enable gate this tree does
//! not provide. Nothing here is selected by `default`, `product-full` or `agent-runtime`.
//!
//! The facade's entry operations are the one exception to "one projection, no content":
//! `list_entries` reads the human entries a workspace holds and `delete_entry` withdraws one
//! of them under the caller's revision. They reach the WP2.4 entry IO through two
//! crate-internal host entry points in `host::compiled::entries`, so they still resolve the
//! scope through the host's own catalogue and anchor, and they still perform no enable, no
//! partition creation and no derived-record write.
//!
//! The `test-support`-gated `host_fixture` module is a test-only writer, compiled
//! only when `test-support` and `workspace-intelligence-host` are selected
//! together and reached only from a `[dev-dependencies]` edge: it publishes one
//! real enabled scope through those same owners, for a test that needs that
//! persisted shape and cannot obtain it from a production entry point. Outside
//! `#[cfg(test)]` fixtures, the crate-internal preparation paths of the `host`
//! module are the only anchor mint site in this crate: they are `pub(super)`, no app
//! caller names them, and the test-support writer above stays test-only.

/// Lexical, host-native rendering of one workspace root text.
///
/// The workspace catalog and the legacy memory fences both compare a persisted
/// workspace root against a catalog root, so both sides must be rendered by one
/// rule. They are not spelled the same way on disk: a persisted
/// `WorkspaceInfo.root_path` keeps the native spelling (`D:\repo` on Windows), while
/// the catalog renders it with unified separators (`D:/repo`). Comparing those two
/// strings directly never matches on Windows, so this function is the one rule both
/// owners call instead of each keeping its own copy.
///
/// It is deliberately lexical and total:
///
/// - blank text, and text that this host's own path rules do not treat as absolute,
///   is not a usable workspace root, so it answers `None` instead of a guess;
/// - on Windows `\` and `/` name the same directory, so a backslash becomes `/`. On
///   every other platform a backslash is a legal file-name byte and is kept verbatim:
///   unifying it there would alias two distinct roots onto one comparison fact;
/// - one trailing separator is dropped (`C:/repo/` -> `C:/repo`), with three edge
///   cases preserved as they are: the filesystem root keeps exactly one separator, a
///   Windows drive root keeps exactly one (`C:` -> `C:/`), and a text made only of
///   separators is returned verbatim instead of collapsing to an empty string.
///
/// No IO, no `canonicalize`, no case folding and no whitespace trimming beyond the
/// check for "blank": two distinct stored spellings stay distinct unless the
/// platform itself treats them as the same path, and a caller that cannot map a
/// value must keep its own conservative path rather than invent one here.
//
// Feature-free on purpose, like every module above that this rule serves: its two
// consumers are the catalog owner (`workspace-intelligence-host`) and the legacy
// memory fences (`agent-runtime`), and a build with neither still compiles this rule
// rather than a private copy of it. The allowance is the same one the feature-free
// modules of this umbrella carry.
#[allow(dead_code)]
pub(crate) fn normalize_workspace_root_text(text: &str) -> Option<String> {
    if text.trim().is_empty() || !std::path::Path::new(text).is_absolute() {
        return None;
    }
    #[cfg(windows)]
    let text = text.replace('\\', "/");
    #[cfg(not(windows))]
    let text = text.to_owned();
    if text == "/" {
        // A filesystem root keeps exactly one separator; trimming it would turn an
        // absolute root into an empty string.
        return Some("/".to_owned());
    }
    let without_trailing = text.trim_end_matches('/');
    if without_trailing.is_empty() {
        // Only separators were stored: keep the stored spelling instead of collapsing
        // distinct roots onto one string.
        return Some(text);
    }
    if without_trailing.ends_with(':') {
        // A Windows drive root keeps exactly one separator.
        return Some(format!("{without_trailing}/"));
    }
    Some(without_trailing.to_owned())
}

// Crate-internal modules: reachable inside the crate. Only the facade re-exported at
// the end of this module and the `test-support`-gated `host_fixture` below are public
// API; `host` itself stays crate-private.
// Each allowance is per module: it covers the internal modules that only the
// app-facing facade consumes, and disappears with the change that gives that module
// its own caller.
#[allow(dead_code)]
pub(crate) mod scope;
#[allow(dead_code)]
pub(crate) mod mode;
#[allow(dead_code)]
pub(crate) mod policy;
#[allow(dead_code)]
pub(crate) mod read_contract;
// The one production model-reference resolver: a pure decision over an already
// loaded model library, plus the re-projection of an already observed status
// through it. Consumed only by the gated host status projection, so a build
// without the host feature resolves no reference here.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod model_resolver;
// No consumer in this tree: nothing reads a cursor yet, so the WP1.5 decision contract
// stays a feature-free internal module until the persistence slice names it.
#[allow(dead_code)]
pub(crate) mod cursor;
// WP1.6 cognition version and invalidation policy: pure decisions, no IO, no storage and
// no consumer yet. Feature-free on purpose — it is a contract, not a capability slice.
#[allow(dead_code)]
pub(crate) mod cognition;
// Unconditional: a feature-off build must be able to answer `NotCompiled`.
pub(crate) mod host;
// P3 delivery-profile declaration: the admission table, the per-build wiring fact
// and the stable row the status projection carries. Feature-free on purpose — the
// declaration is a compile-time fact of every build, so a build without the host
// feature still answers it.
pub(crate) mod profiles;
#[allow(dead_code)] // Internal to the host feature; consumed only by `host`.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod catalog_readonly;
#[allow(dead_code)] // Internal to the host feature; consumed only by `host`.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod host_binding;
#[allow(dead_code)] // Internal to the host feature; consumed only by `host`.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod host_standby;
// First real source of WP1.5-b: read-only Session snapshot observation. No consumer yet,
// and nothing here writes a cursor or the observed root.
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod session_source;
// The pure half of a persisted cursor: envelope encode/decode with source affinity.
// No consumer, no IO, no lock and no stored state of its own.
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod cursor_record;
// First real consumer of WP1.5-b: it joins one Session snapshot observation with the decoded
// cursor and answers what a pass may do. Pure decision only; the host performs the reads and
// the guarded advance.
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod cursor_consumer;
// Rules-learning input contract (shared values, bounds, rejection reasons, counters), the pure
// eligibility projection over one persisted turn and the deterministic bounded batch
// projection. No model call, no persistence, no host entry point and no consumer yet.
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod rules_contract;
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod rules_input;
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod rules_batch;
// The scan's dual-cursor seam: verify a settled position, freeze the upper bound of one batch,
// page the bounded interval in authoritative order and map the candidate owner's acceptance into
// the rule sidecar store. Pure except for that one acceptance call; no model call, no Session read
// and no host trigger, so no production caller reaches it in this build.
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod rules_cursor;
// The one generation request: the documented system prompt plus the deterministic user payload
// that carries every admitted item verbatim. Pure, no model call, no persistence and no consumer
// yet.
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod rules_request;
// Structured-output validation: it closes the provenance of every rule it returns against the
// batch that was actually sent. Pure like the input contract; no model call and no consumer yet.
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod rules_candidates;
// The explicit workspace model seam: re-resolve the workspace's own model reference at call
// time, then one attempt through one aggregate entry point. Gated on `ai-adapter-runtime` as
// well, because the client type and the client factory belong to that capability and the host
// feature deliberately does not carry it: a host-only build must not compile a model call it
// cannot make.
#[allow(dead_code)]
#[cfg(all(feature = "workspace-intelligence-host", feature = "ai-adapter-runtime"))]
pub(crate) mod rules_model;
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-control")]
pub(crate) mod control;
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-cognition")]
pub(crate) mod partition;
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-commit")]
pub(crate) mod commit;
#[allow(dead_code)]
#[cfg(feature = "workspace-intelligence-claim")]
pub(crate) mod claim;
// WP2.1 scoped read contract: the pure decision of whether a workspace may read its
// own cognition content, the narrow entry shape and the typed diagnostics. No IO, no
// storage and no clock, so it stays feature-free like `cognition` and `cursor`.
#[allow(dead_code)]
pub(crate) mod scoped_read;
// WP2.4 human entry contract: statement validation, the stable kind/state code table
// and the injection projection. Pure and feature-free like `cognition`; the code table
// is shared with `scoped_read` so the written and the parsed codes cannot drift.
#[allow(dead_code)]
pub(crate) mod entries_contract;
// WP4.0b-1 (52A) context-assembly contract: the segment order and the identity key of every segment
// one request carries, plus the pre-send re-check of the rule version a plan was planned under.
// Pure like `cognition` and `cursor` - it renders no text, places no `cache_control` breakpoint,
// creates no store, reads no store, calls no model and performs no retrieval - and feature-free on
// purpose, because it is a contract rather than a capability slice. The rule-version half already
// has its consumer: `rules_injection` re-checks a planned tail against it before every send. The
// segment half still has none - the shared baseline, the session-private increments and the
// retrieval bypass are later slices.
#[allow(dead_code)]
pub(crate) mod context_assembly;
// WP4.0b-2 (52B) shared baseline snapshot: one bounded, immutable version of what every session of
// one owner, one workspace and one authorization view may share - the role catalog with the public
// duties and boundaries, the slow project cognition baseline, the catalog of rules, Skills and
// knowledge, and a bounded set of session summaries. Pure like `context_assembly`: it renders no
// text, places no `cache_control` breakpoint, reads no store, calls no model and reaches no
// learning entry, and its identity keys are that contract's own. No consumer in this tree yet:
// activation belongs to a later slice.
#[allow(dead_code)]
pub(crate) mod context_snapshot;
// WP4.0b-3 (52C) session-private context: the head one session activates in ③, the shared baseline
// version it continues, the tail increments an ordinary change makes necessary, and the records of
// the knowledge it was already shown. Pure like `context_assembly` and `context_snapshot`: it renders
// no text, keeps no body, writes nothing, reads no store, calls no model and performs no retrieval,
// and it adds no second cache beside the shared snapshot. No consumer in this tree yet: activation
// belongs to a later slice, and the retrieval slices read its records.
#[allow(dead_code)]
pub(crate) mod session_context;
// WP4.0c-1 (53A) governance task contract: a submit answers a stable task id with the workspace
// scope and activation identity, a repeat submit answers the existing record instead of forking a
// second task, two workspaces run in parallel, a cancel is an explicit command, a terminal state is
// written once, a waiter that disconnects cancels nothing, events replay from a bounded monotonic
// cursor with an explicit gap, and an interrupted record is imported without replaying a side effect.
// Pure like `context_assembly`: no IO, no clock, no lock, no persistence and no authorization. It has
// no executor, scheduler or daemon yet - it records identity, state and events and starts nothing, and
// the host keeps its own scope exclusivity - so there is still no caller in this tree and the real
// activation wiring belongs to the later host and desktop slices.
#[allow(dead_code)]
pub(crate) mod governance_task;
// WP2.4 human entry IO: the only content writer in the tree. Gated on the commit
// primitive that owns the merged entries-plus-cursor transaction, and on
// `agent-runtime` for the Tokio runtime primitives (`tokio::task::spawn_blocking`
// needs `tokio/rt`) the blocking hand-off uses. It creates no partition, upgrades
// nothing and derives no scope from a path.
#[allow(dead_code)] // Consumed by its own tests and the scoped read end-to-end tests.
#[cfg(all(feature = "workspace-intelligence-commit", feature = "agent-runtime"))]
pub(crate) mod entries;
// WP2.4b confirmation surface: the pure half of the one confirmed initial enable
// (recorded-decision reconciliation and the legacy source verdict). It performs no
// IO, so it is tested without a host; the host owns the reservation, the promotion
// and the partition. Gated with the host owner that consumes it, and on
// `agent-runtime` for the same reason `scoped_read_io` is.
#[allow(dead_code)] // Consumed by the host confirm path and its integration test.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) mod confirm;
// WP2.1 scoped read IO: it resolves the persisted host anchor and reads this host's
// cognition partition. It needs the host slice for the anchor and the control owner,
// so it is gated on `workspace-intelligence-host`, which already implies the
// cognition feature the partition handle needs.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) mod scoped_read_io;
// P4 part 2: the durable record of an accepted human answer. The pure projection of one accepted
// submission plus the sink that keeps the owner's acceptance order, advances past the values the
// owner states void, resolves the Session's own workspace, gates on the derived tier and stores the
// records through the trusted-answer store. Gated on the host feature (the answer store and the
// anchor-to-scope resolution) and on `agent-runtime` (the answer owner's evidence type and the
// runtime task the sink hands its work to). The coordinator that owns the answer port installs it
// once; the rules pass reads the records back and proposes rule candidates from them, and no
// proposal becomes a rule without a human decision on the approval surface. The only trust the
// seam carries is the question owner's own statement that a human submitted through its form: the
// generic answer port proves nothing about who answered.
#[allow(dead_code)] // The writer persists each accepted answer from its own task; the drain half
                    // that accounts for what it wrote (`drain`, `close`, `report`,
                    // `WriteDrainReport`) is read only by this module's tests, because no host
                    // awaits the writer at shutdown yet. The install and every write path are
                    // reached.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) mod trusted_answers;
// The user-initiated rescan, in two units in one module. Unit 1 is `reset_learning_progress`: the
// two store resets, host-free, which resets the rules sidecar first and the answer store second,
// stops at the first refusal and reports the completed store plus `NotAttempted` for the other, so
// a partial result is visible instead of being reported as a rollback. Unit 2 is `rescan_rules`:
// the one entry the product command calls, which resolves this host's scope, refuses anything that
// is not the `Intelligent` tier, reads the control generation and then holds the host's exclusive
// pass across both resets, so a rescan never overlaps a running pass and never leaves the guard
// behind. A reset rewinds the read cursor only: every stored answer keeps its id, its sequence and
// its content, `next_submission_seq` keeps counting and every accepted rule candidate survives.
// Gated on the host feature because both stores are; the entry additionally needs `agent-runtime`
// for the scope resolution it goes through. The product reaches it: the desktop command
// `rescan_rules` calls this module's `rescan_rules` through the facade entry of the same name in
// `app`, which is the only caller.
#[allow(dead_code)] // Unread in a `workspace-intelligence-host` build without `agent-runtime`: the
                    // only consumer, the facade's `rescan_rules`, needs that runtime's scope
                    // resolution and is compiled out there, so every item here is unread in that
                    // combination. Every shipped host (desktop, server, CLI) selects both features.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod rescan;
// One explicit rules-generation pass: the generator port, one generation, and the two cursors.
// Gated on `agent-runtime` because it resolves the model seam, opens the answer store and takes its
// scope's exclusive registration. The product reaches it through `scan_rules_once_with_deadline`,
// which the
// facade's `scan_rules` calls and the desktop command `scan_rules` triggers; the rescan path resets
// the progress first. It is deliberately on no periodic, idle or on-open trigger - a pass runs only
// when a human asks for one - so an unwired scheduler is this term's design, not a missing wire.
#[allow(dead_code)] // Three items are unread in every build that compiles this module: the
                    // `Cancelled` and `UnusableReply` generator-error variants (no producer
                    // constructs either; a failed generation arrives as model-unresolvable,
                    // provider or timeout) and the `pending_candidates` accessor (the facade builds
                    // its list from the candidate store directly). The pass and its report are
                    // reached from the product.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) mod rules_pass;
// Semantic dedup of new proposals against the effective rules: one port, one model, one verdict per
// proposal. Gated on `agent-runtime` because its production adapter resolves the same model seam
// the pass does. The pass classifies its new proposals through it, the offline merge classifies its
// pending batch through it, and both are driven from the facade.
#[allow(dead_code)] // Unread in every build that compiles this module: the two request caps
                    // (`MAX_DEDUP_CANDIDATES`, `MAX_DEDUP_EFFECTIVE`) are declared but no request
                    // builder enforces them, and no producer constructs `DedupError::Cancelled`.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) mod rules_dedup;
// The delivery side of the same rules: the effective set rendered as an AGENTS.md-style section,
// the append-only tail an online turn adds, and the rebuild a compaction requires. Pure, no IO, no
// file write and no store read. Reached from the product through `rules_injection`: the turn
// assembly appends its tail on every turn, and both compaction commit points - the manual one and
// the automatic one - reset it so the next turn rebuilds at the front.
#[allow(dead_code)] // `ProjectedProjection::is_complete` and `AppendTail::is_empty` are read only
                    // by this module's tests, and in a `workspace-intelligence-host` build
                    // without `agent-runtime` the only consumer, `rules_injection`, is compiled
                    // out.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod rules_projection;
// The one caller of the projection: it appends a turn's rules tail after the template-built system
// prompt, remembers per Session what that Session has already been shown, and rebuilds at the front
// after a compaction. It writes no file, starts no scan and calls no model; gated like the pass
// because it reads the same scope handle and the same candidate store.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) mod rules_injection;
// The offline side of the same rules: one batch of proposals classified against the effective set,
// conflict-free rules applied through the candidate store's own merge entry and every other verdict
// left as a pending proposal. No injection, no projection, no repository write. The product reaches
// it through the facade's `merge_pending_rules` and `rollback_rule_merge`, which the desktop
// commands `merge_rule_candidates` and `rollback_rule_merge` trigger; both are user-triggered only
// and never run on a timer or from a scan pass.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) mod rules_offline_merge;
// WP2.3 legacy read-only preview: it reads one Memory database and one Memory root
// without creating, repairing or dropping anything, and it decides no migration.
// Gated on the WP1.6 cognition feature family, and on `agent-runtime` for the memory
// workspace layout helpers and the validated store shape. Its only consumer in this
// tree is its own integration test, so the non-test build allows the items it does
// not reach yet.
#[allow(dead_code)] // Internal to the WP2.3 preview; consumed only by its integration test.
#[cfg(all(feature = "workspace-intelligence-cognition", feature = "agent-runtime"))]
pub(crate) mod legacy_preview;
// WP2.3 migration decision: the durable record of what a user assigned to which
// workspace, its payload identity and its replay rule. Pure like `cognition` and
// `cursor`, so it stays feature-free; only the two items that project the legacy
// preview fingerprint carry that preview's own gate.
// The module is feature-free but its consumers are not: `app` reaches only the
// validation half unconditionally, the decode half is reached through the gated
// `control` and `host` slices and the encode/replay half only through `confirm`
// and the test targets. A feature-off build therefore reaches part of this
// module, and the allowance stays module-wide because that is the shape of the
// gap rather than a single item inside it.
#[allow(dead_code)]
pub(crate) mod migration;
// WP3.1a app-facing facade: one typed projection of the host's own facts plus the
// operations a surface drives. Unconditional like `host`, so a build without the host
// feature can still answer an unavailable status instead of failing to compile; every
// operation that needs the host is gated on its own.
pub mod app;
// WP3.4a read-only status readout: whether one exact scope holds a persisted cognition
// cursor, and the saved-policy projection of its control record. Gated on the host
// feature like its two callers, and independent of `entries` and `agent-runtime`: it
// composes the cognition store over this host's own root, reads one record read-only
// and creates nothing. The cursor text, the incarnation token, the record path and the
// partition key never leave this module.
#[cfg(feature = "workspace-intelligence-host")]
pub(crate) mod status_readout;
// Test-only, and behind both features: it publishes an enabled scope for a test
// that must have one, while the production enable gate stays outside this tree.
// Nothing a `test-support` build produces is part of a product assembly.
#[cfg(all(feature = "test-support", feature = "workspace-intelligence-host"))]
pub mod host_fixture;

// The application-facing surface of this tree. A host handle is opaque and is
// obtained only through `bootstrap` (host feature compiled) or `not_compiled`
// (host feature absent); the rest is plain status data an app renders or logs.
// Tenure, tickets, tokens, lease paths, control/cognition roots and the raw
// anchor stay crate-internal, as does every type of `host_binding`,
// `host_standby` and `catalog_readonly`. The crate-internal preparation entry
// points and the queued permit they hand back are deliberately not part of this
// re-export and have no app caller.
pub use host::{
    WorkspaceIntelligenceHost, WorkspaceIntelligenceHostBlock, WorkspaceIntelligenceHostCounts,
    WorkspaceIntelligenceHostDrain, WorkspaceIntelligenceHostReason,
    WorkspaceIntelligenceHostScopeReport, WorkspaceIntelligenceHostScopeState,
    WorkspaceIntelligenceHostShutdown, WorkspaceIntelligenceHostState,
    WorkspaceIntelligenceHostStatus, WorkspaceIntelligenceHostSurface,
    WorkspaceIntelligenceHostUnsupportedProfile, WorkspaceIntelligenceHostUnsupportedScope,
};
// The P3 delivery-profile declaration: the stable row the status projection carries,
// the stable wiring codes it answers with and the pure table a composition calls when
// it fabricates a status instead of reading a host. No host read.
pub use profiles::{
    p3_profile_declarations, WorkspaceIntelligenceProfileDeclaration,
    WorkspaceIntelligenceProfileWiring,
};
// The app-facing facade: one status projection and the operations a surface drives.
// Every payload here is a stable code, an id the surface already holds, a number or a
// content hash; scopes, paths, tokens, leases, control/cognition roots and the raw anchor
// stay crate-internal. The one exception is a listed human entry, which carries the
// statement the user entered in that workspace: the surface shows what the user wrote and
// offers the delete, and the row still carries no partition key, digest, visibility or
// authorization column.
pub use app::{
    AppRefusal, ApprovalPolicyReport, AssignmentInput, CandidateDecisionRequest,
    CandidateDecisionView, CandidateListView, CandidateView, CANDIDATE_UNKNOWN_DECISION_CODE,
    ConfirmReport, DisableReport, DomainPolicyReport, EntryReport, FingerprintDto,
    LegacyAttributedRow, LegacyPreviewReport, LegacyUnattributedRow, MigrationAssignmentCounts,
    MigrationDecisionInput, MigrationReport, OfflineMergeProposalView, OfflineMergeView,
    PersistedCursorReport, RejectionCountView, RescanReport, RescanStoreReport,
    SavedPolicyReport, ScanReport,
    WorkspaceIntelligenceApp, WorkspaceIntelligenceAppStatus, WorkspaceIntelligenceScopeStatus,
    WorkspaceModelBindingView, WorkspaceModelOptionView, WorkspaceModelSelectionReport,
    WorkspaceRuleAddView,
    MERGE_DEADLINE, MERGE_NO_PENDING_CODE,
    MODEL_LIBRARY_UNAVAILABLE_CODE, MODEL_SELECTION_BLANK_CODE, MODEL_SELECTION_BOUND_CODE,
    MODEL_SELECTION_CLEARED_CODE, MODEL_SELECTION_NOTHING_SELECTED_CODE,
    MODEL_SELECTION_UNRESOLVABLE_CODE,
    RULE_ADDED_CODE, RULE_ALREADY_ADDED_CODE, RULE_SCOPE_OFF_CODE,
};

#[cfg(test)]
mod tests {
    use super::normalize_workspace_root_text;
    use std::path::PathBuf;

    /// An absolute local root in this host's own spelling, so one assertion set can
    /// run on every platform.
    fn absolute_root(name: &str) -> String {
        let path = if cfg!(windows) {
            PathBuf::from(format!(r"C:\{name}"))
        } else {
            PathBuf::from(format!("/{name}"))
        };
        path.to_string_lossy().to_string()
    }

    fn expected_root(name: &str) -> String {
        if cfg!(windows) {
            format!("C:/{name}")
        } else {
            format!("/{name}")
        }
    }

    #[test]
    fn workspace_intelligence_root_text_normalization_drops_one_trailing_separator() {
        let root = absolute_root("repo");
        assert_eq!(
            normalize_workspace_root_text(&root),
            Some(expected_root("repo"))
        );

        // Both separator spellings of one trailing separator collapse onto the same
        // form, which is what lets a stored candidate path meet the catalog root.
        for separator in ['/', '\\'] {
            let with_trailing = format!("{root}{separator}");
            assert_eq!(
                normalize_workspace_root_text(&with_trailing),
                Some(expected_root("repo")),
                "a trailing separator must not survive normalization: {with_trailing:?}"
            );
        }

        // Repeated trailing separators collapse as well, and nothing else changes.
        assert_eq!(
            normalize_workspace_root_text(&format!("{root}///")),
            Some(expected_root("repo"))
        );
    }

    /// On Windows one directory has two separator spellings, so the renderer unifies
    /// them. This is the fact the legacy memory candidate comparison depends on.
    #[cfg(windows)]
    #[test]
    fn workspace_intelligence_root_text_normalization_unifies_windows_separators() {
        assert_eq!(
            normalize_workspace_root_text(r"C:\data\repo"),
            Some("C:/data/repo".to_owned())
        );
        assert_eq!(
            normalize_workspace_root_text("C:/data/repo"),
            Some("C:/data/repo".to_owned()),
            "the unified spelling is already the normalized one"
        );
        assert_eq!(
            normalize_workspace_root_text(r"C:\"),
            Some("C:/".to_owned()),
            "a drive root keeps exactly one separator"
        );
        assert_eq!(
            normalize_workspace_root_text("C:/"),
            Some("C:/".to_owned()),
            "the drive root is already normalized"
        );
        assert_eq!(
            normalize_workspace_root_text("C:"),
            None,
            "a bare drive prefix is drive-relative and not an absolute root, so it is refused instead of guessed"
        );
        assert_eq!(
            normalize_workspace_root_text(r"\\server\share\repo"),
            Some("//server/share/repo".to_owned()),
            "a UNC root is unified without losing its leading separators"
        );
    }

    /// On every other platform a backslash is an ordinary file-name byte, so unifying
    /// it would alias two distinct roots onto one comparison fact.
    #[cfg(not(windows))]
    #[test]
    fn workspace_intelligence_root_text_normalization_keeps_a_backslash_on_posix() {
        assert_eq!(
            normalize_workspace_root_text("/data/a\\b"),
            Some("/data/a\\b".to_owned())
        );
        assert_eq!(
            normalize_workspace_root_text("/data/a/b"),
            Some("/data/a/b".to_owned())
        );
        assert_ne!(
            normalize_workspace_root_text("/data/a\\b"),
            normalize_workspace_root_text("/data/a/b")
        );
        assert_eq!(
            normalize_workspace_root_text("/"),
            Some("/".to_owned()),
            "the filesystem root keeps exactly one separator"
        );
        assert_eq!(
            normalize_workspace_root_text("//"),
            Some("//".to_owned()),
            "a text made only of separators is returned verbatim"
        );
    }

    #[test]
    fn workspace_intelligence_root_text_normalization_refuses_blank_and_relative_text() {
        for text in ["", "   ", "\t\n", "relative/path", "./relative", "repo"] {
            assert_eq!(
                normalize_workspace_root_text(text),
                None,
                "text {text:?} is not a usable absolute workspace root"
            );
        }
    }

    #[test]
    fn workspace_intelligence_root_text_normalization_is_idempotent() {
        for text in [absolute_root("repo"), format!("{}/", absolute_root("repo"))] {
            let once = normalize_workspace_root_text(&text).expect("an absolute root normalizes");
            assert_eq!(
                normalize_workspace_root_text(&once),
                Some(once.clone()),
                "normalizing an already normalized root must not change it"
            );
        }
    }
}
