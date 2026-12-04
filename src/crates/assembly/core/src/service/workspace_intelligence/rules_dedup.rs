//! Semantic dedup of the rules a generation proposed against the rules already in effect.
//!
//! # What this layer is
//!
//! A proposal can restate a rule the scope already follows, in the same words or in other words.
//! This module asks one model, once, what each new proposal is relative to the rules that are
//! effective right now, and hands the answer back as one verdict per proposal. It decides nothing:
//! a verdict is appended to the candidate store's log and folded there, and no verdict approves,
//! rejects, injects or projects anything.
//!
//! # What it carries, and what it never carries
//!
//! The request holds the new candidates' *rule text and ids* and the effective rules' *rule text and
//! ids*, plus the explicit model reference. It holds no user prompt, no answer, no question text, no
//! Session identity, no path and no pending candidate that is not itself under review: a proposal a
//! human has not decided is not context for classifying another one.
//!
//! # One attempt, one model
//!
//! [`ExplicitWorkspaceModelDedup`] resolves the same explicit reference a generation uses and sends
//! exactly one request through the same seam: no default slot, no fallback model, no retry. A reply
//! that does not satisfy the documented document is [`DedupError::UnusableReply`] and changes
//! nothing - it is never repaired, never partially applied and never read as "everything is unique".

use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
    DedupIncrement, DedupVerdict,
};

use super::mode::WorkspaceModelRef;
use super::rules_model::{acquire_explicit_rules_model, send_rules_request, RulesModelRefusal};
use super::rules_request::RulesPrompt;

/// Schema tag a dedup reply must carry.
pub(crate) const DEDUP_REPLY_SCHEMA: &str = "rules_semantic_dedup_v1";

/// Most proposals one classification may cover.
pub(crate) const MAX_DEDUP_CANDIDATES: usize = 64;

/// Most effective rules one classification may be given as context.
pub(crate) const MAX_DEDUP_EFFECTIVE: usize = 256;

/// The instruction one classification is sent with.
pub(crate) const DEDUP_SYSTEM_PROMPT: &str = "You compare proposed workspace rules with the rules already in effect. \
Answer with one JSON object only, no prose and no code fence: {\"schema\":\"rules_semantic_dedup_v1\",\
\"verdicts\":[{\"candidate_id\":string,\"verdict\":\"unique\"|\"duplicate_of\"|\"equivalent_to\"|\
\"conflicts_with\",\"target_ids\":[string]}]}. Give exactly one verdict for every id in new_candidates. \
Use \"unique\" when no effective rule says the same thing, \"duplicate_of\" when one effective rule says \
the same thing, \"equivalent_to\" when one effective rule says the same thing in other words, and \
\"conflicts_with\" when the proposal contradicts rules that are effective. \"target_ids\" is empty for \
\"unique\", holds exactly one id for \"duplicate_of\" and \"equivalent_to\", and one or more ids for \
\"conflicts_with\". Never cite an id that is not in the request.";

/// One rule a classification may talk about: an id and the statement it carries.
///
/// The text is the only content that leaves this process, and it is the rule itself - derived model
/// output about the user's input - never the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DedupRule {
    /// Candidate the statement came from.
    pub(crate) candidate_id: String,
    /// The statement, verbatim.
    pub(crate) rule_text: String,
}

/// One classification request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DedupRequest {
    /// The explicit model reference the classification runs under.
    pub(crate) model_id: String,
    /// The proposals under review, in recording order.
    pub(crate) candidates: Vec<DedupRule>,
    /// The rules that are effective right now, in recording order.
    pub(crate) effective: Vec<DedupRule>,
}

impl DedupRequest {
    /// Every id this request names, proposals and effective rules together.
    ///
    /// A verdict may only cite one of these; anything else is a reply about a rule the classifier
    /// was never given.
    pub(crate) fn known_ids(&self) -> Vec<&str> {
        self.candidates
            .iter()
            .chain(self.effective.iter())
            .map(|rule| rule.candidate_id.as_str())
            .collect()
    }
}

/// The verdicts one classification settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DedupVerdicts {
    /// One verdict per proposal the request named.
    pub(crate) increments: Vec<DedupIncrement>,
}

/// Why a classification could not be performed.
///
/// Every variant is a refusal of the attempt itself: none of them is turned into "everything is
/// unique", and the caller records no verdict for a failed classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DedupError {
    /// The explicit reference does not name exactly one enabled model.
    ModelUnresolvable,
    /// The provider failed or refused the request.
    Provider,
    /// The request timed out.
    Timeout,
    /// The request was cancelled before it answered.
    Cancelled,
    /// The reply does not satisfy the documented document.
    UnusableReply,
}

impl DedupError {
    /// Stable machine-readable code, safe for logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::ModelUnresolvable => "model_unresolvable",
            Self::Provider => "provider_failed",
            Self::Timeout => "generation_timeout",
            Self::Cancelled => "generation_cancelled",
            Self::UnusableReply => "unusable_reply",
        }
    }
}

impl From<RulesModelRefusal> for DedupError {
    fn from(refusal: RulesModelRefusal) -> Self {
        match refusal {
            RulesModelRefusal::ReferenceMissing => Self::ModelUnresolvable,
            RulesModelRefusal::ReferenceUnresolvable => Self::ModelUnresolvable,
            RulesModelRefusal::ClientUnavailable => Self::ModelUnresolvable,
            RulesModelRefusal::RequestFailed => Self::Provider,
        }
    }
}

/// One way to classify a batch of proposals.
///
/// The seam exists so a host slice can drive the whole gate against a deterministic double while the
/// real classifier keeps the one-attempt policy of the model seam behind it.
#[async_trait::async_trait]
pub(crate) trait RulesSemanticDedup: Send + Sync {
    /// Classifies every proposal of one request, or refuses the attempt.
    async fn classify(&self, request: DedupRequest) -> Result<DedupVerdicts, DedupError>;
}

/// The classifier that calls the workspace's own configured model.
pub(crate) struct ExplicitWorkspaceModelDedup {
    reference: WorkspaceModelRef,
}

impl ExplicitWorkspaceModelDedup {
    /// Binds a classifier to one explicit reference.
    ///
    /// Binding performs no read and no model call: the reference is resolved on every
    /// [`RulesSemanticDedup::classify`], so a model deleted after this call still refuses.
    pub(crate) fn new(reference: WorkspaceModelRef) -> Self {
        Self { reference }
    }
}

#[async_trait::async_trait]
impl RulesSemanticDedup for ExplicitWorkspaceModelDedup {
    async fn classify(&self, request: DedupRequest) -> Result<DedupVerdicts, DedupError> {
        let prompt = build_dedup_prompt(&request);
        let binding = acquire_explicit_rules_model(&self.reference)
            .await
            .map_err(DedupError::from)?;
        let response = send_rules_request(&binding, &prompt)
            .await
            .map_err(DedupError::from)?;
        parse_dedup_reply(&response.response.raw_text, &request)
    }
}

/// One classifier under one deadline.
///
/// A classification is a model call, and a caller that awaits it holds whatever admission it took
/// while it waits. A classifier that never answers would therefore hold a caller forever. This
/// wrapper bounds the call with the deadline its owner states, and a call that elapses answers
/// [`DedupError::Timeout`] - the same code the pass reports - so the caller records nothing and
/// applies nothing instead of waiting.
pub(crate) struct DeadlineDedup<'a> {
    inner: &'a dyn RulesSemanticDedup,
    deadline: std::time::Duration,
}

impl<'a> DeadlineDedup<'a> {
    /// Bounds one classifier with one deadline.
    pub(crate) fn new(inner: &'a dyn RulesSemanticDedup, deadline: std::time::Duration) -> Self {
        Self { inner, deadline }
    }
}

#[async_trait::async_trait]
impl RulesSemanticDedup for DeadlineDedup<'_> {
    async fn classify(&self, request: DedupRequest) -> Result<DedupVerdicts, DedupError> {
        match tokio::time::timeout(self.deadline, self.inner.classify(request)).await {
            Ok(result) => result,
            // Elapsed: the attempt is abandoned and reported, never retried.
            Err(_) => Err(DedupError::Timeout),
        }
    }
}

/// Builds the one request a classification sends.
///
/// The payload is JSON so the model has no field order to guess, and it carries ids and statements
/// only: no user text, no Session, no provenance, no pending proposal.
pub(crate) fn build_dedup_prompt(request: &DedupRequest) -> RulesPrompt {
    let candidates: Vec<serde_json::Value> = request
        .candidates
        .iter()
        .map(|rule| {
            serde_json::json!({
                "candidate_id": rule.candidate_id,
                "rule_text": rule.rule_text,
            })
        })
        .collect();
    let effective: Vec<serde_json::Value> = request
        .effective
        .iter()
        .map(|rule| {
            serde_json::json!({
                "candidate_id": rule.candidate_id,
                "rule_text": rule.rule_text,
            })
        })
        .collect();
    let user = serde_json::json!({
        "schema": DEDUP_REPLY_SCHEMA,
        "new_candidates": candidates,
        "effective_rules": effective,
    });
    RulesPrompt {
        system: DEDUP_SYSTEM_PROMPT.to_owned(),
        user: user.to_string(),
    }
}

/// The documented document, as parsed.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDedupDocument {
    schema: String,
    verdicts: Vec<RawDedupVerdict>,
}

/// One documented verdict object, as parsed.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDedupVerdict {
    candidate_id: String,
    verdict: String,
    #[serde(default)]
    target_ids: Vec<String>,
}

/// Parses one reply into the verdicts of the request it answers, or refuses the whole attempt.
///
/// The order of the checks is fixed, so one body always gets one answer:
///
/// 1. the body must be a JSON object of the documented shape, with no undocumented field
///    ([`DedupError::UnusableReply`]);
/// 2. `schema` must be [`DEDUP_REPLY_SCHEMA`];
/// 3. every proposal of the request must carry exactly one verdict, and no verdict may name anything
///    else - an id the request did not carry is a claim about a rule the classifier never saw;
/// 4. each verdict must be one of the four and its target list must fit it: empty for `unique`,
///    exactly one for `duplicate_of` and `equivalent_to`, at least one for `conflicts_with`;
/// 5. every target must be an id the request carried.
///
/// A body that fails any of them yields no verdict at all: a partial classification is not a
/// classification, and the caller appends nothing.
pub(crate) fn parse_dedup_reply(
    raw_text: &str,
    request: &DedupRequest,
) -> Result<DedupVerdicts, DedupError> {
    let document: RawDedupDocument =
        serde_json::from_str(raw_text).map_err(|_| DedupError::UnusableReply)?;
    if document.schema != DEDUP_REPLY_SCHEMA {
        return Err(DedupError::UnusableReply);
    }
    let known = request.known_ids();
    let mut increments: Vec<DedupIncrement> = Vec::new();
    for entry in &document.verdicts {
        if !known.contains(&entry.candidate_id.as_str()) {
            return Err(DedupError::UnusableReply);
        }
        if increments
            .iter()
            .any(|increment| increment.candidate_id == entry.candidate_id)
        {
            return Err(DedupError::UnusableReply);
        }
        let verdict = match entry.verdict.as_str() {
            "unique" if entry.target_ids.is_empty() => DedupVerdict::Unique,
            "duplicate_of" if entry.target_ids.len() == 1 => {
                DedupVerdict::DuplicateOf(entry.target_ids[0].clone())
            }
            "equivalent_to" if entry.target_ids.len() == 1 => {
                DedupVerdict::EquivalentTo(entry.target_ids[0].clone())
            }
            "conflicts_with" if !entry.target_ids.is_empty() => {
                DedupVerdict::ConflictsWith(entry.target_ids.clone())
            }
            _ => return Err(DedupError::UnusableReply),
        };
        if verdict
            .target_ids()
            .iter()
            .any(|target| !known.contains(target))
        {
            return Err(DedupError::UnusableReply);
        }
        increments.push(DedupIncrement {
            candidate_id: entry.candidate_id.clone(),
            verdict,
        });
    }
    if request
        .candidates
        .iter()
        .any(|rule| !increments.iter().any(|increment| increment.candidate_id == rule.candidate_id))
    {
        return Err(DedupError::UnusableReply);
    }
    Ok(DedupVerdicts { increments })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(candidate_id: &str, rule_text: &str) -> DedupRule {
        DedupRule {
            candidate_id: candidate_id.to_string(),
            rule_text: rule_text.to_string(),
        }
    }

    fn request() -> DedupRequest {
        DedupRequest {
            model_id: "model-1".to_string(),
            candidates: vec![
                rule("cand-new-1", "run the focused test first"),
                rule("cand-new-2", "never rewrite a whole file"),
            ],
            effective: vec![rule("cand-old-1", "run the focused test before the suite")],
        }
    }

    fn reply(verdicts: serde_json::Value) -> String {
        serde_json::json!({ "schema": DEDUP_REPLY_SCHEMA, "verdicts": verdicts }).to_string()
    }

    fn parsed(raw: &str) -> Result<Vec<DedupIncrement>, DedupError> {
        parse_dedup_reply(raw, &request()).map(|verdicts| verdicts.increments)
    }

    /// Blocks a reply being read as verdicts it does not carry: the documented document parses into
    /// exactly one increment per proposal, with the vocabulary the store persists.
    #[test]
    fn a_documented_reply_parses_into_one_verdict_per_proposal() {
        let raw = reply(serde_json::json!([
            { "candidate_id": "cand-new-1", "verdict": "duplicate_of", "target_ids": ["cand-old-1"] },
            { "candidate_id": "cand-new-2", "verdict": "unique" },
        ]));
        assert_eq!(
            parsed(&raw).expect("the documented reply parses"),
            vec![
                DedupIncrement {
                    candidate_id: "cand-new-1".to_string(),
                    verdict: DedupVerdict::DuplicateOf("cand-old-1".to_string()),
                },
                DedupIncrement {
                    candidate_id: "cand-new-2".to_string(),
                    verdict: DedupVerdict::Unique,
                },
            ]
        );
    }

    /// Blocks every way a reply can be about something the request never said, and every way it can
    /// be incomplete: each is an unusable reply and yields no verdict at all.
    #[test]
    fn a_reply_that_does_not_answer_the_request_is_unusable() {
        let cases = [
            // A verdict about an id the request never carried.
            reply(serde_json::json!([
                { "candidate_id": "cand-new-1", "verdict": "duplicate_of", "target_ids": ["cand-x"] },
                { "candidate_id": "cand-new-2", "verdict": "unique" },
            ])),
            // One proposal left without a verdict.
            reply(serde_json::json!([
                { "candidate_id": "cand-new-1", "verdict": "unique" },
            ])),
            // One proposal answered twice.
            reply(serde_json::json!([
                { "candidate_id": "cand-new-1", "verdict": "unique" },
                { "candidate_id": "cand-new-1", "verdict": "unique" },
                { "candidate_id": "cand-new-2", "verdict": "unique" },
            ])),
            // A duplicated verdict cannot name a rule.
            reply(serde_json::json!([
                { "candidate_id": "cand-new-1", "verdict": "unique", "target_ids": ["cand-old-1"] },
                { "candidate_id": "cand-new-2", "verdict": "unique" },
            ])),
            // A conflict with nothing to conflict with.
            reply(serde_json::json!([
                { "candidate_id": "cand-new-1", "verdict": "conflicts_with" },
                { "candidate_id": "cand-new-2", "verdict": "unique" },
            ])),
            // A verdict outside the documented vocabulary.
            reply(serde_json::json!([
                { "candidate_id": "cand-new-1", "verdict": "probably_fine" },
                { "candidate_id": "cand-new-2", "verdict": "unique" },
            ])),
        ];
        for raw in cases {
            assert_eq!(
                parsed(&raw),
                Err(DedupError::UnusableReply),
                "the reply must be refused whole: {raw}"
            );
        }

        // A body outside the documented document, a wrong schema tag and an unknown field are
        // refused the same way: a chatty reply is never repaired into a classification.
        for raw in [
            "Here is what I think: everything is unique.".to_string(),
            serde_json::json!({ "schema": "other", "verdicts": [] }).to_string(),
            serde_json::json!({
                "schema": DEDUP_REPLY_SCHEMA,
                "verdicts": [
                    { "candidate_id": "cand-new-1", "verdict": "unique", "confidence": 0.9 },
                    { "candidate_id": "cand-new-2", "verdict": "unique" },
                ],
            })
            .to_string(),
        ] {
            assert_eq!(parsed(&raw), Err(DedupError::UnusableReply), "{raw}");
        }
    }

    /// Blocks the request carrying more than it was given: the payload holds ids and statements
    /// only, so no user text, no Session and no provenance can reach the model through this seam.
    #[test]
    fn the_request_payload_carries_ids_and_statements_only() {
        let prompt = build_dedup_prompt(&request());
        assert_eq!(prompt.system, DEDUP_SYSTEM_PROMPT);
        let payload: serde_json::Value =
            serde_json::from_str(&prompt.user).expect("the payload is JSON");
        let mut fields: Vec<&str> = payload
            .as_object()
            .expect("the payload is an object")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort();
        assert_eq!(fields, vec!["effective_rules", "new_candidates", "schema"]);
        let candidate = &payload["new_candidates"][0];
        let mut candidate_fields: Vec<&str> = candidate
            .as_object()
            .expect("a candidate is an object")
            .keys()
            .map(String::as_str)
            .collect();
        candidate_fields.sort();
        assert_eq!(candidate_fields, vec!["candidate_id", "rule_text"]);
        assert_eq!(
            payload["effective_rules"][0]["candidate_id"],
            serde_json::json!("cand-old-1")
        );
    }
}
