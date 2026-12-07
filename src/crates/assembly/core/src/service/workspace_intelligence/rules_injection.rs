//! Wiring the rules projection into one turn's system prompt: the per-Session memory of what a
//! Session has already been shown, and the one read that decides what this turn appends.
//!
//! # Where the text goes
//!
//! A turn's system prompt is the template-built core plus a rules tail. The core is what the prompt
//! cache stores and answers (`SessionManager::cached_system_prompt` / `remember_system_prompt`),
//! so the tail is composed **after** that lookup and is never written into the cache. The cached
//! value therefore keeps being exactly the template core, and a restarted process re-renders the
//! section at the front instead of reusing a tail nobody could keep in step with the effective set.
//! The prompt cache identity stays what it was: it keys the thing that must not change between
//! turns, and the rules tail is appended after it, never inside it.
//!
//! # Online turns only append
//!
//! A system prompt is rebuilt from its core on every turn, so the text a turn injects is the
//! **whole** projection its Session has been shown, placed after the core: the earlier rules keep
//! reaching the model, and because the projection only grows by appending, the prefix stays
//! byte-identical for a model's prompt cache. [`DeliveredRules`] remembers, per Session and in
//! memory only, that projection and the statements it carries as live. What a turn *adds* is
//! [`append_only_tail`], and a rule that left the effective set is expressed as one appended
//! invalidation directive naming it, so the delivered text is never rewritten. A rule is never
//! appended twice: an id this Session already delivered is skipped, and an id whose invalidation
//! was already appended leaves the remembered live set, so it is neither invalidated again nor
//! silently revived.
//!
//! # Compaction discards the projection
//!
//! A compaction summary is not a projection. [`DeliveredRules::note_compaction`] records that the
//! next assembly must rebuild, and that assembly answers [`rebuild_after_compaction`]: the whole
//! currently effective set at the front, with the earlier text and its tails discarded. A rule
//! retired before the compaction therefore cannot come back through the summary, and nothing is
//! appended twice.
//!
//! # Cost, and what this module never does
//!
//! One assembly performs at most one effective-set read, and a scope whose switch is off performs
//! none: the tier is observed first and answers the refusal before the store is opened. The switch
//! is the whole admission - a `Baseline` workspace (on, no workspace model) injects the rules that
//! are in force, because injecting them is not learning and needs no model, and only `Off` answers
//! [`RULES_SCOPE_OFF_CODE`]. The memory is bounded to [`MAX_TRACKED_SESSIONS`] Sessions and evicts
//! the least recently used one; it is a process fact, not a store, and it writes nothing.
//!
//! This module writes no file, creates no directory, starts no scan, approves no candidate, calls
//! no model, resolves no model reference and reads no clock. It never writes a repository file and
//! never names `AGENTS.md`.

use std::sync::{Mutex, MutexGuard, OnceLock};

use openbitfun_services_core::workspace_intelligence_rules_candidate_store::read_effective_set;

use super::mode::{CapabilityDelivery, WorkspaceIntelligenceTier, WorkspaceModelResolution};
use super::rules_projection::{
    append_only_tail, project_current, rebuild_after_compaction, ProjectedRulesSection,
};
use super::scoped_read_io::{resolve_scope_handle, ScopedTierRefusal};
use crate::infrastructure::PathManager;

/// The number of Sessions whose delivered projection this process remembers.
///
/// The memory only decides what a *next* turn appends, so forgetting one Session costs one full
/// section at the front of its next prompt and nothing else: the bound is a cost ceiling, never a
/// correctness one.
pub(crate) const MAX_TRACKED_SESSIONS: usize = 64;

/// What separates the template-built core system prompt from the appended rules tail.
pub(crate) const RULES_TAIL_SEPARATOR: &str = "\n\n";

/// Stable code of a scope whose tier could not be observed.
pub(crate) const RULES_SCOPE_UNOBSERVABLE_CODE: &str = "rules_scope_unobservable";

/// Stable code of a scope whose switch is off: it is injected nothing and reads no store.
///
/// Injection needs the switch, not a model. A workspace with the switch on and no workspace model
/// (the `Baseline` tier) injects the rules that are already effective, because a rule that is in
/// force is in force whether or not a model may also learn new ones.
pub(crate) const RULES_SCOPE_OFF_CODE: &str = "rules_scope_off";

/// Stable code of a candidate store this process could not read.
pub(crate) const RULES_STORE_REFUSED_CODE: &str = "rules_store_refused";

/// The rules text one assembly carries: what goes after the core, and what is new this turn.
///
/// The two are not the same answer. A system prompt is rebuilt from its core on every turn, so the
/// text a turn injects is the **whole** projection this Session has been shown, not the new part
/// alone: otherwise the earlier rules would simply stop reaching the model. The appended part is
/// reported beside it so a caller can say what this turn added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesTail {
    /// The rules text this turn's prompt carries after the core, or `None` when it carries none.
    pub text: Option<String>,
    /// What this turn appends to what the Session was already shown, when anything is new.
    pub appended: Option<String>,
    /// Stable machine-readable code of this decision, safe for a log or a test.
    pub code: &'static str,
}

impl RulesTail {
    /// A tail that injects nothing, for the stated reason.
    fn nothing(code: &'static str) -> Self {
        Self {
            text: None,
            appended: None,
            code,
        }
    }

    /// Whether this turn injects no rules text at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_none()
    }
}

/// What one Session has been shown, as far as this process remembers.
#[derive(Debug, Clone)]
enum Delivery {
    /// The section a turn already delivered, with the statements it carried live.
    Shown {
        /// The text and ids delivered so far, in the order they were delivered.
        section: ProjectedRulesSection,
        /// One entry per statement the delivered text carries as live: its id and its statement.
        statements: Vec<(String, String)>,
    },
    /// A compaction happened since the last delivery, so the next assembly rebuilds at the front.
    NeedsRebuild,
}

/// One remembered Session and its recency.
#[derive(Debug, Clone)]
struct SessionProjection {
    session_id: String,
    delivery: Delivery,
    /// Monotonic touch counter; the smallest value is the least recently used entry.
    touched: u64,
}

/// The remembered projections of one process, bounded by [`MAX_TRACKED_SESSIONS`].
#[derive(Debug)]
pub(crate) struct DeliveredRules {
    inner: Mutex<Memory>,
}

/// The interior state: the entries and the touch counter.
#[derive(Debug, Default)]
struct Memory {
    entries: Vec<SessionProjection>,
    tick: u64,
}

impl Default for DeliveredRules {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Memory::default()),
        }
    }
}

impl DeliveredRules {
    /// An empty memory. Production uses [`installed`]; a test uses its own instance.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Takes the memory, ignoring a poisoned lock: a panic in one assembly must not lose the
    /// delivered set of every other Session.
    fn lock(&self) -> MutexGuard<'_, Memory> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// How many Sessions this memory holds right now.
    #[cfg(test)]
    pub(crate) fn tracked(&self) -> usize {
        self.lock().entries.len()
    }

    /// Records that a compaction discarded this Session's context.
    ///
    /// The next assembly of this Session answers [`rebuild_after_compaction`] instead of a tail, so
    /// the front of the new context carries the currently effective set only.
    pub(crate) fn note_compaction(&self, session_id: &str) {
        let mut memory = self.lock();
        memory.tick = memory.tick.saturating_add(1);
        let touched = memory.tick;
        match memory
            .entries
            .iter_mut()
            .find(|entry| entry.session_id == session_id)
        {
            Some(entry) => {
                entry.delivery = Delivery::NeedsRebuild;
                entry.touched = touched;
            }
            None => memory.entries.push(SessionProjection {
                session_id: session_id.to_owned(),
                delivery: Delivery::NeedsRebuild,
                touched,
            }),
        }
        evict(&mut memory);
    }

    /// Composes the rules text this Session's next prompt carries after its core.
    ///
    /// `effective` is the scope's current effective set in the store's own order and `version` is
    /// metadata of the projection, never rendered. A first assembly (or the first after a
    /// compaction) answers the whole section; a later one answers that same text with only the new
    /// rules after it, plus one invalidation directive per rule that left the effective set since
    /// it was delivered. A Session with nothing effective is injected nothing at all.
    pub(crate) fn plan(
        &self,
        session_id: &str,
        effective: &[(String, String)],
        version: u64,
    ) -> RulesTail {
        let mut memory = self.lock();
        memory.tick = memory.tick.saturating_add(1);
        let touched = memory.tick;
        let remembered = memory
            .entries
            .iter()
            .find(|entry| entry.session_id == session_id)
            .map(|entry| entry.delivery.clone());

        let (tail, next) = match remembered {
            None => Self::front(effective, version, project_current),
            Some(Delivery::NeedsRebuild) => {
                Self::front(effective, version, rebuild_after_compaction)
            }
            Some(Delivery::Shown {
                section,
                statements,
            }) => Self::append(section, statements, effective, version),
        };

        match next {
            Some(delivery) => match memory
                .entries
                .iter_mut()
                .find(|entry| entry.session_id == session_id)
            {
                Some(entry) => {
                    entry.delivery = delivery;
                    entry.touched = touched;
                }
                None => memory.entries.push(SessionProjection {
                    session_id: session_id.to_owned(),
                    delivery,
                    touched,
                }),
            },
            None => memory
                .entries
                .retain(|entry| entry.session_id != session_id),
        }
        evict(&mut memory);
        tail
    }

    /// The whole effective set at the front: a first delivery, or the first after a compaction.
    fn front(
        effective: &[(String, String)],
        version: u64,
        render: fn(&[(String, String)], u64) -> super::rules_projection::ProjectedProjection,
    ) -> (RulesTail, Option<Delivery>) {
        let projection = render(effective, version);
        let code = projection.code();
        match projection.section {
            // Nothing is effective: nothing is injected, and no empty header is written.
            None => (RulesTail::nothing(code), None),
            Some(section) => {
                let text = section.text.clone();
                let statements = live_statements(&section, effective);
                (
                    RulesTail {
                        text: Some(text.clone()),
                        appended: Some(text),
                        code,
                    },
                    Some(Delivery::Shown { section, statements }),
                )
            }
        }
    }

    /// Only what is new, plus one invalidation directive per rule that is no longer effective.
    ///
    /// The answer's `text` is the whole projection this Session has been shown - the delivered text
    /// with this turn's addition after it - because the next system prompt is rebuilt from its core
    /// and must still carry every rule. `appended` is only the addition.
    fn append(
        section: ProjectedRulesSection,
        statements: Vec<(String, String)>,
        effective: &[(String, String)],
        version: u64,
    ) -> (RulesTail, Option<Delivery>) {
        let retired = retired_statements(&statements, effective);
        let tail = append_only_tail(Some(&section), effective, &retired, version);
        let code = tail.code();
        let appended = tail.text.clone();

        let delivered = format!("{}{}", section.text, appended.clone().unwrap_or_default());
        // A tail that had to omit a rule cannot carry the whole effective set: the projection is
        // saturated, and a rule that does not fit the tail - a rule a human just typed above all -
        // would be approved, listed as in force and injected nowhere. The trade-off is this turn's:
        // the rules that no longer fit the tail leave the prompt (they stay in the conversation's
        // history) so the ones that are in force can be delivered whole. That is the right priority
        // - a rule the user typed outranks one the model proposed - and it costs the prompt-cache
        // prefix once, at the point where the section was already full.
        //
        // A rebuild is only worth a turn when it would deliver something this tail could not, so the
        // question is answered by the projection itself: the text a front render would produce for
        // the effective set now, compared with the text this Session already carries. Equal means the
        // shortfall is a property of the set - nothing can be delivered, so the Session settles on
        // its text and one stable code instead of alternating `projection_overflow` and
        // `append_bound_reached` for the rest of its life. Different means the front has the room the
        // tail lacked: human rules lead there, or the set shrank (a withdrawal, or rules retired
        // since the delivery), so one rebuild delivers it.
        let rebuild = tail.omitted > 0 && {
            let front = project_current(effective, version);
            front.section.map(|front| front.text).unwrap_or_default() != delivered
        };
        let next = if rebuild {
            Some(Delivery::NeedsRebuild)
        } else {
            // The delivered text only grows, and the remembered statements follow it: an
            // invalidated rule leaves the live set (so it is invalidated once, not every turn), and
            // an appended rule joins it, so a later invalidation can name it.
            let mut ids: Vec<String> = section
                .ids
                .iter()
                .filter(|id| !tail.invalidated.contains(id))
                .cloned()
                .collect();
            ids.extend(tail.appended.iter().cloned());
            let mut live: Vec<(String, String)> = statements
                .into_iter()
                .filter(|(id, _)| !tail.invalidated.contains(id))
                .collect();
            for id in &tail.appended {
                if let Some((_, statement)) = effective.iter().find(|(live_id, _)| live_id == id) {
                    live.push((id.clone(), statement.clone()));
                }
            }
            Some(Delivery::Shown {
                section: ProjectedRulesSection {
                    version,
                    ids,
                    text: delivered.clone(),
                },
                statements: live,
            })
        };
        (
            RulesTail {
                text: Some(delivered),
                appended,
                code,
            },
            next,
        )
    }
}

/// Drops the least recently used entries until the memory fits its bound.
fn evict(memory: &mut Memory) {
    while memory.entries.len() > MAX_TRACKED_SESSIONS {
        let Some((index, _)) = memory
            .entries
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| entry.touched)
        else {
            return;
        };
        memory.entries.remove(index);
    }
}

/// The statements a section carries as live, in the order it rendered them.
///
/// A rule the section's own bound refused is not here: it was never delivered, so it can never be
/// invalidated and never suppresses a later delivery of the same id.
fn live_statements(
    section: &ProjectedRulesSection,
    effective: &[(String, String)],
) -> Vec<(String, String)> {
    section
        .ids
        .iter()
        .filter_map(|id| {
            effective
                .iter()
                .find(|(live_id, _)| live_id == id)
                .map(|(live_id, statement)| (live_id.clone(), statement.clone()))
        })
        .collect()
}

/// The statements this Session was shown that the effective set no longer carries.
///
/// Only a rule the delivered text carried is named: a rule nobody saw has nothing to invalidate,
/// and naming it would leak a rule the reader never read.
fn retired_statements(
    statements: &[(String, String)],
    effective: &[(String, String)],
) -> Vec<(String, Option<String>)> {
    statements
        .iter()
        .filter(|(id, _)| !effective.iter().any(|(live_id, _)| live_id == id))
        .map(|(id, statement)| (id.clone(), Some(statement.clone())))
        .collect()
}

/// The content digest a projection is versioned by.
///
/// The version is metadata of a delivery and is never rendered, so it only has to answer "is this
/// the same effective set as before" deterministically, without a store read, a clock or a counter
/// that a restart would reset: FNV-1a over each id and statement.
fn projection_version(effective: &[(String, String)]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (id, statement) in effective {
        for byte in id
            .as_bytes()
            .iter()
            .chain(std::iter::once(&0u8))
            .chain(statement.as_bytes())
        {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
    }
    hash
}

/// The process-wide memory the prompt assembly uses.
pub(crate) fn installed() -> &'static DeliveredRules {
    static INSTALLED: OnceLock<DeliveredRules> = OnceLock::new();
    INSTALLED.get_or_init(DeliveredRules::new)
}

/// Appends a rules tail after a core system prompt.
///
/// The core is returned byte for byte as the prefix of the answer, so the template prefix a model's
/// prompt cache depends on never changes when a tail is added, removed or replaced. An empty core
/// takes the tail alone, and no tail answers the core unchanged.
pub(crate) fn append_rules_tail(core: String, tail: Option<&str>) -> String {
    match tail {
        None => core,
        Some(tail) if tail.is_empty() => core,
        Some(tail) if core.is_empty() => tail.to_owned(),
        Some(tail) => format!("{core}{RULES_TAIL_SEPARATOR}{tail}"),
    }
}

/// Records that a compaction discarded one Session's context.
pub(crate) fn note_compaction(session_id: &str) {
    installed().note_compaction(session_id);
}

/// Reads one scope's effective set and composes what this turn appends.
///
/// The tier is observed first, and only `Off` answers nothing: a workspace whose switch is off is
/// injected nothing and reads no candidate document, so it costs one control read and no store read.
/// `Baseline` and `Intelligent` both inject - the switch is what a human turned on, and a rule that
/// is in force belongs in the prompt whether or not a workspace model also learns new ones - and
/// each costs exactly one effective-set read per assembly, with no model resolution either way.
pub(crate) async fn rules_tail(
    paths: &PathManager,
    session_id: &str,
    workspace_id: &str,
) -> RulesTail {
    let (control, scope) = match resolve_scope_handle(paths, workspace_id).await {
        Ok(resolved) => resolved,
        Err(refusal) => return RulesTail::nothing(scope_refusal_code(refusal)),
    };
    // The tier is derived from the one control read this handle takes; the model reference is
    // never resolved, because only the tier decides whether this prompt carries rules.
    let observed = match control
        .observe(&scope, CapabilityDelivery::Delivered, |_| {
            WorkspaceModelResolution::Unresolvable
        })
        .await
    {
        Ok(observed) => observed,
        Err(_) => return RulesTail::nothing(RULES_SCOPE_UNOBSERVABLE_CODE),
    };
    // Only the switch decides whether this prompt carries rules. A baseline workspace has no model
    // to learn with, but it does have rules in force - including the ones a human typed - so it
    // injects them; an off workspace has nothing in force to carry.
    if observed.mode.tier == WorkspaceIntelligenceTier::Off {
        return RulesTail::nothing(RULES_SCOPE_OFF_CODE);
    }
    let effective = match read_effective_set(
        &paths.workspace_intelligence_rules_candidates_dir(),
        &scope.as_str(),
        workspace_id,
    )
    .await
    {
        Ok(set) => set.effective,
        Err(_) => return RulesTail::nothing(RULES_STORE_REFUSED_CODE),
    };
    let rules: Vec<(String, String)> = effective
        .into_iter()
        .map(|rule| (rule.candidate_id, rule.rule_text))
        .collect();
    let version = projection_version(&rules);
    installed().plan(session_id, &rules, version)
}

/// Composes one turn's system prompt: the core, unchanged, followed by this turn's rules tail.
pub(crate) async fn system_prompt_with_rules(
    core: String,
    paths: &PathManager,
    session_id: &str,
    workspace_id: &str,
) -> (String, RulesTail) {
    let tail = rules_tail(paths, session_id, workspace_id).await;
    let prompt = append_rules_tail(core, tail.text.as_deref());
    (prompt, tail)
}

/// The stable code of a scope this host could not resolve for a tier observation.
fn scope_refusal_code(refusal: ScopedTierRefusal) -> &'static str {
    match refusal {
        ScopedTierRefusal::ControlUnavailable => RULES_SCOPE_UNOBSERVABLE_CODE,
        other => other.as_str(),
    }
}
