# Project resources

Open **Project resources** from the `Settings2` action beside a project's More menu.
**Open directory** is available inside the More menu. The page uses the Home
content frame and design-system cards, buttons, typography and colors. It contains
project defaults, directory management, workspace-targeted schedules,
inline project permissions, workspace intelligence state, and project agents and
skills, in that order. It does not claim that a
discovered capability was loaded by a specific conversation. The page does not list
project instruction documents or read the project root for them.

Click the large project icon in the header to open the shared icon editor. The
header displays the saved color or image and updates together with the project
list. Editing targets the browsed project, including Peer hosts; switching device
or leaving the tab closes the draft. Older hosts show the editor's unsupported state.

Below the project name, a Home-style statistics strip shows distinct changed Git
paths, the project's saved, unarchived top-level conversation count, workspace-owned
tasks, project Agents and project Skills. Personal and built-in capabilities are
excluded using the same scope as the section lists. Loading and failed counts show
an unavailable value; incomplete skill discovery remains marked. Environment,
connection and filesystem paths are not shown in the statistics, and the page no
longer reads connection profiles solely for that summary. Task, Agent and Skill
counts are keyboard-accessible shortcuts that scroll to and focus their sections;
scrolling respects reduced-motion preferences.

Default settings precede the statistics as three centered pill selectors
for the primary model, fast model and default mode, without enclosing cards.
Each pill is transparent, shows its border on hover, and combines a field name, a localized
colon and the selected value in one clickable trigger. The mode list matches
the entire pill width. Model lists can widen to fit their options and keep
provider descriptions on one line. Adjacent settings are separated
by `space.8`; labels and values use the selector's compact spacing.
Closed pills omit the arrow and use symmetric system padding. Labels and values
use their natural combined width for visual centering;
expanded pointer targets stay outside that layout and do not widen the popup.
The section has no visible heading, and fields wrap on small viewports.
Each selection saves immediately and can inherit
the host's global setting. Enabled text-chat models and the project's available
modes come from the owning host. Defaults are keyed by project workspace ID in
`app.project_defaults`; linked worktrees inherit their project. The default mode
and primary model seed new Web UI conversations; explicit choices take precedence.
Runtime primary/fast selectors use the project's model overrides, including
delegated sessions, without rewriting global defaults or concrete model choices.
An unavailable saved model remains visible for repair. Failed reads and writes
show retryable errors; device switches discard stale results. Hosts without the
configuration field show disabled controls with an upgrade explanation. This
page does not add Remote Control or Detached Dispatch configuration commands.

The page does not scan the project for a file count. Git counts include staged,
unstaged, untracked and conflicting paths without double
counting partially staged files; the metric does not display a branch name.
Conversation counts use the host catalog total from a one-row page request,
including discovered external sources, rather than the currently loaded sidebar rows.
Pending discovery or source diagnostics mark the count as incomplete. Statistics
refresh on activation, after resource edits and on retry; this page has no header
refresh button and adds no background polling.
Missing, failed and non-repository states remain distinct from zero.

Each tab is addressed by `(device surface, workspace ID)`. Browsing never changes
the active workspace or creates a session. Closed projects and other devices show
an unavailable state without an active-workspace fallback. This page has no
new-conversation action. Files carry the owning workspace
and connection into the workbench. Directory management uses the Home device strip's
horizontal cards, icon/name/path hierarchy and status pills. The primary directory
leads, followed by related directories; overflowing cards have scroll controls.
Each directory card opens its directory in the left file tree. The header's Manage action reuses
the existing directory dialog, with an External Import-style list of directory paths,
descriptions and row actions. Related rows expand inline for editing; external references
remain read-only, and changes are only persisted on Save. Project guides are not listed in this section.
The dialog uses the design system's 800px width and 640px panel height, clamped to
the viewport; its body scrolls while its header and footer stay in place.
When only the primary directory exists, Add directory appears beside the card in the
Home device sign-in button style. Once related directories exist, Add directory moves
to the section header, using the Home icon/text action style.
Both entries open a separate medium-size dialog with a path picker and optional
description. A direct addition saves immediately; the manager's Add action opens the
same dialog and stages a new row for its existing Save action. Cancel leaves the list
unchanged. Native/Peer and SSH pickers retain the project host, and late selections
or save results cannot affect another device or a closed dialog.
Related cards expose a circular glass remove action
on hover or keyboard focus (always available on touch). Removal requires confirmation
and only unlinks the directory from the project; disk files and the primary directory
are retained. Device/project changes invalidate pending confirmations, and a failed save
keeps the directory visible for retry.
Every directory card also exposes a circular glass action to open that directory
in the system file manager. This action is available for this computer's desktop
projects, passes the owning workspace ID, and does not change the active project.
SSH workspaces, Peer surfaces and browser clients show a disabled action with an
explanation. In-flight results are fenced to the original device and project.
Tool and command permissions appear after scheduled tasks. Their Home-style
split card counts saved permission entries on the left and combines remembered grants
and static rules in a single-line list on the right, with effects visible and sources available on hover and in the full list.
The count describes stored entries, not effective access after rule precedence.
Click the count or a list entry to open the full list. The section's Add permission
action opens a separate medium-size form. Adding from the page saves the completed
rule directly; adding from the list stages it for the existing Save action. Cancel
never inserts a blank row, and failures preserve the form for retry. Grants can be revoked, and static rules can be
edited, reordered, discarded and explicitly saved through the existing APIs. Closing
the list or reactivating the tab preserves drafts; changing project or device isolates
them. Unavailable hosts show retryable errors.

Workspace intelligence follows the permission section. One host
status read selects the browsed workspace's row, and a workspace the host did not
enumerate is read through its single-workspace projection instead. The card keeps
the tier and the availability in two columns, so "off" is never confused with "not
usable yet"; it adds a degraded marker, the stable control-fault code, the stored
migration counts in the shared number format, and a binding-review state that this
page only displays. Below those columns it also states, read-only, whether this exact
workspace holds a persisted cognition cursor — the state only, never the cursor value, a
token, a path or a partition key — and the saved enhancement domains with their autonomy
plus the saved approval mode, explicitly labelled as saved configuration rather than
anything that runs. An `auto_timeout` approval renders the saved mode with one line
saying this version executes no automatic approval, and no countdown or duration appears
because the payload carries none. A saved domain row shows only the stored state, so an
`off` tier that still stores an active domain says the saved configuration is not in
effect, while an unreadable policy record states that nothing could be projected instead
of reading as "everything off". Both facts are absent from a host built before them,
which reports neither rather than a value this page invents. A host that reports no
intelligence surface renders no section at all, because a missing capability is not an
error. A refused or failed read — a
Peer host that keeps this command, a closing host — shows the refusing reason in
place of this computer's state, with retry, and never falls back to another
workspace. A command the connected device keeps shows the localized unsupported
copy; a host-side failure shows the localized unavailable copy with its stable
code. The transport's own refusal text is never inlined into either copy. The
section refreshes when the tab becomes active, adds no polling, drops a late read
after a device or connection switch, and reuses the page's loading copy. The host
state, the scope state and blocked stage, the raw tier and availability codes with
the control-fault code, the generation, and that raw refusal message stay inside a
native technical-details disclosure with no actionable control; the control-fault
code is also visible beside the availability column, and the section renders no
workspace identifier. The state card itself carries no enable, disable or migration
control; the one switch action the tier asks for lives in the section header
(described below). The page offers no model-reference or AI placeholder entry.

The technical disclosure also declares the delivery profiles this build wires. One
row names each of the three P3 profiles — desktop, the CLI and the loopback app
server — with the wiring this build really has: all three are supported under the
embedded deployment this build runs, because each of those composition roots starts
the host, while a profile this build did not wire would carry its stable reason code
instead of a supported row. The declaration is a fact of the build, not an
observation of the running host, so a host that failed to bootstrap or is stopping
still declares what it was built for. The binding-review state is a real projection
as well: it follows the host latch of a scope awaiting a new control authority
because its stored execution binding is unverified, malformed, unsupported or
changed, and this page only displays it — no review action, and a read neither
rewrites nor adopts the record.

The state card also lists the workspace's human entries; withdrawing one is the only
mutation the entry list performs. The block reads the host's entry projection once per
activation and renders one row per entry: the stored statement leads, the kind and
the state follow as the localized labels this build knows, and the observation time
uses the shared i18n date helper. Only human-authority rows travel, so a derived
record is neither listed nor deletable. A workspace with no anchor or no partition
answers an empty list, which shows one muted empty line and keeps the block itself
visible. Every code is rendered verbatim: a state or kind this build does not know
stays its raw text, and no code blanks a row or fails the block. Delete is a
withdrawal, so the row keeps its place and is listed as withdrawn afterwards; the
command answers void, and the block applies exactly the transition the host stores —
the same statement and time, the withdrawn state, and the revision it handed back
plus one. Only the three states a withdrawal may leave (`active`, `pending`,
`conflict`) carry the delete action; `withdrawn`, `superseded` and every unknown
code render without one. Deleting confirms first through the same anchored confirm
dialog that directory removal uses, and a dismissed confirmation writes nothing. A
withdrawal whose stored revision or partition cursor moved while the user was
reading lists again and says once that the entry changed, instead of retrying a
write the user has not seen the state of. A refusal that names that one row
(`already_terminal`, `not_found`, `not_human_entry`, `partition_unavailable`) is not a
failure of the list: every row stays as it was and only the refused row carries an
inline alert with its localized reason, its own delete still available for a retry,
and the raw code with the transport text inside that row's own technical-details
disclosure. Any other refusal — a closed workspace, a host scope code, a transport
code, a Peer refusal — leaves no row the block can vouch for, so the block shows the
localized reason with retry and keeps the raw refusal text inside the
technical-details disclosure. An inline line goes away when the user retries that
row's delete, when the list is read again, and on remount. Both entry commands are
registered local-only, so a host with no intelligence surface and any Peer surface
list no entries and offer no delete, and the block never falls back to this
computer's entries.

A local workspace whose switch is off adds one Enable action to the section header. The
action is the page's only write entry point for the switch: it is hidden when the tier is
not off and on every Peer surface, because all the commands behind it are registered
local-only, and it is disabled with its localized reason when the row cannot be enabled
(an availability other than `available`, or a control fault). Enabling opens a modal
dialog that owns the whole host conversation. The dialog reads the legacy memory source
once, shows a spinner while it does, and fences that read with the same generation
counter, surface scope and mounted flag the card uses, so a device or workspace switch
paints nothing. A source with nothing to migrate is confirmed through the shared anchored
confirm dialog the directory and entry removals already use, and the decision it sends
carries no assignment. A source with unattributed items is confirmed inside the dialog:
the attributed rows are summarized with the shared number format, and every unattributed
item shows its key, its legacy layer and its stable reason above one choice group.
`Keep shared` and `Defer recall` are the two decisions this version takes, nothing is
preselected, and `Assign to a workspace` renders disabled with a note that a later
version provides it, because this page has no target-workspace picker. The confirm
action stays disabled until every unattributed item has a choice, then sends one
assignment per item in the preview's own order. The host prepares the scope before it
confirms and no pass expires that preparation, so any close releases it best-effort
unless the confirmation already succeeded: the close button, Escape, the overlay, and the
unmount a tab deactivation or a project switch performs. An in-flight confirmation
disables the close control and ignores Escape. A refused confirmation keeps the dialog
open with the localized reason, Retry and Cancel; the transport's own refusal text stays
inside a technical-details disclosure, and a switched device or closed workspace discards
the answer. A host that answers `already_enabled` is accepted instead of failed: the
record already reads on, which is what the dialog asked for, so the page receives an
already-confirmed report and re-reads the state rather than offering a retry that could
only fail the same way. A moved legacy source answers `source_changed`, which nothing can
carry over: the dialog says so, reads the preview again and clears every choice. A
confirmed enable closes the dialog, hands the host's report to the page, and the card
reads the state the host now holds instead of deriving a tier from the report; an
`enabled_partition_pending` outcome keeps a localized "partition is created on the next
pass" notice beside the state. Focus, Escape and focus return come from the shared Dialog
primitive: it records the element that had focus when it opened, traps Tab inside the
surface, closes on Escape through the overlay coordinator, and returns focus to that
element on close.

Every other local tier carries the matching Disable action in the same header slot, and
the two never stand together: the tier decides which one the header holds, and a Peer
surface holds neither. Disable is disabled with its localized reason when the row carries
a control fault or no readable generation, because the host compares the generation the
row read and this card never invents one. It confirms first through the same anchored
confirm dialog the enable, directory and entry flows use, and a dismissed confirmation
writes nothing. The card does not treat its own report as the new state: an accepted OFF
— including `changed = false`, where the record already read off — is reported as done and
then read back, and that read decides what the card shows. An off tier offers Enable
again. A tier the host still reports as on adds one line saying the host releases the
workspace on its next pass; it is derived from that single read, never from a timer, and
nothing polls behind it. The OFF re-read does not blank the card and does not read the
entry list again, because a switched switch does not change which entries the workspace
stores. A record that moved while the user was confirming answers `stale_generation`: the
card reads the state again and says once that it changed instead of re-sending a write the
user has not seen. A host that is stopping or already closed (`stopping`, the host's own
answer to a write mid-drain; `host_closed`, `host_skipped`, the desktop command's answers
once no host is held; `host_draining` only appears in the status projection and is treated
the same) is not a workspace failure — nothing was written, one line
says the host is stopping, and the next successful status read is what clears it, since
that same read hides the section once the drain reaches it. Every other refusal keeps the
section's failure rendering with its localized reason, retry, and the transport text
inside the technical-details disclosure.

Scheduled tasks follow directories and use the same split layout, with total and
enabled/paused counts. Their summary and full list both target workspace-owned jobs.
The task preview reserves the same three-row minimum height in empty, loading,
failed and populated states, so adding the first task or removing the last one
does not resize the card.
The left summary content is vertically centered in both task and permission cards.
Add task opens a separate fixed-size creation dialog, including when launched from
the task manager. The page entry does not open or load the manager behind it.
Manage tasks, beside Add task with the Home action divider, opens the full list. Both task and
permission dialogs use fixed desktop dimensions, clamp to the viewport, and scroll
their External Import-style lists inside the dialog. Empty preview panes show only
a centered Add action, without a title, explanatory copy or View all button.
While that empty-state action is visible, the section header omits its duplicate
Add action. Loading and failed states keep their existing header action. Manage tasks
remains available in the task header, including the empty state.
Directory, permission and task lists share the External Import grid-row geometry:
one rounded outer frame, single separators between rows, shared column gaps and
row padding. Expanded editors span every column inside that frame; table, row and
cell roles retain their accessible structure.

Tasks, permissions, Agents and Skills share single-line resource rows. Row hit areas
and hover backgrounds extend into the surrounding padding without changing content
alignment or row gaps. Available height and the measured row size determine the
visible count; overflow reserves an ellipsis row that opens the complete list.
Agent and Skill lists also reserve a final Add item, including while overflowing.
Their complete lists retain project-scoped detail and creation entry points.

Agents and Skills occupy two separate rounded cards. Empty cards show only their
centered Create/Add action; unsupported actions remain disabled with a focusable
explanation tooltip. Agent and Skill creation receive an explicit project owner and
default to project scope. Project Agent creation starts with a subagent, since
ordinary Agent modes are user-scoped in the existing product contract.

Section headings lead directly into content, without introductory subtitles. Header
actions use the same small icon/text buttons, muted idle color and hover border as Home.

Agent and Skill cards show project-owned resources only; this page has no
source-switching control. The sidebar shows related-directory counts as a standard
neutral pill with a link icon and formatted number, spaced from the project name
using the shared spacing scale.

Remote workspace file reads use the project connection. SSH Agent creation and
non-local Skill installation are explicitly unavailable. Peer reads and supported
actions use existing transport APIs; host errors remain visible and retryable,
including older hosts that lack a capability. No Remote Control wire or Detached
Dispatch behavior is added; running jobs retain their existing owners and continue
independently of the page. Dialogs use the existing shared orchestration.

## Verification

```bash
pnpm --dir src/web-ui run test:run src/app/scenes/project-resources src/infrastructure/api/service-api/WorkspaceIntelligenceAPI.test.ts src/app/components/NavPanel/sections/workspaces/WorkspaceProjectPermissionsPanel.test.tsx src/app/components/scheduled-jobs/ScheduledJobsView.table.test.tsx src/app/components/scheduled-jobs/scheduledJobDraft.test.ts
pnpm run check:web
pnpm run i18n:audit
```

The fixtures exercise explicit project ownership, simulated SSH and Peer scoping,
old/unsupported host errors, refused intelligence reads, stale response isolation,
workspace intelligence command payloads, the entry list and its per-entry and block-level
refusal rendering, the enable dialog's preview, decisions and refusals, and the OFF
action with its confirmation, its generation fence, its re-read and its notices. They do
not establish live remote-workspace, Remote Control, Peer Device or Detached Dispatch
behavior, or native visual fidelity. Browser control is not required for verification.
