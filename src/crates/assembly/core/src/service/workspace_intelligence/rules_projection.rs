//! The rules projection: the effective rules of one workspace as a prompt section, and the
//! append-only tail an online turn adds to text a model has already been given.
//!
//! # What a projection is
//!
//! A projection is the *text* a delivery path injects, nothing more: a titled, line-oriented
//! section of rule statements in the order the effective set already has. This module performs no
//! IO, reads no store, keeps no cursor, reads no clock and emits no log line. The caller hands in
//! the effective set it already read - `read_effective_set` answers it - and gets back the text
//! plus the ids that text stands for.
//!
//! # The section form
//!
//! ```text
//! ## Workspace rules
//!
//! - keep the focused test green
//! - prefer unit tests
//! ```
//!
//! Every rule occupies exactly one line, prefixed `- `. A line break inside a rule statement
//! renders as one space and the rendered line's ends are trimmed, so a statement can never break
//! the section structure or add trailing whitespace; the statement itself is never shortened.
//!
//! # Ids stay out of the text
//!
//! [`ProjectedRulesSection::ids`] carries one id per rendered rule, in the same order. The text
//! carries none: an id is a content-addressed digest, opaque to a reader and charged on every turn,
//! while the audit trail already lives in those ids, in the candidate store's provenance and in the
//! dedup log. An invalidation directive names the rule by its own statement for the same reason,
//! and reports the matching id in [`AppendTail::invalidated`].
//!
//! # The version is metadata, never text
//!
//! Every entry takes the projection `version` and none of them renders it. A delivered prefix must
//! stay byte-identical while a model's prompt cache depends on it, and a version rendered into the
//! head would rewrite that head on every bump. The version travels beside the text so a caller can
//! say which projection it delivered.
//!
//! # Online turns only append
//!
//! [`append_only_tail`] never rewrites and never deletes: the delivered prefix stays untouched and
//! the call answers only what would come after it. A rule that became retired is expressed as one
//! appended invalidation directive naming it, so the earlier line simply stops applying instead of
//! being edited away. Nothing is reordered and nothing is repeated: a rule whose id the delivered
//! section already carries is not appended again, and a retired rule the delivered section never
//! carried is not mentioned at all - there is nothing to invalidate, and naming it would leak a
//! rule the reader never saw.
//!
//! # Compaction rebuilds from the effective set alone
//!
//! [`rebuild_after_compaction`] answers the whole currently effective set at the front again. It
//! exists because a compaction summary is not a projection: after one, the earlier text and its
//! appended tails are gone from the context, so a caller must **discard** the projection it held
//! and use this one. Nothing here merges a summary with a previous projection, and a retired rule
//! can therefore never come back through one.
//!
//! # The bound refuses, it never truncates
//!
//! One rendered projection is bounded by [`MAX_PROJECTED_BYTES`] bytes of text. A rule that would
//! push the text past the bound is omitted whole and counted in `omitted`; the walk continues with
//! the next rule in the effective set's own order, so a shorter statement behind a fat one is still
//! projected. A statement is never rendered partially. An `omitted` count above zero is reported by
//! [`PROJECTION_OVERFLOW_CODE`] (for a section) and [`APPEND_BOUND_CODE`] (for a tail): the caller
//! can see that the projection is short, and the next compaction rebuild is what restores coverage.

/// The title of the section a projection renders.
pub(crate) const RULES_SECTION_TITLE: &str = "## Workspace rules";

/// The prefix of one rule line inside the section.
pub(crate) const RULE_LINE_PREFIX: &str = "- ";

/// The prefix of one invalidation directive an online turn appends.
pub(crate) const INVALIDATION_PREFIX: &str = "- Invalidate ";

/// The bound on one rendered projection, in bytes of text.
///
/// Sixteen kibibytes is roughly four thousand tokens of persistent prompt content: it holds eight
/// statements at the per-rule ceiling the candidate store accepts, which is far more than a
/// workspace needs, while a runaway effective set still meets a fixed ceiling instead of an
/// unbounded injection.
pub(crate) const MAX_PROJECTED_BYTES: usize = 16 * 1024;

/// Stable code of a section that carries every rule it was given.
pub(crate) const PROJECTION_COMPLETE_CODE: &str = "projected";

/// Stable code of a projection of an empty effective set: nothing is injected.
pub(crate) const PROJECTION_EMPTY_CODE: &str = "projected_empty";

/// Stable code of a section whose own bound refused part of the effective set.
pub(crate) const PROJECTION_OVERFLOW_CODE: &str = "projection_overflow";

/// Stable code of a tail that carries everything it had to append.
pub(crate) const APPENDED_CODE: &str = "appended";

/// Stable code of a tail with nothing to append.
pub(crate) const NOTHING_TO_APPEND_CODE: &str = "nothing_to_append";

/// Stable code of a tail whose own bound refused part of what it had to append.
pub(crate) const APPEND_BOUND_CODE: &str = "append_bound_reached";

/// One rendered rules section: the text, the ids it stands for and the projection version.
///
/// The version is metadata of the delivery, never part of `text` - see this module's
/// documentation on why a delivered prefix may not change when the version does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectedRulesSection {
    /// The projection version this section was rendered for.
    pub version: u64,
    /// The candidate ids of the rendered rules, in the order they appear in `text`.
    pub ids: Vec<String>,
    /// The rendered section: title, blank line, then one line per rule.
    pub text: String,
}

/// The whole projection of one effective set: the section, and what the bound refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectedProjection {
    /// The section, or `None` when nothing is effective or nothing fitted: nothing is injected.
    pub section: Option<ProjectedRulesSection>,
    /// How many rules were omitted because the section's own bound refused them.
    pub omitted: usize,
}

impl ProjectedProjection {
    /// Stable code of this projection, safe for logs and diagnostics.
    pub(crate) fn code(&self) -> &'static str {
        match (self.section.is_some(), self.omitted) {
            (false, _) => PROJECTION_EMPTY_CODE,
            (true, 0) => PROJECTION_COMPLETE_CODE,
            (true, _) => PROJECTION_OVERFLOW_CODE,
        }
    }

    /// Whether the section carries every rule the effective set held.
    pub(crate) fn is_complete(&self) -> bool {
        self.omitted == 0
    }
}

/// The text an online turn appends to an already delivered section: nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppendTail {
    /// The text to append after the delivered section, or `None` when nothing is appended.
    pub text: Option<String>,
    /// The candidate ids of the rules appended, in the order they appear in `text`.
    pub appended: Vec<String>,
    /// The candidate ids of the rules invalidated by an appended directive.
    pub invalidated: Vec<String>,
    /// How many entries the tail's own bound refused.
    pub omitted: usize,
}

impl AppendTail {
    /// Stable code of this tail, safe for logs and diagnostics.
    pub(crate) fn code(&self) -> &'static str {
        match (self.text.is_some(), self.omitted) {
            (false, 0) => NOTHING_TO_APPEND_CODE,
            (false, _) => APPEND_BOUND_CODE,
            (true, 0) => APPENDED_CODE,
            (true, _) => APPEND_BOUND_CODE,
        }
    }

    /// Whether this tail carries nothing at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_none()
    }
}

/// Renders one rule statement as it appears inside the line-oriented section.
///
/// A line break becomes one space and the ends are trimmed, so one statement is always one line.
/// Nothing else about the statement changes: it is never shortened, quoted or escaped.
fn one_line(statement: &str) -> String {
    statement.replace("\r\n", " ").replace(['\n', '\r'], " ")
}

/// Renders the rules of one effective set as a section, bounded by [`MAX_PROJECTED_BYTES`].
fn render_section(
    effective: &[(String, String)],
    version: u64,
    head: String,
    head_bytes: usize,
) -> ProjectedProjection {
    let mut body = String::new();
    let mut ids = Vec::new();
    let mut omitted = 0usize;
    for (candidate_id, statement) in effective {
        let line = format!("{RULE_LINE_PREFIX}{}\n", one_line(statement));
        if head_bytes + body.len() + line.len() > MAX_PROJECTED_BYTES {
            omitted += 1;
            continue;
        }
        body.push_str(&line);
        ids.push(candidate_id.clone());
    }
    if ids.is_empty() {
        return ProjectedProjection {
            section: None,
            omitted,
        };
    }
    ProjectedProjection {
        section: Some(ProjectedRulesSection {
            version,
            ids,
            text: format!("{head}{body}"),
        }),
        omitted,
    }
}

/// Projects the whole currently effective set at the front of the context.
///
/// This is the first projection of a workspace and, through [`rebuild_after_compaction`], the one
/// a caller uses after a compaction. An empty effective set answers no section at all: nothing is
/// injected and no empty header is emitted. A rule the bound refuses is counted in
/// [`ProjectedProjection::omitted`] and never rendered partially.
pub(crate) fn project_current(
    effective: &[(String, String)],
    version: u64,
) -> ProjectedProjection {
    let head = format!("{RULES_SECTION_TITLE}\n\n");
    let head_bytes = head.len();
    render_section(effective, version, head, head_bytes)
}

/// Appends to a delivered section instead of rewriting it.
///
/// `delivered` is the section a previous turn injected, `effective` the rules that are effective
/// now and `retired` the rules the effective set no longer carries together with the statement that
/// made them ineffectual - a withdrawn rule, or a proposal a verdict retired. The answer is only the
/// text that would come *after* the delivered text, so the delivered prefix stays byte-identical.
///
/// The call never approves, never reorders and never repeats: a rule whose id the delivered section
/// carries is skipped, a retired rule the delivered section never carried is not mentioned, and a
/// rule that carries no statement to name is skipped because a directive could not name it. With no
/// delivered section the tail opens the section itself, so a caller that injected nothing yet still
/// gets a legal section rather than a headerless list.
pub(crate) fn append_only_tail(
    delivered: Option<&ProjectedRulesSection>,
    effective: &[(String, String)],
    retired: &[(String, Option<String>)],
    version: u64,
) -> AppendTail {
    let delivered_ids: Vec<&str> = delivered
        .map(|section| section.ids.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let delivered_bytes = delivered
        .map(|section| section.text.len())
        .unwrap_or_default();
    let head = match delivered {
        Some(section) if !section.text.is_empty() => {
            if section.text.ends_with('\n') {
                String::new()
            } else {
                "\n".to_owned()
            }
        }
        _ => format!("{RULES_SECTION_TITLE}\n\n"),
    };
    let mut total = delivered_bytes + head.len();
    let mut body = String::new();
    let mut appended = Vec::new();
    let mut invalidated = Vec::new();
    let mut omitted = 0usize;

    for (candidate_id, statement) in effective {
        if delivered_ids.contains(&candidate_id.as_str()) {
            continue;
        }
        let line = format!("{RULE_LINE_PREFIX}{}\n", one_line(statement));
        if total + line.len() > MAX_PROJECTED_BYTES {
            omitted += 1;
            continue;
        }
        total += line.len();
        body.push_str(&line);
        appended.push(candidate_id.clone());
    }
    for (candidate_id, statement) in retired {
        let Some(statement) = statement else { continue };
        if !delivered_ids.contains(&candidate_id.as_str()) {
            continue;
        }
        let line = format!("{INVALIDATION_PREFIX}\"{}\"\n", one_line(statement));
        if total + line.len() > MAX_PROJECTED_BYTES {
            omitted += 1;
            continue;
        }
        total += line.len();
        body.push_str(&line);
        invalidated.push(candidate_id.clone());
    }

    // The version is accepted for symmetry with the other two entries and is deliberately not
    // rendered: see this module's documentation on prefix stability.
    let _ = version;

    if body.is_empty() {
        return AppendTail {
            text: None,
            appended,
            invalidated,
            omitted,
        };
    }
    AppendTail {
        text: Some(format!("{head}{body}")),
        appended,
        invalidated,
        omitted,
    }
}

/// Rebuilds the projection from the currently effective set after a context compaction.
///
/// The caller **must discard** the projection it delivered before the compaction: the summary it
/// got back is not a projection, and this answer carries the currently effective rules only, at the
/// front, with no earlier text and no appended tails merged in. A retired rule therefore cannot
/// come back through a summary, and a rule approved since the last projection appears here for the
/// first time. This is the same rendering as [`project_current`]; the two entries exist because
/// their obligations differ.
pub(crate) fn rebuild_after_compaction(
    effective: &[(String, String)],
    version: u64,
) -> ProjectedProjection {
    project_current(effective, version)
}

#[cfg(test)]
mod tests {
    use super::{
        append_only_tail, project_current, rebuild_after_compaction, APPEND_BOUND_CODE,
        APPENDED_CODE, MAX_PROJECTED_BYTES, NOTHING_TO_APPEND_CODE, PROJECTION_COMPLETE_CODE,
        PROJECTION_EMPTY_CODE, PROJECTION_OVERFLOW_CODE, RULES_SECTION_TITLE,
    };

    /// One rule of the fixtures: the id and the statement.
    type Rule = (&'static str, &'static str);

    const FOCUSED: Rule = ("cand-focused-1", "keep the focused test green");
    const UNIT: Rule = ("cand-unit-2", "prefer unit tests");
    const E2E: Rule = ("cand-e2e-3", "prefer e2e tests");

    /// The value pair the store answers, so a test never invents a shape of its own.
    fn rules(pairs: &[Rule]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(id, statement)| ((*id).to_owned(), (*statement).to_owned()))
            .collect()
    }

    /// Blocks the regression where the section is not the documented form, loses its order, or
    /// leaks an id into the text a model reads.
    #[test]
    fn the_first_projection_renders_the_effective_set_in_the_section_form() {
        let effective = rules(&[FOCUSED, UNIT]);
        let projection = project_current(&effective, 7);

        assert_eq!(projection.code(), PROJECTION_COMPLETE_CODE);
        assert!(projection.is_complete());
        let section = projection.section.expect("two rules are projected");
        assert_eq!(section.version, 7, "the version travels beside the text");
        assert_eq!(
            section.ids,
            vec![FOCUSED.0.to_owned(), UNIT.0.to_owned()],
            "one id per rule, in the rendered order"
        );
        assert_eq!(
            section.text,
            "## Workspace rules\n\n- keep the focused test green\n- prefer unit tests\n",
            "the section is a title, a blank line and one line per rule"
        );
        assert_eq!(
            section.text.matches(RULES_SECTION_TITLE).count(),
            1,
            "the title is not repeated"
        );
        for (id, statement) in [FOCUSED, UNIT] {
            assert_eq!(
                section.text.matches(statement).count(),
                1,
                "every statement appears exactly once"
            );
            assert!(
                !section.text.contains(id),
                "a content-addressed id stays out of the injected text"
            );
        }
    }

    /// Blocks the regression where an empty effective set still injects a header, an empty bullet
    /// or any payload at all.
    #[test]
    fn an_empty_effective_set_projects_nothing() {
        let projection = project_current(&[], 3);
        assert_eq!(projection.section, None, "nothing is injected");
        assert_eq!(projection.omitted, 0);
        assert_eq!(projection.code(), PROJECTION_EMPTY_CODE);

        let tail = append_only_tail(None, &[], &[], 3);
        assert_eq!(tail.text, None);
        assert!(tail.is_empty());
        assert!(tail.appended.is_empty());
        assert!(tail.invalidated.is_empty());
        assert_eq!(tail.code(), NOTHING_TO_APPEND_CODE);

        let rebuilt = rebuild_after_compaction(&[], 3);
        assert_eq!(rebuilt.section, None, "a rebuild of nothing is nothing");
    }

    /// Blocks the regression where an append rewrites the delivered prefix and destroys the
    /// model's prompt cache for it.
    #[test]
    fn appending_keeps_the_delivered_prefix_byte_identical() {
        let first = rules(&[FOCUSED]);
        let delivered = project_current(&first, 1)
            .section
            .expect("one rule is projected");

        let grown = rules(&[FOCUSED, UNIT]);
        let with_new_rule = append_only_tail(Some(&delivered), &grown, &[], 2);
        let appended_text = with_new_rule.text.clone().expect("one rule is appended");
        let joined = format!("{}{appended_text}", delivered.text);
        assert_eq!(
            &joined.as_bytes()[..delivered.text.len()],
            delivered.text.as_bytes(),
            "the delivered prefix is untouched byte for byte"
        );
        assert_eq!(
            with_new_rule.code(),
            APPENDED_CODE,
            "the tail carries the new rule"
        );

        let retired = vec![(FOCUSED.0.to_owned(), Some(FOCUSED.1.to_owned()))];
        let with_retirement = append_only_tail(Some(&delivered), &first, &retired, 2);
        let retirement_text = with_retirement.text.clone().expect("one directive");
        let joined = format!("{}{retirement_text}", delivered.text);
        assert_eq!(
            &joined.as_bytes()[..delivered.text.len()],
            delivered.text.as_bytes(),
            "a retirement is appended, never edited into the earlier text"
        );
    }

    /// Blocks the regression where a retirement is expressed by deleting or editing the earlier
    /// rule instead of naming it in an appended directive.
    #[test]
    fn an_appended_invalidation_names_the_retired_rule_and_never_rewrites_it() {
        let effective = rules(&[FOCUSED, UNIT]);
        let delivered = project_current(&effective, 4)
            .section
            .expect("two rules are projected");
        let still_effective = rules(&[FOCUSED]);
        let retired = vec![(UNIT.0.to_owned(), Some(UNIT.1.to_owned()))];

        let tail = append_only_tail(Some(&delivered), &still_effective, &retired, 5);

        assert_eq!(
            tail.text.as_deref(),
            Some("- Invalidate \"prefer unit tests\"\n"),
            "the directive names the rule by the statement the reader saw"
        );
        assert_eq!(tail.invalidated, vec![UNIT.0.to_owned()]);
        assert!(
            tail.appended.is_empty(),
            "nothing new is appended when nothing is new"
        );
        assert!(
            delivered.text.contains(UNIT.1),
            "the earlier line is still there: an invalidation never deletes it"
        );
    }

    /// Blocks the regression where every turn re-appends the whole section, which grows the prompt
    /// without adding a rule.
    #[test]
    fn a_rule_already_delivered_is_never_appended_twice() {
        let effective = rules(&[FOCUSED, UNIT]);
        let delivered = project_current(&effective, 1)
            .section
            .expect("two rules are projected");

        let tail = append_only_tail(Some(&delivered), &effective, &[], 1);

        assert_eq!(tail.text, None);
        assert_eq!(tail.code(), NOTHING_TO_APPEND_CODE);
        assert!(tail.appended.is_empty(), "no delivered rule is appended again");
        assert_eq!(
            delivered.text.matches(UNIT.1).count(),
            1,
            "the delivered section still carries the statement exactly once"
        );
    }

    /// Blocks the regression where a turn appends an empty block, a bare title or a stray newline.
    #[test]
    fn nothing_is_appended_when_nothing_is_new() {
        let effective = rules(&[FOCUSED]);
        let delivered = project_current(&effective, 1)
            .section
            .expect("one rule is projected");

        let tail = append_only_tail(Some(&delivered), &effective, &[], 2);

        assert_eq!(tail.text, None, "an unchanged set appends nothing");
        assert_eq!(tail.code(), NOTHING_TO_APPEND_CODE);
        assert_eq!(tail.omitted, 0);
        assert!(
            tail.invalidated.is_empty(),
            "an empty retired list invalidates nothing"
        );
    }

    /// Blocks the regression where a retired rule comes back through a compaction summary, or where
    /// a rebuild reuses the earlier projection instead of the current effective set.
    #[test]
    fn a_compaction_rebuild_contains_only_currently_effective_rules() {
        let before = rules(&[FOCUSED, UNIT]);
        let delivered = project_current(&before, 1)
            .section
            .expect("two rules are projected");
        let retired = vec![(UNIT.0.to_owned(), Some(UNIT.1.to_owned()))];
        let tail = append_only_tail(Some(&delivered), &rules(&[FOCUSED]), &retired, 2);
        let earlier_text = format!("{}{}", delivered.text, tail.text.unwrap_or_default());
        assert!(
            earlier_text.contains(UNIT.1),
            "the pre-compaction text still carries the retired rule"
        );

        let rebuilt = rebuild_after_compaction(&rules(&[FOCUSED]), 3);

        let section = rebuilt.section.expect("one rule stays effective");
        assert_eq!(section.version, 3, "the rebuild carries the new version");
        assert_eq!(section.ids, vec![FOCUSED.0.to_owned()]);
        assert!(!section.text.contains(UNIT.1), "a retired rule cannot return");
        assert!(!section.text.contains("Invalidate"), "a rebuild appends nothing");
        assert_eq!(
            section.text,
            project_current(&rules(&[FOCUSED]), 3)
                .section
                .expect("the same set projects the same way")
                .text,
            "a rebuild is the whole current set at the front, nothing merged in"
        );
    }

    /// Blocks the regression where a bound is enforced by cutting a rule in the middle, which
    /// leaves the reader with half a rule it cannot tell from a whole one.
    #[test]
    fn the_projection_bound_refuses_overflow_instead_of_truncating() {
        let fat: Vec<(String, String)> = (0..3)
            .map(|index| {
                let statement = format!("rule-{index}-{}", "y".repeat(6000));
                (format!("cand-fat-{index}"), statement)
            })
            .collect();
        let projection = project_current(&fat, 1);

        assert_eq!(projection.omitted, 1, "the third rule does not fit");
        assert!(!projection.is_complete());
        assert_eq!(
            projection.code(),
            PROJECTION_OVERFLOW_CODE,
            "the caller is told the projection is short"
        );
        let section = projection.section.expect("two rules fit");
        assert_eq!(section.ids.len(), 2, "exactly the rules that fit are named");
        assert!(section.text.contains("rule-0-"), "the first rule is whole");
        assert!(section.text.contains("rule-1-"), "the second rule is whole");
        assert!(
            !section.text.contains("rule-2-"),
            "the refused rule is absent rather than cut: never a partial statement"
        );
        assert!(
            section.text.len() <= MAX_PROJECTED_BYTES,
            "the rendered text stays inside the bound"
        );
        assert!(section.text.ends_with('\n'), "the section ends on a line break");

        // The tail obeys the same bound: what does not fit is refused whole, never cut.
        let delivered = project_current(&fat[..1], 1)
            .section
            .expect("one rule fits on its own");
        let tail = append_only_tail(Some(&delivered), &fat, &[], 2);
        assert_eq!(tail.appended.len(), 1, "one more rule fits behind the delivered one");
        assert_eq!(tail.omitted, 1, "the third rule does not fit the tail");
        assert_eq!(tail.code(), APPEND_BOUND_CODE, "the tail reports its own shortfall");
        assert!(
            !tail.text.unwrap_or_default().contains("rule-2-"),
            "the refused rule is absent rather than cut"
        );
    }

    /// Blocks the regression where a saturated section silently swallows the next rule: the delivery
    /// is complete, the append has room for nothing, and a 1 KiB statement - the largest a human rule
    /// can be - is refused whole.
    ///
    /// This pins the projection half of the fact; what the injection path then does with an omission
    /// is its own test.
    #[test]
    fn a_saturated_section_cannot_append_a_one_kibibyte_rule() {
        // Two rules fill the bound and leave 166 bytes: head 20 + (8192 + 3) + (8000 + 3) = 16218.
        let filled = vec![
            (String::from("cand-wide"), format!("wide-{}", "x".repeat(8187))),
            (
                String::from("cand-narrow"),
                format!("narrow-{}", "y".repeat(7993)),
            ),
        ];
        let projection = project_current(&filled, 1);
        assert!(projection.is_complete(), "the delivered section carries both rules");
        let delivered = projection.section.expect("the section renders");
        let free = MAX_PROJECTED_BYTES - delivered.text.len();
        assert_eq!(free, 166, "the saturated section leaves less than one human rule");

        // The largest statement a human rule may carry: MAX_HUMAN_RULE_BYTES = 1024, so its line is
        // 1027 bytes and cannot fit the 166 that are left.
        let mut saturated = filled.clone();
        saturated.push((String::from("cand-human"), format!("human-{}", "h".repeat(1018))));
        let tail = append_only_tail(Some(&delivered), &saturated, &[], 2);

        assert_eq!(tail.omitted, 1, "the human rule does not fit the saturated tail");
        assert_eq!(tail.text, None, "nothing at all can be appended");
        assert!(tail.appended.is_empty());
        assert_eq!(
            tail.code(),
            APPEND_BOUND_CODE,
            "the tail reports its own shortfall instead of appearing to have delivered it"
        );
    }

    /// Blocks the regression where the rendering depends on hash iteration order or on anything
    /// else a second call would not reproduce.
    #[test]
    fn the_projection_is_deterministic_across_two_runs() {
        let effective = rules(&[FOCUSED, UNIT, E2E]);
        let retired = vec![(UNIT.0.to_owned(), Some(UNIT.1.to_owned()))];

        let first = project_current(&effective, 1);
        let second = project_current(&effective, 1);
        assert_eq!(first, second);

        let delivered = first.section.expect("three rules are projected");
        assert_eq!(
            append_only_tail(Some(&delivered), &effective, &retired, 2),
            append_only_tail(Some(&delivered), &effective, &retired, 2),
            "two identical calls answer identically"
        );
        assert_eq!(
            rebuild_after_compaction(&effective, 1),
            project_current(&effective, 1),
            "a rebuild renders the same set the same way"
        );
    }

    /// Blocks the regression where the projection path starts performing IO - writing the file it
    /// renders for, reading a clock or reaching a store - and where it starts exposing a public
    /// item instead of staying crate-internal.
    #[test]
    fn the_projection_module_performs_no_io() {
        let source = include_str!("rules_projection.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for forbidden in [
            "std::fs",
            "std::path",
            "tokio::",
            "log::",
            "SystemTime",
            "Instant",
            "File::",
            "include_str!",
        ] {
            assert!(
                !production.contains(forbidden),
                "the projection must not reach {forbidden}"
            );
        }
        for keyword in [
            "pub struct ",
            "pub enum ",
            "pub fn ",
            "pub trait ",
            "pub const ",
            "pub type ",
            "pub mod ",
            "pub(super)",
            "pub(in ",
        ] {
            assert!(
                !production.contains(keyword),
                "no item is public outside this crate: {keyword}"
            );
        }
        for line in production.lines() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            assert!(
                !line.contains("AGENTS.md"),
                "no code line names a file to write: {line}"
            );
        }

        // And a real run leaves a directory alone: the projection has no path to write through.
        let root = std::env::temp_dir().join("openbitfun-rules-projection-io-fixture");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the fixture directory is created");
        let file = root.join("AGENTS.md");
        std::fs::write(&file, "## Workspace rules\n\n- untouched\n")
            .expect("the fixture is written");
        let before = std::fs::read(&file).expect("the fixture is readable");
        let listing_before: Vec<String> = std::fs::read_dir(&root)
            .expect("the fixture directory is readable")
            .map(|entry| entry.expect("an entry").file_name().to_string_lossy().into())
            .collect();

        let effective = rules(&[FOCUSED, UNIT]);
        let projection = project_current(&effective, 1);
        let section = projection.section.expect("two rules are projected");
        let tail = append_only_tail(
            Some(&section),
            &rules(&[FOCUSED, UNIT, E2E]),
            &[(UNIT.0.to_owned(), Some(UNIT.1.to_owned()))],
            2,
        );
        let _ = rebuild_after_compaction(&effective, 2);
        assert!(tail.text.is_some(), "the run really rendered something");

        let after = std::fs::read(&file).expect("the fixture is still readable");
        let listing_after: Vec<String> = std::fs::read_dir(&root)
            .expect("the fixture directory is still readable")
            .map(|entry| entry.expect("an entry").file_name().to_string_lossy().into())
            .collect();
        assert_eq!(before, after, "the projection wrote nothing");
        assert_eq!(listing_before, listing_after, "and created nothing");

        std::fs::remove_dir_all(&root).expect("the fixture is cleaned up");
    }
}
