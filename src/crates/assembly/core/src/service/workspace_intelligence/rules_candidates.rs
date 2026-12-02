//! Structured-output validation for the rules generation candidates.
//!
//! # What validation exists to close
//!
//! A generation is usable only when every rule it returns can be traced to the user's own
//! text. This module re-checks that fact against the batch that was actually sent
//! ([`RulesPromptBatch`]) instead of trusting the model's own claim:
//! [`ValidatedRule::provenance_item_ids`] contains only ids verified against
//! `batch.items[].item_id`, and a rule this module cannot verify is never returned. A rule is
//! therefore never produced with an empty or unverified provenance list.
//!
//! # JSON only, and no repair
//!
//! The body must be one JSON object with the documented schema tag, the documented keys and
//! the documented field types, and every layer is parsed with `deny_unknown_fields`. Markdown
//! code fences are NOT stripped: a body wrapped in a fence is a different document that the
//! model was explicitly told not to produce, so it is refused whole as
//! [`RulesCandidateRefusal::NotJson`] instead of being repaired here. Nothing else is repaired
//! either: no trailing-comma fix, no single-quote coercion, no prose carving and no second
//! extraction attempt.
//!
//! # Two kinds of rejection
//!
//! A body that is not the documented document at all is refused whole with one
//! [`RulesCandidateRefusal`], because there is no per-rule decision to make about it. A body
//! that is the documented document keeps its valid rules and counts every rejected one in
//! [`RulesCandidateRejections`], so a caller can report what the model produced and what
//! survived. A rejected candidate is never silently dropped.
//!
//! # The rule ceiling is counted, not refused
//!
//! More valid rules than the caller's `max_rules` does not invalidate the document: the excess
//! is counted in [`RulesCandidateRejections::over_max_rules`] and the first `max_rules` rules
//! in document order are kept. [`RulesCandidateRefusal::TooManyRules`] is carried in the
//! vocabulary for a host slice that prefers the stricter whole-output policy; this module never
//! produces it.
//!
//! # No IO, no model, no clock
//!
//! Validation is a pure function over the reply text and the two id sets the request carried.
//! It performs no IO, calls no model, persists nothing, reads no clock and logs nothing: the
//! reply and the rejected rule texts are the model's output over the user's own words and
//! never reach a log line.

use std::collections::HashSet;

use serde::Deserialize;

use super::rules_contract::RulesPromptBatch;
use super::rules_request::RulesConflictTarget;

/// The one schema tag a rules candidate document carries.
pub(crate) const RULES_GENERATION_CANDIDATES_SCHEMA: &str = "rules_generation_candidates_v1";

/// The top-level keys the documented document may carry.
const DOCUMENT_KEYS: [&str; 2] = ["schema", "rules"];

/// The keys one documented rule object may carry.
const RULE_KEYS: [&str; 3] = ["rule", "provenance_item_ids", "conflict_target_ids"];

/// The caller's bounds for one validation.
///
/// Both are supplied, never defaulted: "how many rules one generation may add" and "how long
/// one rule may be" are product decisions of the wiring slice, not of the contract that
/// compares against them. A bound of zero admits nothing rather than meaning "unbounded".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RulesCandidateBounds {
    /// Maximum number of accepted rules one document may produce.
    pub(crate) max_rules: usize,
    /// Maximum raw UTF-8 byte length of one rule statement.
    pub(crate) max_rule_bytes: usize,
}

/// One model reply, still unparsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesGenerationRaw {
    /// The assistant text exactly as the provider returned it.
    pub(crate) raw_text: String,
}

/// One rule that survived validation, with provenance this module verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedRule {
    /// The rule statement, verbatim.
    ///
    /// Trimmed text is used for the duplicate comparison only and never replaces the stored
    /// statement, because rewriting a rule here would store a sentence the model did not write.
    pub(crate) rule: String,
    /// Ids verified against `batch.items[].item_id`. Never empty, never unverified.
    pub(crate) provenance_item_ids: Vec<String>,
    /// Ids verified against `conflict_targets[].rule_id`.
    pub(crate) conflict_target_ids: Vec<String>,
}

/// The validated rules of one reply, plus what validation rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedRulesCandidates {
    /// The accepted rules, in document order.
    pub(crate) rules: Vec<ValidatedRule>,
    /// Every rejected candidate and the reason it was rejected.
    pub(crate) rejected: RulesCandidateRejections,
}

/// What one validation rejected, one field per reason.
///
/// `empty_rule` is the one bucket beyond the six the slice contract names. The contract lists
/// seven per-rule rejection reasons, and folding a blank rule into `duplicate_rule`,
/// `no_provenance` or any other bucket would report a duplicate or a provenance fault that did
/// not happen. Every other field is exactly the contract's own count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RulesCandidateRejections {
    /// Rules whose statement was empty or only whitespace.
    pub(crate) empty_rule: usize,
    /// Rules that cited no id at all.
    pub(crate) no_provenance: usize,
    /// Rules that cited an id present neither in the batch nor in the conflict targets.
    pub(crate) unknown_provenance_id: usize,
    /// Rules backed only by conflict-target ids and by no batch item id.
    pub(crate) conflict_target_only: usize,
    /// Rules whose statement repeated an already accepted statement after `trim()`.
    pub(crate) duplicate_rule: usize,
    /// Rules whose statement exceeded the byte bound.
    pub(crate) overlong_rule: usize,
    /// Valid rules beyond the caller's rule ceiling.
    pub(crate) over_max_rules: usize,
}

/// Why a whole reply was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RulesCandidateRefusal {
    /// The body is not JSON, is not a JSON object, or does not carry the documented fields
    /// with the documented types. A markdown-fenced body lands here: fences are not stripped.
    NotJson,
    /// The body is JSON but its `schema` is missing, is not a string, or names another schema.
    WrongSchema,
    /// The body is JSON but an object in it carries a key outside the documented set.
    UnknownField,
    /// A whole-output rule-count refusal.
    ///
    /// This slice counts the excess in [`RulesCandidateRejections::over_max_rules`] instead
    /// and never produces this value; the variant is carried so a host slice can choose the
    /// stricter whole-output policy without changing the refusal vocabulary.
    TooManyRules,
}

impl RulesCandidateRefusal {
    /// Stable machine-readable code for counters, logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::NotJson => "not_json",
            Self::WrongSchema => "wrong_schema",
            Self::UnknownField => "unknown_field",
            Self::TooManyRules => "too_many_rules",
        }
    }
}

/// The documented document, as parsed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDocument {
    schema: String,
    rules: Vec<RawRule>,
}

/// One documented rule object, as parsed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    rule: String,
    provenance_item_ids: Vec<String>,
    conflict_target_ids: Vec<String>,
}

/// Parses one reply into the documented document, or refuses it whole.
///
/// The order of the checks is fixed, so one body always gets one answer:
///
/// 1. the text must be JSON, and its top level must be an object (`NotJson`);
/// 2. no object in the document may carry an undocumented key (`UnknownField`); this runs
///    before the schema tag so a body carrying both faults is reported by its structural fault
///    first;
/// 3. `schema` must be a string holding the documented value (`WrongSchema`);
/// 4. the typed body must then match the documented field names and types (`NotJson`). That
///    includes a missing `rules` array, a missing `provenance_item_ids` and a rule field of the
///    wrong type: a document that does not have the documented shape is not repairable by
///    inventing the missing part.
fn parse_document(raw_text: &str) -> Result<RawDocument, RulesCandidateRefusal> {
    let value: serde_json::Value =
        serde_json::from_str(raw_text).map_err(|_| RulesCandidateRefusal::NotJson)?;
    let object = value.as_object().ok_or(RulesCandidateRefusal::NotJson)?;
    if object
        .keys()
        .any(|key| !DOCUMENT_KEYS.contains(&key.as_str()))
    {
        return Err(RulesCandidateRefusal::UnknownField);
    }
    if let Some(rules) = object.get("rules").and_then(serde_json::Value::as_array) {
        for rule in rules {
            let Some(rule_object) = rule.as_object() else {
                return Err(RulesCandidateRefusal::NotJson);
            };
            if rule_object
                .keys()
                .any(|key| !RULE_KEYS.contains(&key.as_str()))
            {
                return Err(RulesCandidateRefusal::UnknownField);
            }
        }
    }
    match object.get("schema").and_then(serde_json::Value::as_str) {
        Some(schema) if schema == RULES_GENERATION_CANDIDATES_SCHEMA => {}
        _ => return Err(RulesCandidateRefusal::WrongSchema),
    }
    serde_json::from_value::<RawDocument>(value).map_err(|_| RulesCandidateRefusal::NotJson)
}

/// Parses and validates one reply against the batch that was sent.
///
/// The per-rule checks run in the order the rejection counters are declared, and the first
/// failing one is the reason that is counted:
///
/// 1. a blank statement (`empty_rule`);
/// 2. an id in `provenance_item_ids` that is in neither id set (`unknown_provenance_id`), which
///    refuses the rule whole rather than keeping the ids that happened to verify;
/// 3. an empty `provenance_item_ids` list, reported as `conflict_target_only` when the rule was
///    backed by conflict-target ids and as `no_provenance` otherwise;
/// 4. a statement that repeats an already accepted one after `trim()` (`duplicate_rule`);
/// 5. a statement over the byte bound (`overlong_rule`);
/// 6. a valid rule beyond the caller's ceiling (`over_max_rules`).
///
/// A conflict-target id written into `provenance_item_ids` grants no learning provenance. It is
/// kept as the resolved target it names, never as proof of a source, so it can never make a
/// rule pass step 3. An id in `conflict_target_ids` that this call cannot verify is dropped:
/// an unverified id must not leave this module just because it names the conflict track rather
/// than a source.
pub(crate) fn validate_rules_output(
    raw: &RulesGenerationRaw,
    batch: &RulesPromptBatch,
    conflict_targets: &[RulesConflictTarget],
    bounds: &RulesCandidateBounds,
) -> Result<ValidatedRulesCandidates, RulesCandidateRefusal> {
    let document = parse_document(&raw.raw_text)?;
    let batch_ids: HashSet<&str> = batch
        .items
        .iter()
        .map(|item| item.item_id.as_str())
        .collect();
    let target_ids: HashSet<&str> = conflict_targets
        .iter()
        .map(|target| target.rule_id.as_str())
        .collect();

    let mut rules: Vec<ValidatedRule> = Vec::new();
    let mut accepted_texts: HashSet<String> = HashSet::new();
    let mut rejected = RulesCandidateRejections::default();

    for candidate in document.rules {
        if candidate.rule.trim().is_empty() {
            rejected.empty_rule += 1;
            continue;
        }

        let mut provenance: Vec<String> = Vec::new();
        let mut targets: Vec<String> = Vec::new();
        let mut unknown_id = false;
        for id in &candidate.provenance_item_ids {
            if batch_ids.contains(id.as_str()) {
                if !provenance.iter().any(|known| known == id) {
                    provenance.push(id.clone());
                }
            } else if target_ids.contains(id.as_str()) {
                if !targets.iter().any(|known| known == id) {
                    targets.push(id.clone());
                }
            } else {
                unknown_id = true;
            }
        }
        for id in &candidate.conflict_target_ids {
            if target_ids.contains(id.as_str()) && !targets.iter().any(|known| known == id) {
                targets.push(id.clone());
            }
        }

        if unknown_id {
            rejected.unknown_provenance_id += 1;
            continue;
        }
        if provenance.is_empty() {
            if targets.is_empty() {
                rejected.no_provenance += 1;
            } else {
                rejected.conflict_target_only += 1;
            }
            continue;
        }

        let trimmed = candidate.rule.trim();
        if accepted_texts.contains(trimmed) {
            rejected.duplicate_rule += 1;
            continue;
        }
        if candidate.rule.len() > bounds.max_rule_bytes {
            rejected.overlong_rule += 1;
            continue;
        }
        if rules.len() >= bounds.max_rules {
            rejected.over_max_rules += 1;
            continue;
        }

        accepted_texts.insert(trimmed.to_owned());
        rules.push(ValidatedRule {
            rule: candidate.rule,
            provenance_item_ids: provenance,
            conflict_target_ids: targets,
        });
    }

    Ok(ValidatedRulesCandidates { rules, rejected })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::workspace_intelligence::rules_contract::{
        RulesBatchCounters, RulesInputItem, RulesInputItemKind,
    };

    const WORKSPACE_ID: &str = "workspace_1";
    const SESSION_ID: &str = "session_1";
    const TARGET_ID: &str = "rule_7";

    fn batch(item_ids: &[&str]) -> RulesPromptBatch {
        let items: Vec<RulesInputItem> = item_ids
            .iter()
            .map(|item_id| RulesInputItem {
                item_id: (*item_id).to_string(),
                kind: RulesInputItemKind::HumanPrompt,
                workspace_id: WORKSPACE_ID.to_string(),
                session_id: SESSION_ID.to_string(),
                turn_id: "turn_1".to_string(),
                turn_index: 0,
                message_id: (*item_id).to_string(),
                raw_bytes: 1,
                text: "user text".to_string(),
            })
            .collect();
        let admitted = items.len();
        RulesPromptBatch {
            items,
            counters: RulesBatchCounters {
                admitted,
                ..Default::default()
            },
        }
    }

    fn targets() -> Vec<RulesConflictTarget> {
        vec![RulesConflictTarget {
            rule_id: TARGET_ID.to_string(),
            text: "use tabs".to_string(),
        }]
    }

    fn bounds(max_rules: usize, max_rule_bytes: usize) -> RulesCandidateBounds {
        RulesCandidateBounds {
            max_rules,
            max_rule_bytes,
        }
    }

    fn rule(rule_text: &str, provenance: &[&str], conflict_targets: &[&str]) -> String {
        serde_json::json!({
            "rule": rule_text,
            "provenance_item_ids": provenance,
            "conflict_target_ids": conflict_targets,
        })
        .to_string()
    }

    fn document(rules: &[String]) -> RulesGenerationRaw {
        RulesGenerationRaw {
            raw_text: format!(
                r#"{{"schema":"{}","rules":[{}]}}"#,
                RULES_GENERATION_CANDIDATES_SCHEMA,
                rules.join(",")
            ),
        }
    }

    fn validate(
        raw: &RulesGenerationRaw,
        bounds: &RulesCandidateBounds,
    ) -> Result<ValidatedRulesCandidates, RulesCandidateRefusal> {
        validate_rules_output(raw, &batch(&["message_1", "message_2"]), &targets(), bounds)
    }

    /// Blocks the regression where validation starts rewriting an id or a statement on its way
    /// out, which would break the trace back to the message that produced the rule.
    #[test]
    fn a_valid_document_keeps_its_verbatim_rule_and_verified_ids() {
        let raw = document(&[rule(
            "always run the focused test first",
            &["message_1"],
            &[TARGET_ID],
        )]);

        let validated = validate(&raw, &bounds(8, 512)).expect("the document is valid");

        assert_eq!(validated.rules.len(), 1);
        assert_eq!(validated.rules[0].rule, "always run the focused test first");
        assert_eq!(validated.rules[0].provenance_item_ids, vec!["message_1"]);
        assert_eq!(validated.rules[0].conflict_target_ids, vec![TARGET_ID]);
        assert_eq!(validated.rejected, RulesCandidateRejections::default());
    }

    /// Blocks the regression where a model-invented id is accepted as provenance, which is the
    /// one fault that would let a rule stand on nothing.
    #[test]
    fn an_unverified_provenance_id_refuses_the_rule() {
        let raw = document(&[
            rule("a rule from an id nobody sent", &["message_9"], &[]),
            rule("a rule from one real id", &["message_1"], &[]),
        ]);

        let validated = validate(&raw, &bounds(8, 512)).expect("the document itself is valid");

        assert_eq!(validated.rules.len(), 1);
        assert_eq!(validated.rules[0].rule, "a rule from one real id");
        assert_eq!(validated.rejected.unknown_provenance_id, 1);
        assert_eq!(validated.rejected.no_provenance, 0);

        let mixed = document(&[rule("half invented", &["message_1", "message_9"], &[])]);
        let validated = validate(&mixed, &bounds(8, 512)).expect("the document itself is valid");
        assert!(
            validated.rules.is_empty(),
            "a rule citing one invented id keeps no provenance at all"
        );
        assert_eq!(validated.rejected.unknown_provenance_id, 1);
    }

    /// Blocks the regression where a rule with an empty provenance list is accepted because the
    /// document parsed.
    #[test]
    fn a_rule_without_any_provenance_is_refused() {
        let raw = document(&[rule("a rule with no source", &[], &[])]);

        let validated = validate(&raw, &bounds(8, 512)).expect("the document itself is valid");

        assert!(validated.rules.is_empty());
        assert_eq!(validated.rejected.no_provenance, 1);
        assert_eq!(validated.rejected.conflict_target_only, 0);
    }

    /// Blocks the regression where the conflict track becomes learning material: a rule backed
    /// only by the rules it is meant to resolve must never be accepted.
    #[test]
    fn a_rule_backed_only_by_conflict_targets_is_refused() {
        for (provenance, declared_targets) in [
            (vec![TARGET_ID], Vec::new()),
            (vec![TARGET_ID], vec![TARGET_ID]),
            (Vec::new(), vec![TARGET_ID]),
        ] {
            let raw =
                document(&[rule("resolution of a stored rule", &provenance, &declared_targets)]);
            let validated = validate(&raw, &bounds(8, 512)).expect("the document itself is valid");
            assert!(
                validated.rules.is_empty(),
                "provenance {provenance:?} and targets {declared_targets:?} are not learning input"
            );
            assert_eq!(validated.rejected.conflict_target_only, 1);
            assert_eq!(validated.rejected.no_provenance, 0);
        }
    }

    /// Blocks the regression where the same statement is stored twice, and where the duplicate
    /// comparison starts rewriting the statement it keeps.
    #[test]
    fn a_duplicate_rule_text_is_refused_after_trim() {
        let raw = document(&[
            rule("  use tabs for indentation  ", &["message_1"], &[]),
            rule("use tabs for indentation", &["message_2"], &[]),
        ]);

        let validated = validate(&raw, &bounds(8, 512)).expect("the document itself is valid");

        assert_eq!(validated.rules.len(), 1);
        assert_eq!(
            validated.rules[0].rule, "  use tabs for indentation  ",
            "the accepted statement keeps the bytes the model wrote"
        );
        assert_eq!(validated.rejected.duplicate_rule, 1);
    }

    /// Blocks the regression where an overlong rule is shortened instead of refused.
    #[test]
    fn an_overlong_rule_is_refused_whole() {
        let long = "L".repeat(17);
        let raw = document(&[rule(&long, &["message_1"], &[])]);

        let validated = validate(&raw, &bounds(8, 16)).expect("the document itself is valid");

        assert!(validated.rules.is_empty());
        assert_eq!(validated.rejected.overlong_rule, 1);
    }

    /// Blocks the regression where a document with more valid rules than the caller allows lets
    /// every rule through, or where the excess disappears from the counters.
    #[test]
    fn valid_rules_beyond_the_ceiling_are_counted_as_excess() {
        let raw = document(&[
            rule("first rule", &["message_1"], &[]),
            rule("second rule", &["message_1"], &[]),
            rule("third rule", &["message_2"], &[]),
        ]);

        let validated = validate(&raw, &bounds(2, 512)).expect("the document itself is valid");

        let kept: Vec<&str> = validated
            .rules
            .iter()
            .map(|rule| rule.rule.as_str())
            .collect();
        assert_eq!(kept, vec!["first rule", "second rule"]);
        assert_eq!(validated.rejected.over_max_rules, 1);

        let none = validate(&raw, &bounds(0, 512)).expect("the document itself is valid");
        assert!(none.rules.is_empty(), "a zero ceiling admits nothing");
        assert_eq!(none.rejected.over_max_rules, 3);
    }

    /// Blocks the regression where a fenced reply is silently accepted by stripping the fence:
    /// the request asks for JSON only, so a fenced body is a different document.
    #[test]
    fn a_fenced_document_is_refused_as_not_json() {
        let inner = document(&[rule("a rule", &["message_1"], &[])]).raw_text;
        let fenced = RulesGenerationRaw {
            raw_text: format!("```json\n{inner}\n```"),
        };

        assert_eq!(
            validate(&fenced, &bounds(8, 512)),
            Err(RulesCandidateRefusal::NotJson)
        );
        let bare_fence = RulesGenerationRaw {
            raw_text: format!("```\n{inner}\n```"),
        };
        assert_eq!(
            validate(&bare_fence, &bounds(8, 512)),
            Err(RulesCandidateRefusal::NotJson)
        );
    }

    /// Blocks the regression where an undocumented key is ignored: an ignored key is a field
    /// this slice does not understand and must not pretend to have validated.
    #[test]
    fn an_undocumented_field_is_refused_whole() {
        let top_level = RulesGenerationRaw {
            raw_text: serde_json::json!({
                "schema": RULES_GENERATION_CANDIDATES_SCHEMA,
                "rules": [{
                    "rule": "a rule",
                    "provenance_item_ids": ["message_1"],
                    "conflict_target_ids": [],
                }],
                "notes": [],
            })
            .to_string(),
        };
        assert_eq!(
            validate(&top_level, &bounds(8, 512)),
            Err(RulesCandidateRefusal::UnknownField)
        );

        let inside_rule = RulesGenerationRaw {
            raw_text: serde_json::json!({
                "schema": RULES_GENERATION_CANDIDATES_SCHEMA,
                "rules": [{
                    "rule": "a rule",
                    "provenance_item_ids": ["message_1"],
                    "conflict_target_ids": [],
                    "confidence": 1,
                }],
            })
            .to_string(),
        };
        assert_eq!(
            validate(&inside_rule, &bounds(8, 512)),
            Err(RulesCandidateRefusal::UnknownField)
        );
    }

    /// Blocks the regression where a document written by another schema is parsed as if this
    /// slice understood it, and where a missing tag is guessed.
    #[test]
    fn a_wrong_or_missing_schema_is_refused_whole() {
        let inner = rule("a rule", &["message_1"], &[]);
        for raw_text in [
            format!(r#"{{"schema":"rules_generation_candidates_v2","rules":[{inner}]}}"#),
            format!(r#"{{"rules":[{inner}]}}"#),
            format!(r#"{{"schema":2,"rules":[{inner}]}}"#),
        ] {
            assert_eq!(
                validate(&RulesGenerationRaw { raw_text }, &bounds(8, 512)),
                Err(RulesCandidateRefusal::WrongSchema)
            );
        }
    }

    /// Blocks the regression where a body that is not JSON, or not the documented field shape,
    /// produces an empty candidate set that looks like "the model had nothing to say".
    #[test]
    fn a_body_that_is_not_the_documented_document_is_refused_whole() {
        let missing_rules = serde_json::json!({
            "schema": RULES_GENERATION_CANDIDATES_SCHEMA,
        })
        .to_string();
        let rules_not_an_array = serde_json::json!({
            "schema": RULES_GENERATION_CANDIDATES_SCHEMA,
            "rules": {},
        })
        .to_string();
        let missing_provenance_field = serde_json::json!({
            "schema": RULES_GENERATION_CANDIDATES_SCHEMA,
            "rules": [{"rule": "a rule", "conflict_target_ids": []}],
        })
        .to_string();
        let rule_not_a_string = serde_json::json!({
            "schema": RULES_GENERATION_CANDIDATES_SCHEMA,
            "rules": [{
                "rule": 7,
                "provenance_item_ids": [],
                "conflict_target_ids": [],
            }],
        })
        .to_string();

        for raw_text in [
            String::new(),
            "not json".to_string(),
            "[]".to_string(),
            missing_rules,
            rules_not_an_array,
            missing_provenance_field,
            rule_not_a_string,
        ] {
            assert_eq!(
                validate(&RulesGenerationRaw { raw_text: raw_text.clone() }, &bounds(8, 512)),
                Err(RulesCandidateRefusal::NotJson),
                "body {raw_text:?} is not the documented document"
            );
        }
    }

    /// Blocks the regression where an empty result is reported as a refusal: a document with no
    /// rules is a valid answer that means "nothing worth storing".
    #[test]
    fn an_empty_rules_array_yields_no_candidates_without_a_refusal() {
        let raw = document(&[]);

        let validated = validate(&raw, &bounds(8, 512)).expect("an empty document is valid");

        assert!(validated.rules.is_empty());
        assert_eq!(validated.rejected, RulesCandidateRejections::default());
    }

    /// Blocks the regression where an unverifiable conflict-target id is returned to the caller
    /// as if this layer had verified it.
    #[test]
    fn an_unverifiable_conflict_target_id_is_not_returned() {
        let raw = document(&[rule(
            "a rule that resolves a stored rule",
            &["message_1"],
            &["rule_missing"],
        )]);

        let validated = validate(&raw, &bounds(8, 512)).expect("the document itself is valid");

        assert_eq!(validated.rules.len(), 1);
        assert_eq!(validated.rules[0].provenance_item_ids, vec!["message_1"]);
        assert!(
            validated.rules[0].conflict_target_ids.is_empty(),
            "an id this call cannot verify must not leave the module"
        );
    }

    /// Blocks the regression where a returned id was never checked against the request: every
    /// id that leaves this module has to be one of the ids the request carried, once each.
    #[test]
    fn every_returned_id_is_one_the_request_carried() {
        let raw = document(&[
            rule(
                "mixed provenance",
                &["message_1", TARGET_ID, "message_1"],
                &["rule_7", "rule_missing"],
            ),
            rule("invented provenance", &["message_9"], &[]),
            rule("no provenance", &[], &[]),
        ]);

        let validated = validate(&raw, &bounds(8, 512)).expect("the document itself is valid");
        let batch = batch(&["message_1", "message_2"]);
        let targets = targets();

        assert_eq!(validated.rules.len(), 1);
        let accepted = &validated.rules[0];
        assert_eq!(accepted.provenance_item_ids, vec!["message_1"]);
        assert_eq!(
            accepted.conflict_target_ids,
            vec![TARGET_ID],
            "a conflict-target id is kept once, in the track it belongs to"
        );
        for id in &accepted.provenance_item_ids {
            assert!(
                batch.items.iter().any(|item| &item.item_id == id),
                "provenance id {id} was never carried by the request"
            );
        }
        for id in &accepted.conflict_target_ids {
            assert!(
                targets.iter().any(|target| &target.rule_id == id),
                "conflict-target id {id} was never carried by the request"
            );
        }
        assert_eq!(validated.rejected.unknown_provenance_id, 1);
        assert_eq!(validated.rejected.no_provenance, 1);
    }

    /// Blocks the regression where two refusals share one code and become indistinguishable in
    /// a counter or a diagnostic.
    #[test]
    fn every_refusal_has_its_own_stable_code() {
        let mut codes = vec![
            RulesCandidateRefusal::NotJson.code(),
            RulesCandidateRefusal::WrongSchema.code(),
            RulesCandidateRefusal::UnknownField.code(),
            RulesCandidateRefusal::TooManyRules.code(),
        ];
        assert_eq!(
            codes,
            vec!["not_json", "wrong_schema", "unknown_field", "too_many_rules"]
        );
        let total = codes.len();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), total, "each refusal needs its own code");
    }

    /// Blocks the regression where the candidate layer starts performing IO, reading a clock or
    /// exposing a public item.
    #[test]
    fn the_candidate_layer_stays_pure_and_crate_internal() {
        let source = include_str!("rules_candidates.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for forbidden in [
            "std::fs",
            "tokio::",
            "log::",
            "SystemTime",
            "Instant",
            "rusqlite",
        ] {
            assert!(
                !production.contains(forbidden),
                "the candidate layer must not reach {forbidden}"
            );
        }
        for line in production.lines() {
            let trimmed = line.trim_start();
            assert!(
                !trimmed.starts_with("pub "),
                "every item stays crate-internal: {trimmed}"
            );
        }
    }
}
