//! Deterministic ordering, identity dedup and budget projection for admitted rules-learning
//! items.
//!
//! # What one batch is
//!
//! One batch is the whole payload a later generation slice may send: at most `max_items`
//! items and at most `max_total_bytes` of item text. This module owns that projection and
//! nothing else. It performs no IO, calls no model, persists nothing, reads no clock, emits
//! no log line and adds no host or app entry point.
//!
//! # Order is decided here, not by the caller
//!
//! Items are sorted by `(session_id, turn_index, message_id)` ascending, so two callers that
//! hand in the same set in different orders get the same batch. The sort adds tiebreakers -
//! item id, persisted source, byte length and finally text - so the result never depends on
//! the caller's order even for a set this tree cannot produce.
//!
//! # Dedup is by identity, never by text
//!
//! Two items are one item only when they carry one identity: workspace, session, persisted
//! source and persisted id, plus the owner's revision when the record can be edited. Equal
//! text is not a duplicate. The same sentence said in two Sessions, or said once as a prompt
//! and once as an answer, is independent user input: collapsing it would spend nothing on the
//! batch budget but would silently lose one occurrence from both the generation and the record
//! of what was read. No digest, hash or text comparison exists in this module.
//!
//! # This layer remembers nothing across calls
//!
//! There is no dedup window, no stored digest, no cursor and no cross-pass state: every call
//! decides only the items it is given. A caller that has to avoid reading settled input twice
//! must persist the settled [`RulesItemIdentity`] values itself, and must persist a deferred
//! item's identity as still pending; this module can report those identities but cannot keep
//! them. In particular a batch is not a window over the newest input: an item this call did not
//! take is reported in [`RulesBatchSelection::deferred`], not forgotten.
//!
//! # Three states, never conflated
//!
//! One item ends in exactly one of four buckets, and each has its own counter:
//!
//! - admitted: [`RulesPromptBatch::items`], counted in [`RulesBatchCounters::admitted`];
//! - duplicate: another item already carried its identity, counted in
//!   [`RulesBatchCounters::duplicates`];
//! - deferred: admitted and eligible, but a batch bound could not take it. It stays pending in
//!   [`RulesBatchSelection::deferred`], and [`RulesBatchCounters::skipped_budget`] equals that
//!   list's length. A deferred item is not scanned, not refused and not lost;
//! - overlong: the item's own text exceeds the per-item bound, counted only in
//!   [`RulesBatchSelection::overlong_excluded`]. That exclusion is terminal - the item can never
//!   fit any batch - so it is neither admitted nor deferred, and its text is never shortened.
//!
//! # The budget never splits an item
//!
//! An item is taken only when the batch is below `max_items` and the batch's byte total plus
//! that item's own byte count stays within `max_total_bytes`. An item that does not fit is
//! deferred whole and the projection continues with the next item: a shorter item may still
//! fit, and dropping the rest of the batch for one fat item would silently reduce coverage
//! instead of reporting it. The byte charge is the item's own recorded `raw_bytes`, which the
//! projection sets to the stored text length.

use std::collections::BTreeSet;

use super::rules_contract::{
    RulesBatchCounters, RulesBatchSelection, RulesInputItem, RulesItemIdentity, RulesLearningBounds,
    RulesPromptBatch,
};

/// The total order one batch is built in.
///
/// The first three components are the documented batch order: session, turn position and
/// persisted message id. The rest are tiebreakers, so that even two rows differing only in
/// their text - a set this tree cannot produce - are ordered the same way for every caller.
fn order_key(item: &RulesInputItem) -> (&str, usize, &str, &str, &str, usize, &str) {
    (
        item.session_id.as_str(),
        item.turn_index,
        item.message_id.as_str(),
        item.item_id.as_str(),
        item.kind.source_code(),
        item.raw_bytes,
        item.text.as_str(),
    )
}

/// Orders, dedups by identity and bounds one set of admitted items, reporting all three states.
///
/// [`RulesBatchSelection`] carries what may be sent now, what stays pending and what was
/// excluded for its own length, so a caller can persist each one differently. See this module's
/// documentation for why nothing is remembered between calls.
pub(crate) fn select_batch(
    items: Vec<RulesInputItem>,
    bounds: &RulesLearningBounds,
) -> RulesBatchSelection {
    let mut ordered = items;
    ordered.sort_by(|left, right| order_key(left).cmp(&order_key(right)));

    let mut selected: Vec<RulesInputItem> = Vec::new();
    let mut deferred: Vec<RulesInputItem> = Vec::new();
    let mut seen: BTreeSet<RulesItemIdentity> = BTreeSet::new();
    let mut counters = RulesBatchCounters::default();
    let mut overlong_excluded = 0usize;
    let mut total_bytes = 0usize;

    for item in ordered {
        // The first occurrence of one identity decides that identity's fate, whatever that fate
        // is: a repeat of a deferred or an excluded item is a duplicate, not a second deferral,
        // so one identity is never counted in two buckets.
        if !seen.insert(item.identity()) {
            counters.duplicates += 1;
            continue;
        }
        if item.raw_bytes > bounds.max_item_bytes {
            // Terminal: no batch this caller can build will ever fit this item whole, so it is
            // excluded and counted here alone. The text is not shortened to make it fit.
            overlong_excluded += 1;
            continue;
        }
        let over_budget = selected.len() >= bounds.max_items
            || total_bytes.saturating_add(item.raw_bytes) > bounds.max_total_bytes;
        if over_budget {
            // Deferred, not dropped: the item is returned so a caller can keep it pending.
            counters.skipped_budget += 1;
            deferred.push(item);
            continue;
        }
        total_bytes += item.raw_bytes;
        counters.admitted += 1;
        selected.push(item);
    }

    RulesBatchSelection {
        batch: RulesPromptBatch {
            items: selected,
            counters,
        },
        deferred,
        overlong_excluded,
    }
}

/// Orders, dedups by identity and bounds one set of admitted items into one generation payload.
///
/// [`RulesPromptBatch::is_empty`] is the caller's one check before it asks for a model call.
/// This is the same projection as [`select_batch`] for a caller that only needs the sendable
/// half: `counters.skipped_budget` still counts every deferred item, but the items themselves
/// are not carried here, so a caller that has to keep a deferred item pending must use
/// [`select_batch`].
pub(crate) fn build_batch(
    items: Vec<RulesInputItem>,
    bounds: &RulesLearningBounds,
) -> RulesPromptBatch {
    select_batch(items, bounds).batch
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::workspace_intelligence::rules_contract::RulesInputItemKind;

    fn bounds(max_items: usize, max_total_bytes: usize) -> RulesLearningBounds {
        RulesLearningBounds {
            max_items,
            max_total_bytes,
            max_item_bytes: 1024,
        }
    }

    fn item_with(
        kind: RulesInputItemKind,
        session_id: &str,
        turn_index: usize,
        item_id: &str,
        text: &str,
    ) -> RulesInputItem {
        RulesInputItem {
            item_id: item_id.to_string(),
            kind,
            workspace_id: "workspace_1".to_string(),
            session_id: session_id.to_string(),
            turn_id: format!("turn_{turn_index}"),
            turn_index,
            message_id: item_id.to_string(),
            raw_bytes: text.len(),
            text: text.to_string(),
        }
    }

    fn item(session_id: &str, turn_index: usize, message_id: &str, text: &str) -> RulesInputItem {
        item_with(
            RulesInputItemKind::HumanPrompt,
            session_id,
            turn_index,
            message_id,
            text,
        )
    }

    fn answer(session_id: &str, answer_id: &str, text: &str) -> RulesInputItem {
        item_with(
            RulesInputItemKind::HumanAnswer,
            session_id,
            0,
            answer_id,
            text,
        )
    }

    fn ordered_ids(batch: &RulesPromptBatch) -> Vec<&str> {
        batch
            .items
            .iter()
            .map(|item| item.item_id.as_str())
            .collect()
    }

    fn deferred_ids(selection: &RulesBatchSelection) -> Vec<&str> {
        selection
            .deferred
            .iter()
            .map(|item| item.item_id.as_str())
            .collect()
    }

    /// Blocks the regression where the batch inherits the caller's order, which would make
    /// one stored input produce a different payload on a different read order.
    #[test]
    fn the_batch_order_is_the_sorted_order_for_every_caller_order() {
        let items = vec![
            item("session_b", 0, "message_1", "first in session b"),
            item("session_a", 5, "message_3", "second in session a"),
            item("session_a", 1, "message_2", "first in session a"),
            item("session_c", 0, "message_0", "only in session c"),
        ];
        let expected = vec!["message_2", "message_3", "message_1", "message_0"];

        let forward = build_batch(items.clone(), &bounds(8, 4096));
        assert_eq!(ordered_ids(&forward), expected);

        let mut reversed_input = items;
        reversed_input.reverse();
        let reversed = build_batch(reversed_input, &bounds(8, 4096));
        assert_eq!(ordered_ids(&reversed), expected);
        assert_eq!(
            forward, reversed,
            "the same set must produce the same batch"
        );
    }

    /// Blocks the regression where an order-dependent decision - duplicate keeping, deferral or
    /// overlong exclusion - changes the answer when the same set arrives in another order.
    #[test]
    fn the_same_set_produces_the_same_selection_for_every_input_order() {
        let items = vec![
            item("session_1", 0, "message_3", "same words"),
            item("session_1", 1, "message_1", "same words"),
            item("session_1", 2, "message_1", "a repeat"),
            item("session_2", 0, "message_1", "same words"),
            item_with(
                RulesInputItemKind::HumanAnswer,
                "session_1",
                0,
                "message_1",
                "an answer",
            ),
            item("session_1", 3, "message_4", &"L".repeat(40)),
        ];
        let tight = RulesLearningBounds {
            max_items: 3,
            max_total_bytes: 4096,
            max_item_bytes: 16,
        };

        let forward = select_batch(items.clone(), &tight);
        let mut reversed_input = items.clone();
        reversed_input.reverse();
        let reversed = select_batch(reversed_input, &tight);
        let mut rotated = items;
        rotated.rotate_left(3);
        let rotated = select_batch(rotated, &tight);

        assert_eq!(
            forward, reversed,
            "duplicate, deferred and overlong decisions must not depend on input order"
        );
        assert_eq!(forward, rotated);
        assert_eq!(forward.overlong_excluded, 1);
        assert_eq!(forward.batch.counters.duplicates, 1);
        assert_eq!(forward.batch.counters.skipped_budget, 1);
    }

    /// Blocks the regression where one persisted identity can enter a batch twice, whether the
    /// repeat carries the same text or another one.
    #[test]
    fn a_repeated_identity_is_a_duplicate_counted_once() {
        let selection = select_batch(
            vec![
                item("session_1", 0, "message_1", "keep the focused test green"),
                item("session_1", 0, "message_1", "keep the focused test green"),
                item("session_1", 0, "message_1", "a different text under one identity"),
            ],
            &bounds(8, 4096),
        );

        assert_eq!(ordered_ids(&selection.batch), vec!["message_1"]);
        assert_eq!(selection.batch.counters.admitted, 1);
        assert_eq!(
            selection.batch.counters.duplicates, 2,
            "one identity is admitted once, whatever its repeats say"
        );
        assert_eq!(selection.batch.counters.skipped_budget, 0);
        assert!(selection.deferred.is_empty());
        assert_eq!(selection.overlong_excluded, 0);
        assert_eq!(
            selection.batch.items[0].text, "keep the focused test green",
            "the identity-deduped batch must keep the first item whole, not merge the two"
        );
    }

    /// Blocks the regression where identical text is treated as one item: the same sentence in
    /// two Sessions is two independent inputs and both have to reach the batch.
    #[test]
    fn identical_text_in_two_sessions_is_two_items() {
        let selection = select_batch(
            vec![
                item("session_1", 0, "message_1", "always use the shared formatter"),
                item("session_2", 0, "message_1", "always use the shared formatter"),
            ],
            &bounds(8, 4096),
        );

        assert_eq!(ordered_ids(&selection.batch), vec!["message_1", "message_1"]);
        assert_eq!(selection.batch.counters.admitted, 2);
        assert_eq!(
            selection.batch.counters.duplicates, 0,
            "equal text is not a duplicate"
        );
        assert!(selection.deferred.is_empty());
    }

    /// Blocks the regression where a prompt and an answer are collapsed because their persisted
    /// ids collide: they share one id namespace, so only the source code keeps them apart.
    #[test]
    fn a_prompt_and_an_answer_sharing_an_item_id_are_two_batch_items() {
        let selection = select_batch(
            vec![
                item("session_1", 0, "message_1", "always use tabs"),
                answer("session_1", "message_1", "always use tabs"),
            ],
            &bounds(8, 4096),
        );

        assert_eq!(selection.batch.items.len(), 2);
        assert_eq!(selection.batch.counters.admitted, 2);
        assert_eq!(selection.batch.counters.duplicates, 0);
        let kinds: Vec<RulesInputItemKind> =
            selection.batch.items.iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            vec![RulesInputItemKind::HumanAnswer, RulesInputItemKind::HumanPrompt],
            "both sources stay admitted even under one persisted id, in source order"
        );
    }

    /// Blocks the regression where an item that does not fit is dropped instead of deferred, is
    /// counted as scanned, or lands in both the batch and the pending list.
    #[test]
    fn the_byte_budget_defers_whole_items_and_reports_them_pending() {
        let first = item("session_1", 0, "message_1", "0123456789");
        let too_big = item("session_1", 1, "message_2", "AAAAAAAAAAAAAAAA");
        let fits_again = item("session_1", 2, "message_3", "abcdefghij");

        let selection = select_batch(vec![first, too_big, fits_again], &bounds(8, 25));

        assert_eq!(
            ordered_ids(&selection.batch),
            vec!["message_1", "message_3"],
            "an item that does not fit is deferred whole and the next one is still tried"
        );
        assert_eq!(deferred_ids(&selection), vec!["message_2"]);
        assert_eq!(selection.batch.counters.admitted, 2);
        assert_eq!(selection.batch.counters.skipped_budget, 1);
        assert_eq!(
            selection.batch.counters.skipped_budget,
            selection.deferred.len(),
            "the counter is the pending list, not a loose total"
        );
        assert_eq!(selection.overlong_excluded, 0);
        let total: usize = selection
            .batch
            .items
            .iter()
            .map(|item| item.raw_bytes)
            .sum();
        assert!(total <= 25, "the batch must stay inside the byte budget");
        assert!(
            !selection
                .batch
                .items
                .iter()
                .any(|item| item.item_id == "message_2"),
            "a deferred item must not be sent by the same call"
        );
        for item in &selection.batch.items {
            assert_eq!(item.raw_bytes, item.text.len());
            assert!(
                !"AAAAAAAAAAAAAAAA".starts_with(item.text.as_str()),
                "no prefix of the deferred text may be admitted: {}",
                item.text
            );
        }
    }

    /// Blocks the regression where the item count bound silently drops the rest instead of
    /// reporting it as pending.
    #[test]
    fn the_item_count_bound_defers_the_rest() {
        let selection = select_batch(
            vec![
                item("session_1", 0, "message_1", "one"),
                item("session_1", 1, "message_2", "two"),
                item("session_1", 2, "message_3", "three"),
            ],
            &bounds(2, 4096),
        );

        assert_eq!(ordered_ids(&selection.batch), vec!["message_1", "message_2"]);
        assert_eq!(deferred_ids(&selection), vec!["message_3"]);
        assert_eq!(selection.batch.counters.admitted, 2);
        assert_eq!(selection.batch.counters.skipped_budget, 1);
        assert_eq!(selection.overlong_excluded, 0);
    }

    /// Blocks the regression where an item longer than the per-item bound is reported as
    /// deferred, as scanned, or as a shortened prefix: it can never fit any batch, so its
    /// exclusion is terminal and it belongs to its own count alone.
    #[test]
    fn an_overlong_item_is_excluded_whole_and_is_neither_sent_nor_deferred() {
        let overlong_text = "L".repeat(40);
        let selection = select_batch(
            vec![
                item("session_1", 0, "message_1", &overlong_text),
                item("session_1", 1, "message_2", "short"),
            ],
            &RulesLearningBounds {
                max_items: 8,
                max_total_bytes: 4096,
                max_item_bytes: 16,
            },
        );

        assert_eq!(ordered_ids(&selection.batch), vec!["message_2"]);
        assert_eq!(selection.batch.counters.admitted, 1);
        assert_eq!(
            selection.batch.counters.skipped_budget, 0,
            "an overlong item is not deferred"
        );
        assert!(
            selection.deferred.is_empty(),
            "an overlong item must not stay pending: no later call can fit it"
        );
        assert_eq!(selection.overlong_excluded, 1);
        for item in selection.batch.items.iter().chain(selection.deferred.iter()) {
            assert!(
                !overlong_text.starts_with(item.text.as_str()),
                "no prefix of the excluded text may survive: {}",
                item.text
            );
        }
    }

    /// Blocks the regression where an empty or fully refused input still yields a
    /// "send this" batch, and where the empty helper disagrees with the item list.
    #[test]
    fn a_batch_that_selects_nothing_is_empty() {
        let empty = select_batch(Vec::new(), &bounds(8, 4096));
        assert!(empty.is_empty());
        assert_eq!(empty.batch.counters.admitted, 0);
        assert_eq!(empty.batch.counters.duplicates, 0);
        assert_eq!(empty.batch.counters.skipped_budget, 0);
        assert!(empty.deferred.is_empty());
        assert_eq!(empty.overlong_excluded, 0);

        let zero_budget = select_batch(
            vec![item("session_1", 0, "message_1", "one")],
            &bounds(0, 4096),
        );
        assert!(zero_budget.is_empty());
        assert_eq!(zero_budget.batch.counters.skipped_budget, 1);
        assert_eq!(
            deferred_ids(&zero_budget),
            vec!["message_1"],
            "an empty batch does not mean the input was dropped"
        );

        let non_empty = select_batch(
            vec![item("session_1", 0, "message_1", "one")],
            &bounds(8, 4096),
        );
        assert!(!non_empty.is_empty());
    }

    /// Blocks the regression where the batch layer starts remembering what it already sent,
    /// which would turn one bounded batch into a dedup window that hides later input.
    #[test]
    fn the_batch_layer_remembers_nothing_between_calls() {
        let one = vec![item("session_1", 0, "message_1", "keep the focused test green")];

        let first = select_batch(one.clone(), &bounds(8, 4096));
        let second = select_batch(one, &bounds(8, 4096));

        assert_eq!(
            first, second,
            "two calls over one input must answer the same, so no state survives a call"
        );
        assert_eq!(first.batch.counters.admitted, 1);
        assert_eq!(second.batch.counters.duplicates, 0);
    }

    /// Blocks the regression where the batch layer starts performing IO, reading a clock or
    /// exposing a public item.
    #[test]
    fn the_batch_layer_stays_pure_and_crate_internal() {
        let source = include_str!("rules_batch.rs");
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
                "the batch layer must not reach {forbidden}"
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
