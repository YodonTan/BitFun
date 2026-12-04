//! The explicit workspace model seam for one rules generation.
//!
//! # One model, named by the workspace itself
//!
//! A rules generation runs on the model the workspace's own control record names and on
//! nothing else. [`acquire_explicit_rules_model`] re-reads the model library at call time,
//! re-checks that the stored reference still points at exactly one enabled model, and only then
//! asks the client factory for that model's client. It reads no default model slot, no primary
//! or fast selector, no session model and no agent mapping, and it never substitutes another
//! model: a reference that no longer resolves refuses the generation instead of running on a
//! model the user did not choose. The reference string is passed through verbatim and never
//! rewritten, so a refusal and a success both name the same value.
//!
//! The re-resolution is deliberate and is not a formality: the reference string on disk does
//! not change when its model is deleted, disabled or duplicated, so a check made when the
//! generator was built would keep sending to a model that is no longer there.
//!
//! The reference is also refused when it is not an explicit model id: the shared selector
//! vocabulary classifies `primary`, `fast` and `default` as default slots, and a padded
//! spelling would be trimmed on the way to the client factory. Both spellings are refused here
//! rather than handed on, because the factory applies its own rules to whatever it is given and
//! a generation must never run on a model the workspace did not name.
//!
//! # One attempt, no retry loop
//!
//! [`send_rules_request`] makes exactly one attempt through the aggregate entry point that
//! performs one provider call, with no tool definitions so the request offers no tool the model
//! could call. It keeps no retry loop, no backoff and no second attempt: a failed attempt is one
//! refusal, and the caller owns pacing. Queueing, timeout and cancellation belong to the host
//! slice.
//!
//! # Structured output is requested, then checked afterwards
//!
//! The one-attempt aggregate entry point takes no structured output body, so this module cannot
//! ask a provider to constrain its reply to a JSON schema. The document shape is therefore
//! requested by [`super::rules_request::RULES_GENERATION_SYSTEM_PROMPT`] and enforced
//! afterwards by [`super::rules_candidates::validate_rules_output`], which refuses a reply that
//! is not the documented document. That trade-off is deliberate: one attempt plus an explicit
//! post-check instead of the retrying entry point that accepts a request body. A provider that
//! answers with prose costs one refusal and never a silent acceptance.
//!
//! # Content never reaches a log line
//!
//! The prompt and the reply carry the user's own words. This module writes no log line at all:
//! neither the prompt, the reply, nor the reference is reported, so a failure is reported only
//! through the typed refusal.

use std::sync::Arc;

use openbitfun_ai_adapters::{
    classify_model_selector, AIClient, GeminiResponse, ModelSelectorKind,
};

use crate::infrastructure::ai::get_global_ai_client_factory;
use crate::service::config::get_global_config_service;
use crate::service::config::types::AIConfig;
use crate::util::types::Message;

use super::mode::{WorkspaceModelRef, WorkspaceModelResolution};
use super::model_resolver::resolve_workspace_model_reference;
use super::rules_candidates::RulesGenerationRaw;
use super::rules_request::RulesPrompt;

/// One acquired client, bound to the exact reference it was acquired for.
pub(crate) struct RulesModelBinding {
    /// The reference this binding was acquired for, verbatim.
    pub(crate) model_id: String,
    /// The client of that exact model.
    client: Arc<AIClient>,
}

/// The assistant text of one attempt, still unparsed.
pub(crate) struct RulesModelResponse {
    /// The assistant text as the provider returned it.
    pub(crate) response: RulesGenerationRaw,
}

/// Why no usable reply was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RulesModelRefusal {
    /// The workspace has no configured model reference at all.
    ///
    /// [`acquire_explicit_rules_model`] takes a reference value, so this value is unreachable
    /// there; it is the answer a host slice gives before it builds a generator, and it exists so
    /// "no model is configured" is not reported as "the configured model is broken".
    ReferenceMissing,
    /// The reference does not resolve to one enabled model in the library read now, or the
    /// library could not be read at all.
    ReferenceUnresolvable,
    /// The client factory could not hand back a client for that model.
    ClientUnavailable,
    /// The one attempt failed, or it returned no assistant text.
    RequestFailed,
}

impl RulesModelRefusal {
    /// Stable machine-readable code for counters, logs and diagnostics.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::ReferenceMissing => "reference_missing",
            Self::ReferenceUnresolvable => "reference_unresolvable",
            Self::ClientUnavailable => "client_unavailable",
            Self::RequestFailed => "request_failed",
        }
    }
}

/// Resolves one explicit reference against one already loaded library.
///
/// This is the whole admission rule of this module and it is pure, so the decision can be
/// exercised without a global service. Three facts have to hold:
///
/// 1. the reference must be an explicit model id. The shared selector vocabulary classifies
///    empty, `default` and `primary` as the primary slot and `fast` as the fast slot, and the
///    client factory applies that classification to whatever it is handed. A workspace model
///    reference spelled like a slot keyword would therefore be answered with the slot's model,
///    which is the fallback this module forbids, so it is unresolvable here even when a model
///    happens to carry that literal id;
/// 2. the reference must be spelled exactly as it will be passed on, because the factory trims
///    what it is given: a padded spelling could bind a different model id than the verified one;
/// 3. the library must name exactly one enabled model with this id. An absent library, a
///    disabled model, a deleted model and an ambiguous duplicate id are all unresolvable. A
///    blank reference cannot reach here at all, because [`WorkspaceModelRef::parse`] refuses one.
pub(crate) fn resolve_explicit_rules_model(
    library: Option<&AIConfig>,
    reference: &WorkspaceModelRef,
) -> Result<(), RulesModelRefusal> {
    let raw = reference.as_str();
    if raw != raw.trim() || !matches!(classify_model_selector(raw), ModelSelectorKind::Explicit(_))
    {
        return Err(RulesModelRefusal::ReferenceUnresolvable);
    }
    if resolve_workspace_model_reference(library, reference) == WorkspaceModelResolution::Resolved
    {
        Ok(())
    } else {
        Err(RulesModelRefusal::ReferenceUnresolvable)
    }
}

/// Reads the model library this host can see.
///
/// A configuration service that is not initialized, or a configuration read that fails, is an
/// unreadable library: the generation is refused rather than resolved by accident. That is the
/// meaning [`super::model_resolver`] already gives an absent library, so both layers agree.
async fn load_rules_model_library() -> Result<AIConfig, RulesModelRefusal> {
    let config_service = get_global_config_service()
        .await
        .map_err(|_| RulesModelRefusal::ReferenceUnresolvable)?;
    config_service
        .get_effective_ai_config()
        .await
        .map_err(|_| RulesModelRefusal::ReferenceUnresolvable)
}

/// Resolves one explicit reference against the library this host can see right now.
///
/// It is [`acquire_explicit_rules_model`] without the client factory: a caller that only has to
/// decide whether the reference still names exactly one enabled model (a scan pass that must refuse
/// *before* it freezes anything) asks this, and a caller that is about to send asks the acquiring
/// entry point. Both read the same library through the same resolution rule, so the two answers
/// cannot disagree.
pub(crate) async fn resolve_rules_model_reference(
    reference: &WorkspaceModelRef,
) -> Result<(), RulesModelRefusal> {
    let library = load_rules_model_library().await?;
    resolve_explicit_rules_model(Some(&library), reference)
}

/// Acquires the client of the workspace's own explicitly configured model.
///
/// The order is fixed: the library is read first, the reference is re-resolved against it, and
/// only a resolved reference is handed to the client factory. A reference that stopped
/// resolving therefore never reaches the factory, which is what keeps a disabled model from
/// being replaced by whatever the factory would resolve instead.
pub(crate) async fn acquire_explicit_rules_model(
    reference: &WorkspaceModelRef,
) -> Result<RulesModelBinding, RulesModelRefusal> {
    let library = load_rules_model_library().await?;
    resolve_explicit_rules_model(Some(&library), reference)?;
    let factory = get_global_ai_client_factory()
        .await
        .map_err(|_| RulesModelRefusal::ClientUnavailable)?;
    let client = factory
        .get_client_resolved(reference.as_str())
        .await
        .map_err(|_| RulesModelRefusal::ClientUnavailable)?;
    Ok(RulesModelBinding {
        model_id: reference.as_str().to_owned(),
        client,
    })
}

/// Sends the one request of a generation and hands back the unparsed reply.
///
/// Exactly one attempt: the aggregate entry point below performs one provider call and this
/// function neither repeats it nor repairs its answer.
pub(crate) async fn send_rules_request(
    binding: &RulesModelBinding,
    prompt: &RulesPrompt,
) -> Result<RulesModelResponse, RulesModelRefusal> {
    let response = binding
        .client
        .send_message_once_with_trace_and_request_context(
            vec![
                Message::system(prompt.system.clone()),
                Message::user(prompt.user.clone()),
            ],
            // No tool definitions, so the request offers the model nothing to call.
            None,
            None,
            None,
        )
        .await
        .map_err(|_| RulesModelRefusal::RequestFailed)?;
    Ok(RulesModelResponse {
        response: project_assistant_text(&response)?,
    })
}

/// Projects one aggregate response onto the raw candidate text.
///
/// The body is carried exactly as it was returned. A fenced, prefixed or otherwise chatty reply
/// is preserved here and refused by validation, because stripping a fence at this layer would
/// silently accept a document the model was told not to produce. Only an absent body is a
/// failure of the attempt itself.
pub(crate) fn project_assistant_text(
    response: &GeminiResponse,
) -> Result<RulesGenerationRaw, RulesModelRefusal> {
    if response.text.trim().is_empty() {
        return Err(RulesModelRefusal::RequestFailed);
    }
    Ok(RulesGenerationRaw {
        raw_text: response.text.clone(),
    })
}

/// One way to obtain candidate text for one prompt.
///
/// The seam exists so a host slice can drive the whole chain against a deterministic double
/// while the real generator keeps the one-attempt policy of [`send_rules_request`].
#[async_trait::async_trait]
pub(crate) trait RulesCandidateGenerator: Send + Sync {
    /// Produces the raw candidate text for one prompt, or refuses.
    async fn generate(&self, prompt: &RulesPrompt) -> Result<RulesGenerationRaw, RulesModelRefusal>;
}

/// The generator that acquires and calls the workspace's own configured model.
pub(crate) struct ExplicitWorkspaceModelGenerator {
    reference: WorkspaceModelRef,
}

impl ExplicitWorkspaceModelGenerator {
    /// Binds a generator to one explicit reference.
    ///
    /// Binding performs no read and no model call: the reference is re-resolved on every
    /// [`RulesCandidateGenerator::generate`], so a model deleted after this call still refuses.
    pub(crate) fn new(reference: WorkspaceModelRef) -> Self {
        Self { reference }
    }

    /// The reference this generator was bound to, verbatim.
    pub(crate) fn reference(&self) -> &WorkspaceModelRef {
        &self.reference
    }
}

#[async_trait::async_trait]
impl RulesCandidateGenerator for ExplicitWorkspaceModelGenerator {
    async fn generate(
        &self,
        prompt: &RulesPrompt,
    ) -> Result<RulesGenerationRaw, RulesModelRefusal> {
        let binding = acquire_explicit_rules_model(&self.reference).await?;
        let response = send_rules_request(&binding, prompt).await?;
        Ok(response.response)
    }
}

/// A deterministic generator for tests that must not reach a network or a global service.
///
/// It reads no global state, performs no IO and answers every call with exactly the canned
/// value it was built with, so two runs of one test produce the same chain.
#[cfg(any(test, feature = "test-support"))]
pub(crate) struct FakeRulesCandidateGenerator {
    canned: Result<RulesGenerationRaw, RulesModelRefusal>,
    calls: std::sync::atomic::AtomicUsize,
}

#[cfg(any(test, feature = "test-support"))]
impl FakeRulesCandidateGenerator {
    /// Answers every call with this text.
    pub(crate) fn returning(raw_text: impl Into<String>) -> Self {
        Self {
            canned: Ok(RulesGenerationRaw {
                raw_text: raw_text.into(),
            }),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Refuses every call with this value.
    pub(crate) fn refusing(refusal: RulesModelRefusal) -> Self {
        Self {
            canned: Err(refusal),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// How many calls this double has answered.
    pub(crate) fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(any(test, feature = "test-support"))]
#[async_trait::async_trait]
impl RulesCandidateGenerator for FakeRulesCandidateGenerator {
    async fn generate(
        &self,
        _prompt: &RulesPrompt,
    ) -> Result<RulesGenerationRaw, RulesModelRefusal> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.canned.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::config::types::AIModelConfig;
    use crate::service::workspace_intelligence::rules_request::RULES_GENERATION_SYSTEM_PROMPT;

    const REFERENCE: &str = "workspace-model-a";

    fn reference(raw: &str) -> WorkspaceModelRef {
        WorkspaceModelRef::parse(raw).expect("the fixture reference is not blank")
    }

    fn model(id: &str, enabled: bool) -> AIModelConfig {
        AIModelConfig {
            id: id.to_owned(),
            name: id.to_owned(),
            enabled,
            ..Default::default()
        }
    }

    fn library(models: Vec<AIModelConfig>) -> AIConfig {
        AIConfig {
            models,
            ..Default::default()
        }
    }

    fn response(text: &str) -> GeminiResponse {
        GeminiResponse {
            text: text.to_owned(),
            reasoning_content: None,
            tool_calls: None,
            usage: None,
            finish_reason: None,
            provider_metadata: None,
        }
    }

    fn prompt() -> RulesPrompt {
        RulesPrompt {
            system: RULES_GENERATION_SYSTEM_PROMPT.to_owned(),
            user: r#"{"schema":"rules_generation_request_v1","items":[],"conflict_targets":[]}"#
                .to_owned(),
        }
    }

    /// Blocks the regression where an unknown reference is resolved by a fallback, or where an
    /// unreadable library panics instead of refusing.
    ///
    /// The reference below is deliberately one no configuration contains, so the assertion holds
    /// in both process states this test can observe: with no global configuration service the
    /// library read fails and the generation refuses, and with an initialized service the
    /// reference is not in that library and the generation refuses for the same reason. What is
    /// pinned is that neither path panics and neither reaches a client.
    #[tokio::test]
    async fn an_unknown_reference_is_refused_without_a_usable_library() {
        let refusal = acquire_explicit_rules_model(&reference(
            "rules-generation-model-that-no-library-configures",
        ))
        .await
        .err()
        .expect("an unknown reference must be refused");

        assert_eq!(refusal, RulesModelRefusal::ReferenceUnresolvable);
        assert_eq!(refusal.code(), "reference_unresolvable");
    }

    /// Blocks the regression where the explicit reference is resolved through a default slot, a
    /// selector keyword, a disabled model or a duplicate id, any of which would run a generation
    /// on a model the user did not name.
    #[test]
    fn the_explicit_reference_is_resolved_against_the_library_and_nothing_else() {
        assert_eq!(
            resolve_explicit_rules_model(None, &reference(REFERENCE)),
            Err(RulesModelRefusal::ReferenceUnresolvable),
            "an unreadable library resolves nothing"
        );
        assert_eq!(
            resolve_explicit_rules_model(
                Some(&library(vec![model(REFERENCE, false)])),
                &reference(REFERENCE)
            ),
            Err(RulesModelRefusal::ReferenceUnresolvable),
            "a disabled model is not usable"
        );
        assert_eq!(
            resolve_explicit_rules_model(
                Some(&library(vec![
                    model(REFERENCE, true),
                    model(REFERENCE, true)
                ])),
                &reference(REFERENCE)
            ),
            Err(RulesModelRefusal::ReferenceUnresolvable),
            "an ambiguous duplicate id is not usable"
        );

        let mut with_defaults = library(vec![model("other-model", true)]);
        with_defaults.default_models.primary = Some("other-model".to_owned());
        with_defaults.default_models.fast = Some("other-model".to_owned());
        for selector in ["primary", "fast", REFERENCE] {
            assert_eq!(
                resolve_explicit_rules_model(Some(&with_defaults), &reference(selector)),
                Err(RulesModelRefusal::ReferenceUnresolvable),
                "reference {selector:?} must not be resolved through a default slot"
            );
        }

        assert_eq!(
            resolve_explicit_rules_model(
                Some(&library(vec![model(REFERENCE, true), model("other-model", true)])),
                &reference(REFERENCE)
            ),
            Ok(()),
            "one enabled model with this exact id resolves"
        );
    }

    /// Blocks the regression where a reference spelled like a default-slot keyword, or one whose
    /// spelling the factory would trim, is handed on: the factory classifies that spelling as a
    /// slot and would run the generation on a model the workspace never named.
    #[test]
    fn a_reference_that_is_not_an_explicit_model_id_is_refused() {
        let models = library(vec![
            model("primary", true),
            model("fast", true),
            model("default", true),
            model(REFERENCE, true),
        ]);

        for spelling in ["primary", "fast", "default"] {
            let reference = reference(spelling);
            assert_eq!(
                resolve_explicit_rules_model(Some(&models), &reference),
                Err(RulesModelRefusal::ReferenceUnresolvable),
                "reference {spelling:?} names a default slot, not an explicit model"
            );
        }

        let padded = WorkspaceModelRef::parse(" workspace-model-a ").expect("not blank");
        assert_eq!(
            resolve_explicit_rules_model(Some(&models), &padded),
            Err(RulesModelRefusal::ReferenceUnresolvable),
            "a padded spelling would be trimmed by the factory and could bind another model"
        );

        assert_eq!(
            resolve_explicit_rules_model(Some(&models), &reference(REFERENCE)),
            Ok(()),
            "a plain explicit id still resolves"
        );
    }

    /// Blocks the regression where an absent assistant text is treated as an empty candidate
    /// document, which would look like "the model had nothing to store".
    #[test]
    fn an_absent_assistant_text_is_a_request_failure() {
        for text in ["", "   ", "\n\t "] {
            assert_eq!(
                project_assistant_text(&response(text)),
                Err(RulesModelRefusal::RequestFailed),
                "reply {text:?} carries no body"
            );
        }
    }

    /// Blocks the regression where the reply body is trimmed or repaired before validation, so
    /// that a fenced or prefixed reply could be accepted by accident.
    #[test]
    fn the_reply_body_is_projected_verbatim() {
        let body = "  ```json\n{\"schema\":\"rules_generation_candidates_v1\",\"rules\":[]}\n```  ";
        let raw = project_assistant_text(&response(body)).expect("the body is present");
        assert_eq!(raw.raw_text, body);
        assert_eq!(raw.raw_text.as_bytes(), body.as_bytes());

        let plain = r#"{"schema":"rules_generation_candidates_v1","rules":[]}"#;
        assert_eq!(
            project_assistant_text(&response(plain))
                .expect("the body is present")
                .raw_text,
            plain
        );
    }

    /// Blocks the regression where a test double stops being deterministic, or where it starts
    /// reaching a global service.
    #[tokio::test]
    async fn the_fake_generator_answers_deterministically() {
        let generator = FakeRulesCandidateGenerator::returning("canned reply");
        let first = generator.generate(&prompt()).await;
        let second = generator.generate(&prompt()).await;
        assert_eq!(first, second);
        assert_eq!(
            first.expect("the double answers").raw_text,
            "canned reply".to_owned()
        );
        assert_eq!(generator.calls(), 2);

        let refusing = FakeRulesCandidateGenerator::refusing(RulesModelRefusal::RequestFailed);
        for _ in 0..3 {
            assert_eq!(
                refusing.generate(&prompt()).await,
                Err(RulesModelRefusal::RequestFailed)
            );
        }
    }

    /// Blocks the regression where the generator acquires a different model, retries, or starts
    /// reporting the prompt, the reply or the reference to a log.
    #[test]
    fn the_model_layer_keeps_one_attempt_and_one_explicit_model() {
        let source = include_str!("rules_model.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        assert_eq!(
            production
                .matches("send_message_once_with_trace_and_request_context")
                .count(),
            1,
            "the one attempt entry point is the only call site"
        );
        for forbidden in [
            "send_message_with_trace_and_request_context(",
            "send_message_with_extra_body",
            "max_attempts",
            "SEND_MESSAGE_STREAM_ATTEMPTS",
            "default_models",
            "task_models",
            "agent_model_defaults",
            "first_enabled_model_id",
            "resolve_model_selection",
            "log::",
            "println!",
            "eprintln!",
            "std::fs",
            "SystemTime",
            "Instant",
        ] {
            assert!(
                !production.contains(forbidden),
                "the model layer must not reach {forbidden}"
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
