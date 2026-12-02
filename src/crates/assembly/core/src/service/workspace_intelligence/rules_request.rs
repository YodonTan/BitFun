//! Deterministic request payload for one rules generation.
//!
//! # One request, every admitted item, no screening
//!
//! One request carries the whole batch the input projection admitted and nothing else: no
//! tools, no shared context, no conversation history, no retrieval result and no
//! system-reminder section. Screening stays with the owners that decide it,
//! [`super::rules_input`] and [`super::rules_batch`]. A second filter here would silently drop
//! an item those owners already reported as admitted, and the caller could no longer tell "not
//! admitted" from "not sent".
//!
//! # `text` travels verbatim
//!
//! [`build_rules_prompt`] copies [`super::rules_contract::RulesInputItem::text`] byte for byte
//! into the payload. It never trims, truncates, folds whitespace or rewrites a sentence: a
//! rule learned from a shortened sentence is a statement the user never wrote. JSON encoding
//! is the only transformation applied, and it is reversible.
//!
//! # The conflict track is separate
//!
//! A [`RulesConflictTarget`] is a rule the caller already stores and wants the generation to
//! resolve. It travels in its own `conflict_targets` array after the learning items, so a
//! model cannot mistake it for learning material, and no code here merges the two lists.
//!
//! # No IO, no model, no clock
//!
//! This module builds two strings. It performs no IO, calls no model, persists nothing, reads
//! no clock and logs nothing: the payload holds the user's own words, which never reach a log
//! line.

use serde::Serialize;

use super::rules_contract::{RulesInputItem, RulesPromptBatch};

/// The one schema tag a rules generation request carries.
pub(crate) const RULES_GENERATION_REQUEST_SCHEMA: &str = "rules_generation_request_v1";

/// The generation instructions sent as the single system message of a request.
///
/// One constant, because a generation has exactly one system prompt: a caller that assembled
/// its own could describe a different learning source than the one [`build_rules_prompt`]
/// actually sends, and nothing downstream could tell the two apart.
///
/// The invariants it encodes:
///
/// - the only learning material is the `items` array of the user message;
/// - every rule must cite at least one `item_id` copied verbatim from that array;
/// - a rule must never be derived from assistant text, model reasoning, tool calls or tool
///   results, built-in knowledge, skills, memories or any summary;
/// - `conflict_targets` is a separate track: it is not learning material, and it must never be
///   the only basis of a rule;
/// - the reply is JSON only, with no tool calls, no file edits and at most the stated number of
///   rules;
/// - a rule whose provenance cannot be named is omitted rather than guessed.
///
/// # Slice-local placeholder
///
/// This text belongs to the built-in Agent content owner. When the activation slice lands it
/// must move there and be read through that owner; this module must not keep a second copy.
/// Nothing creates or edits that owner here.
///
/// The rule ceiling stated here and the bounds a caller passes to validation are two separate
/// numbers on purpose: this text tells the model what is expected, while
/// [`super::rules_candidates::validate_rules_output`] is what actually enforces the caller's
/// bound. The wiring slice that supplies the bound has to keep the two consistent.
pub(crate) const RULES_GENERATION_SYSTEM_PROMPT: &str = "\
You generate durable workspace rules from the user's own words.

Learning material
- The only learning material is the `items` array of the user message.
- Every rule you write must cite at least one `item_id` copied verbatim from that array.
- Never derive a rule from assistant text, model reasoning, tool calls, tool results, your own
  knowledge, skills, memories or any summary.
- `conflict_targets` is a separate track. It is not learning material, and it must never be
  the only basis of a rule.
- If you cannot name the `item_id` a rule came from, omit that rule instead of guessing.

Output
- Reply with one JSON object and nothing else. No prose, no headings, no markdown code
  fences, no tool calls and no file edits.
- Write at most 8 rules.
- Use exactly this shape:
  {\"schema\":\"rules_generation_candidates_v1\",\"rules\":[{\"rule\":\"...\",
  \"provenance_item_ids\":[\"<item_id>\"],\"conflict_target_ids\":[]}]}
- `rule` is one short imperative statement in the user's own language.
- `provenance_item_ids` lists the `item_id` values the rule came from, and is never empty.
- `conflict_target_ids` lists `rule_id` values taken from `conflict_targets` that the rule
  resolves. Leave it empty when the rule resolves none, and never put an `item_id` there.
";

/// One stored rule the caller wants a generation to resolve against.
///
/// `rule_id` is the stored rule's own identifier and `text` its current statement. Both are
/// carried verbatim: this layer parses no rule body and renumbers no id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesConflictTarget {
    /// The stored rule's identifier.
    pub(crate) rule_id: String,
    /// The stored rule's statement, verbatim.
    pub(crate) text: String,
}

/// The two messages of one generation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RulesPrompt {
    /// The single system message.
    pub(crate) system: String,
    /// The single user message: the deterministic JSON payload.
    pub(crate) user: String,
}

/// The serialized top-level payload. Field order is the wire order.
///
/// A struct rather than a map on purpose: a JSON object built through a map has no guaranteed
/// key order, so two runs over one batch could differ byte for byte.
#[derive(Serialize)]
struct RequestPayload<'a> {
    schema: &'static str,
    items: Vec<ItemPayload<'a>>,
    conflict_targets: Vec<TargetPayload<'a>>,
}

/// One learning item as the model sees it: identity, kind, scope and the verbatim text.
///
/// The internal turn bookkeeping of [`RulesInputItem`] is not sent: a generation needs to cite
/// the message, not the ordering this tree used to project it.
#[derive(Serialize)]
struct ItemPayload<'a> {
    item_id: &'a str,
    kind: &'static str,
    workspace_id: &'a str,
    session_id: &'a str,
    text: &'a str,
}

impl<'a> ItemPayload<'a> {
    /// Projects one admitted item onto its payload shape.
    fn from_item(item: &'a RulesInputItem) -> Self {
        Self {
            item_id: item.item_id.as_str(),
            kind: item.kind.code(),
            workspace_id: item.workspace_id.as_str(),
            session_id: item.session_id.as_str(),
            text: item.text.as_str(),
        }
    }
}

/// One conflict target as the model sees it.
#[derive(Serialize)]
struct TargetPayload<'a> {
    rule_id: &'a str,
    text: &'a str,
}

impl<'a> TargetPayload<'a> {
    /// Projects one conflict target onto its payload shape.
    fn from_target(target: &'a RulesConflictTarget) -> Self {
        Self {
            rule_id: target.rule_id.as_str(),
            text: target.text.as_str(),
        }
    }
}

/// Builds the one request a generation sends for this batch.
///
/// The batch order is the payload order, and every admitted item appears exactly once: this
/// function does not re-sort, re-dedup, filter or cap. An empty batch therefore produces an
/// empty `items` array, which the caller refuses before it sends anything; it is not turned
/// into "no request" here, because a caller that has to distinguish those two cases needs the
/// payload to stay a projection of what it handed in.
pub(crate) fn build_rules_prompt(
    batch: &RulesPromptBatch,
    conflict_targets: &[RulesConflictTarget],
) -> RulesPrompt {
    let payload = RequestPayload {
        schema: RULES_GENERATION_REQUEST_SCHEMA,
        items: batch.items.iter().map(ItemPayload::from_item).collect(),
        conflict_targets: conflict_targets
            .iter()
            .map(TargetPayload::from_target)
            .collect(),
    };
    // Every value in this payload is a borrowed string, so encoding cannot fail. A failure
    // would be a serialization bug rather than user input, and an empty payload substituted
    // for it would hide the bug and send nothing at all.
    let user = serde_json::to_string(&payload).expect("serialize the rules generation request");
    RulesPrompt {
        system: RULES_GENERATION_SYSTEM_PROMPT.to_owned(),
        user,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::workspace_intelligence::rules_contract::{
        RulesBatchCounters, RulesInputItemKind,
    };
    use serde::Deserialize;

    const WORKSPACE_ID: &str = "workspace_1";
    const SESSION_ID: &str = "session_1";

    fn item(item_id: &str, kind: RulesInputItemKind, text: &str) -> RulesInputItem {
        RulesInputItem {
            item_id: item_id.to_string(),
            kind,
            workspace_id: WORKSPACE_ID.to_string(),
            session_id: SESSION_ID.to_string(),
            turn_id: "turn_1".to_string(),
            turn_index: 3,
            message_id: item_id.to_string(),
            raw_bytes: text.len(),
            text: text.to_string(),
        }
    }

    fn batch(items: Vec<RulesInputItem>) -> RulesPromptBatch {
        let admitted = items.len();
        RulesPromptBatch {
            items,
            counters: RulesBatchCounters {
                admitted,
                ..Default::default()
            },
        }
    }

    fn target(rule_id: &str, text: &str) -> RulesConflictTarget {
        RulesConflictTarget {
            rule_id: rule_id.to_string(),
            text: text.to_string(),
        }
    }

    /// The documented payload shape, pinned key set and key order by exact text.
    ///
    /// Blocks the regression where an internal field of an item (the turn id, the turn index,
    /// the raw byte count, the duplicated message id) leaks into the wire shape, and where a
    /// map-shaped payload starts reordering its object keys between runs.
    #[test]
    fn the_user_payload_is_the_documented_document_in_order() {
        let prompt = build_rules_prompt(
            &batch(vec![
                item(
                    "message_1",
                    RulesInputItemKind::HumanPrompt,
                    "always run the focused test first",
                ),
                item("message_2", RulesInputItemKind::HumanAnswer, "staging"),
            ]),
            &[target("rule_7", "use tabs")],
        );

        let expected = concat!(
            r#"{"schema":"rules_generation_request_v1","items":["#,
            r#"{"item_id":"message_1","kind":"human_prompt","workspace_id":"workspace_1","#,
            r#""session_id":"session_1","text":"always run the focused test first"},"#,
            r#"{"item_id":"message_2","kind":"human_answer","workspace_id":"workspace_1","#,
            r#""session_id":"session_1","text":"staging"}],"#,
            r#""conflict_targets":[{"rule_id":"rule_7","text":"use tabs"}]}"#,
        );
        assert_eq!(prompt.user, expected);
        assert_eq!(prompt.system, RULES_GENERATION_SYSTEM_PROMPT);
    }

    /// Blocks the regression where one admitted item is dropped, duplicated or reordered on
    /// the way into the payload: a caller that counted `admitted` must see exactly that many
    /// items, once each, in batch order.
    #[test]
    fn every_batch_item_appears_exactly_once_in_the_user_payload() {
        let items = vec![
            item("message_c", RulesInputItemKind::HumanPrompt, "third"),
            item("message_a", RulesInputItemKind::HumanPrompt, "first"),
            item("message_b", RulesInputItemKind::HumanAnswer, "second"),
        ];
        let expected_order: Vec<String> = items
            .iter()
            .map(|item| item.item_id.clone())
            .collect();

        let prompt = build_rules_prompt(&batch(items), &[]);

        for item_id in &expected_order {
            let needle = format!(r#""item_id":"{item_id}""#);
            assert_eq!(
                prompt.user.matches(&needle).count(),
                1,
                "item {item_id} must appear exactly once in {}",
                prompt.user
            );
        }
        let mut search_from = 0usize;
        for item_id in &expected_order {
            let needle = format!(r#""item_id":"{item_id}""#);
            let Some(offset) = prompt.user[search_from..].find(&needle) else {
                panic!("the payload must keep the batch order: {item_id} came out of order");
            };
            search_from += offset + needle.len();
        }
        assert!(prompt.user.ends_with(r#""conflict_targets":[]}"#));
    }

    /// Blocks the regression where a prompt, an answer, a tag or a quote loses its exact bytes
    /// on the way into the payload: JSON escaping is the only transformation allowed, and it
    /// has to round-trip.
    #[test]
    fn item_text_is_preserved_byte_for_byte() {
        let texts = [
            "  keep the surrounding spaces  ",
            "line one\nline two\n",
            "a \"quoted\" instruction with a \\ backslash",
            "tab\tseparated and an em dash \u{2014} plus accents \u{e9}\u{fc}",
        ];
        let items: Vec<RulesInputItem> = texts
            .iter()
            .enumerate()
            .map(|(index, text)| {
                item(&format!("message_{index}"), RulesInputItemKind::HumanPrompt, text)
            })
            .collect();

        let prompt = build_rules_prompt(&batch(items), &[]);
        let parsed: serde_json::Value =
            serde_json::from_str(&prompt.user).expect("the payload is JSON");
        let parsed_items = parsed["items"].as_array().expect("the payload carries items");
        assert_eq!(parsed_items.len(), texts.len());
        for (index, text) in texts.iter().enumerate() {
            let parsed_text = parsed_items[index]["text"]
                .as_str()
                .expect("every item carries its text");
            assert_eq!(
                parsed_text.as_bytes(),
                text.as_bytes(),
                "item {index} text must survive byte for byte"
            );
            let expected_id = format!("message_{index}");
            assert_eq!(
                parsed_items[index]["item_id"].as_str(),
                Some(expected_id.as_str()),
                "the item order of the batch is the order of the payload"
            );
        }
    }

    /// Blocks the regression where a stored rule the caller wants resolved is sent as learning
    /// material, which would let one existing rule justify the next one.
    #[test]
    fn the_conflict_track_stays_out_of_the_learning_items() {
        let prompt = build_rules_prompt(
            &batch(vec![item(
                "message_1",
                RulesInputItemKind::HumanPrompt,
                "use spaces for indentation",
            )]),
            &[target("rule_7", "use tabs for indentation")],
        );

        let parsed: serde_json::Value =
            serde_json::from_str(&prompt.user).expect("the payload is JSON");
        let items = parsed["items"].as_array().expect("the payload carries items");
        let targets = parsed["conflict_targets"]
            .as_array()
            .expect("the payload carries the separate track");
        assert_eq!(items.len(), 1);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0]["rule_id"].as_str(), Some("rule_7"));
        assert_eq!(targets[0]["text"].as_str(), Some("use tabs for indentation"));
        assert!(
            !items
                .iter()
                .any(|item| item["item_id"].as_str() == Some("rule_7")),
            "a conflict target must never be sent as a learning item"
        );
        assert!(
            !items
                .iter()
                .any(|item| item.to_string().contains("use tabs")),
            "the conflict text must not appear in the learning items"
        );
    }

    /// Blocks the regression where the same batch produces two different payloads, which would
    /// make a stored request unreproducible.
    #[test]
    fn building_the_same_batch_twice_produces_the_same_request() {
        let items = vec![
            item("message_1", RulesInputItemKind::HumanPrompt, "one"),
            item("message_2", RulesInputItemKind::HumanAnswer, "two"),
        ];
        let first = build_rules_prompt(&batch(items.clone()), &[target("rule_1", "x")]);
        let second = build_rules_prompt(&batch(items), &[target("rule_1", "x")]);
        assert_eq!(first, second);
    }

    /// The payload shape as this slice documents it: exactly these keys, nothing else.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PinnedRequest {
        schema: String,
        items: Vec<PinnedItem>,
        conflict_targets: Vec<PinnedTarget>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PinnedItem {
        item_id: String,
        kind: String,
        workspace_id: String,
        session_id: String,
        text: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PinnedTarget {
        rule_id: String,
        text: String,
    }

    /// Blocks the regression where a key is added to the request without a reader that knows
    /// it, or one of the documented keys disappears: `deny_unknown_fields` plus required
    /// fields makes both faults a failure.
    #[test]
    fn the_payload_carries_exactly_the_documented_keys() {
        let prompt = build_rules_prompt(
            &batch(vec![item(
                "message_1",
                RulesInputItemKind::HumanPrompt,
                "text",
            )]),
            &[target("rule_7", "stored rule")],
        );
        let parsed: PinnedRequest =
            serde_json::from_str(&prompt.user).expect("the payload is the documented document");
        assert_eq!(parsed.schema, RULES_GENERATION_REQUEST_SCHEMA);
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].item_id, "message_1");
        assert_eq!(parsed.items[0].kind, "human_prompt");
        assert_eq!(parsed.items[0].workspace_id, WORKSPACE_ID);
        assert_eq!(parsed.items[0].session_id, SESSION_ID);
        assert_eq!(parsed.conflict_targets.len(), 1);
        assert_eq!(parsed.conflict_targets[0].rule_id, "rule_7");
    }

    /// Blocks the regression where the system prompt stops stating one of the learning
    /// invariants, or where it starts carrying non-English text or an emoji.
    #[test]
    fn the_system_prompt_states_every_learning_invariant() {
        let prompt = RULES_GENERATION_SYSTEM_PROMPT;
        for required in [
            "`items` array",
            "`item_id`",
            "assistant text",
            "model reasoning",
            "tool calls",
            "tool results",
            "knowledge",
            "skills",
            "memories",
            "summary",
            "`conflict_targets` is a separate track",
            "never be\n  the only basis of a rule",
            "JSON object and nothing else",
            "no tool calls",
            "no file edits",
            "at most 8 rules",
            "rules_generation_candidates_v1",
            "provenance_item_ids",
            "conflict_target_ids",
            "omit that rule instead of guessing",
        ] {
            assert!(
                prompt.contains(required),
                "the system prompt must keep stating {required:?}"
            );
        }
        assert!(
            prompt.is_ascii(),
            "the prompt is English-only and carries no emoji or non-ASCII punctuation"
        );
    }

    /// Blocks the regression where the request layer starts performing IO, reading a clock or
    /// exposing a public item.
    #[test]
    fn the_request_layer_stays_pure_and_crate_internal() {
        let source = include_str!("rules_request.rs");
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
                "the request layer must not reach {forbidden}"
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
