//! Pure resolution of the configured workspace model reference.
//!
//! One question only: does the explicitly configured workspace model reference
//! point at a model that exists and is enabled in the model library the caller
//! already loaded? Nothing else is decided here — no model is chosen for a turn,
//! no default slot, session model, agent mapping or task selector is consulted,
//! and no provider, credential or external catalogue is reached. The answer is one
//! fact about one reference, and the reference itself is never rewritten.
//!
//! The module is pure: it takes an already loaded snapshot (or `None` when the
//! caller could not read one), reads no clock, has no state, writes nothing and
//! logs nothing. The IO half — reading the library at most once and only for a
//! tier that binds a workspace model — lives with the host status projection in
//! `host::compiled::support`, so nothing here can perform a read of its own.
//!
//! Failure is reported as [`WorkspaceModelResolution::Unresolvable`] and nothing
//! else: an unknown, blank-ish, disabled, deleted or ambiguous reference, and an
//! unreadable or absent library. `derive_mode` keeps such a workspace
//! `Intelligent` and degraded with its reference kept verbatim, so no fallback and
//! no rewrite is possible from here, and synthesizing `Baseline` is not an outcome
//! this module can produce.

use crate::service::config::types::AIConfig;

use super::mode::{
    derive_mode, DerivedMode, ModeFacts, WorkspaceIntelligenceTier, WorkspaceModelRef,
    WorkspaceModelResolution,
};

/// Resolves one configured workspace model reference against one loaded library.
///
/// The library's own owner answers "is this model usable right now?" —
/// [`AIConfig::is_model_reference_active`] requires an exactly matching id that is
/// enabled and unique — so this function adds no catalogue of its own and no rule
/// beyond that fact.
///
/// `None` is a library this caller could not read. It is unresolvable, never a
/// reason to guess: an unreadable configuration or an unavailable configuration
/// service must degrade the workspace, not resolve it by accident.
pub(crate) fn resolve_workspace_model_reference(
    library: Option<&AIConfig>,
    reference: &WorkspaceModelRef,
) -> WorkspaceModelResolution {
    // The control owner refuses to store a blank reference and the read contract
    // rejects one, so this only ever sees a non-blank identifier. The guard keeps a
    // blank value unresolvable instead of letting it match a malformed library entry
    // with an empty id.
    if reference.as_str().trim().is_empty() {
        return WorkspaceModelResolution::Unresolvable;
    }
    let Some(library) = library else {
        return WorkspaceModelResolution::Unresolvable;
    };
    if library.is_model_reference_active(reference.as_str()) {
        WorkspaceModelResolution::Resolved
    } else {
        WorkspaceModelResolution::Unresolvable
    }
}

/// True when `model_id` names one usable model in an already loaded library.
///
/// This is the write-side twin of [`resolve_workspace_model_reference`]: the same
/// owner fact — [`AIConfig::is_model_reference_active`], which requires an existing,
/// enabled and unique id — asked about a value a caller is about to store instead of one
/// already stored. It adds no second catalogue and no fallback: a blank id and an
/// unreadable library are both `false`, so a caller refuses instead of storing something
/// no reader could resolve.
///
/// It is gated like its one caller: the selection entry that stores a reference is
/// `agent-runtime` machinery, so a host-only build has no reader for this question and does not
/// compile it. The reading side of the same fact is
/// [`resolve_workspace_model_reference`], which every build keeps.
#[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
pub(crate) fn is_selectable_workspace_model(library: Option<&AIConfig>, model_id: &str) -> bool {
    if model_id.trim().is_empty() {
        return false;
    }
    match library {
        Some(library) => library.is_model_reference_active(model_id),
        None => false,
    }
}

/// Display name of one usable model, or `None`.
///
/// The name is the library's own label, read from the same snapshot the caller already
/// holds, and only for a model that is usable right now: a disabled, deleted or
/// ambiguous id has no name because it has no model. A blank stored name is `None`
/// rather than an empty string, so a surface renders "no name" instead of a gap.
pub(crate) fn workspace_model_name(library: Option<&AIConfig>, model_id: &str) -> Option<String> {
    let library = library?;
    if !library.is_model_reference_active(model_id) {
        return None;
    }
    let name = library
        .models
        .iter()
        .find(|model| model.id == model_id)?
        .name
        .trim()
        .to_owned();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Re-projects one already observed mode through the loaded model library.
/// The status projection probes the reference first, because only `derive_mode`
/// knows whether the derived tier binds a model, and then needs the same
/// observation again with the library's answer. This function supplies that second
/// projection from the observation itself: the facts it derives from are the ones
/// the observation already carries — the switch is on (that is what `Intelligent`
/// means), the reference is the observed one, and the delivery fact is passed
/// through unchanged — so no second control-record read is performed and the tier
/// cannot move.
///
/// A mode that binds no model is returned exactly as it was handed over, so an
/// `Off` or `Baseline` projection can never be turned into a different tier and
/// never needs a library at all.
pub(crate) fn rederive_with_model_library(
    observed: &DerivedMode,
    library: Option<&AIConfig>,
) -> DerivedMode {
    if !matches!(observed.tier, WorkspaceIntelligenceTier::Intelligent) {
        return observed.clone();
    }
    let Some(reference) = observed.model_ref.clone() else {
        // Defensive: an intelligent tier always carries its reference. Keeping the
        // observation is the fail-closed answer; inventing a reference is not.
        return observed.clone();
    };

    let mode = derive_mode(
        ModeFacts {
            enabled: Some(true),
            model_ref: Some(reference),
            delivery: observed.delivery,
        },
        |reference| resolve_workspace_model_reference(library, reference),
    );
    debug_assert_eq!(
        mode.tier, observed.tier,
        "re-projecting an intelligent observation must not move its tier"
    );
    mode
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::config::types::AIModelConfig;
    use crate::service::workspace_intelligence::mode::{CapabilityDelivery, WorkspaceModelState};

    const REFERENCE: &str = "workspace-model-a";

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

    fn reference(raw: &str) -> WorkspaceModelRef {
        WorkspaceModelRef::parse(raw).expect("the fixture reference is not blank")
    }

    /// The observation the status projection probes first: every configured
    /// reference reads as unresolvable until the library has been consulted.
    fn probed(reference_raw: Option<&str>) -> DerivedMode {
        derive_mode(
            ModeFacts {
                enabled: Some(true),
                model_ref: reference_raw.map(reference),
                delivery: CapabilityDelivery::Delivered,
            },
            |_| WorkspaceModelResolution::Unresolvable,
        )
    }

    fn mode_reference(mode: &DerivedMode) -> Option<&str> {
        mode.model_ref.as_ref().map(WorkspaceModelRef::as_str)
    }

    /// Blocks a regression where the configured reference never resolves at all,
    /// which is what the previous stub answered every time.
    #[test]
    fn an_enabled_and_unique_model_id_resolves_the_reference() {
        let library = library(vec![model(REFERENCE, true)]);

        assert_eq!(
            resolve_workspace_model_reference(Some(&library), &reference(REFERENCE)),
            WorkspaceModelResolution::Resolved
        );

        let projected = rederive_with_model_library(&probed(Some(REFERENCE)), Some(&library));
        assert_eq!(projected.tier, WorkspaceIntelligenceTier::Intelligent);
        assert_eq!(projected.model_state, WorkspaceModelState::Configured);
        assert!(!projected.is_degraded());
        assert_eq!(mode_reference(&projected), Some(REFERENCE));
        assert_eq!(
            projected.delivery,
            CapabilityDelivery::Delivered,
            "resolution never changes the delivery fact the caller supplied"
        );
    }

    /// Blocks a regression where a disabled model still resolves because only its
    /// id was compared, and where degradation dropped the reference or the tier.
    #[test]
    fn a_disabled_model_degrades_the_tier_and_keeps_the_reference() {
        let library = library(vec![model(REFERENCE, false)]);

        assert_eq!(
            resolve_workspace_model_reference(Some(&library), &reference(REFERENCE)),
            WorkspaceModelResolution::Unresolvable
        );

        let projected = rederive_with_model_library(&probed(Some(REFERENCE)), Some(&library));
        assert_eq!(projected.tier, WorkspaceIntelligenceTier::Intelligent);
        assert_eq!(projected.model_state, WorkspaceModelState::ConfiguredUnresolvable);
        assert!(projected.is_degraded());
        assert_eq!(mode_reference(&projected), Some(REFERENCE));
        assert_eq!(projected.delivery, CapabilityDelivery::Delivered);
    }

    /// Blocks a regression where a deleted model leaves a stale binding reported as
    /// usable, or where its reference is rewritten away to make the row look clean.
    #[test]
    fn a_deleted_model_is_unresolvable_and_keeps_the_reference_verbatim() {
        let library = library(vec![model("some-other-model", true)]);

        assert_eq!(
            resolve_workspace_model_reference(Some(&library), &reference(REFERENCE)),
            WorkspaceModelResolution::Unresolvable
        );

        let projected = rederive_with_model_library(&probed(Some(REFERENCE)), Some(&library));
        assert!(projected.is_degraded());
        assert_eq!(mode_reference(&projected), Some(REFERENCE));
    }

    /// Blocks a regression where an ambiguous library resolves to "the first match",
    /// which would silently pick one of two different endpoints.
    #[test]
    fn a_duplicate_id_is_ambiguous_and_unresolvable() {
        let library = library(vec![
            model(REFERENCE, true),
            model("another-model", true),
            model(REFERENCE, true),
        ]);

        assert_eq!(
            resolve_workspace_model_reference(Some(&library), &reference(REFERENCE)),
            WorkspaceModelResolution::Unresolvable
        );

        let projected = rederive_with_model_library(&probed(Some(REFERENCE)), Some(&library));
        assert_eq!(projected.tier, WorkspaceIntelligenceTier::Intelligent);
        assert!(projected.is_degraded());
        assert_eq!(mode_reference(&projected), Some(REFERENCE));
    }

    /// Blocks a regression where an unknown, padded or otherwise unmatched reference
    /// is treated as "no configured model" and the workspace degrades to `Baseline`.
    #[test]
    fn an_unmatched_reference_stays_intelligent_and_is_never_baseline() {
        let library = library(vec![model(REFERENCE, true)]);

        for raw in [
            "workspace-model-missing",
            // The stored reference is compared verbatim: trimming it here would be a
            // rewrite, and a rewrite must never happen on a read.
            " workspace-model-a ",
            "WORKSPACE-MODEL-A",
        ] {
            let projected = rederive_with_model_library(&probed(Some(raw)), Some(&library));
            assert_eq!(
                projected.tier,
                WorkspaceIntelligenceTier::Intelligent,
                "reference {raw:?} must never degrade the tier"
            );
            assert!(projected.is_degraded(), "reference {raw:?}");
            assert_eq!(mode_reference(&projected), Some(raw));
        }

        // A blank reference is not a binding at all: the parser refuses it, so it
        // cannot reach the resolver and no tier can be derived from it.
        assert_eq!(WorkspaceModelRef::parse(""), None);
        assert_eq!(WorkspaceModelRef::parse("   "), None);
    }

    /// Blocks a regression where an unreadable or absent library panics, or resolves
    /// a reference by default.
    #[test]
    fn an_unreadable_library_is_unresolvable_without_a_panic() {
        assert_eq!(
            resolve_workspace_model_reference(None, &reference(REFERENCE)),
            WorkspaceModelResolution::Unresolvable
        );

        let projected = rederive_with_model_library(&probed(Some(REFERENCE)), None);
        assert_eq!(projected.tier, WorkspaceIntelligenceTier::Intelligent);
        assert!(projected.is_degraded());
        assert_eq!(mode_reference(&projected), Some(REFERENCE));
    }

    /// Blocks a regression where the resolver reaches a default slot, the first
    /// enabled model or any other selector instead of the configured id.
    #[test]
    fn the_model_default_slots_are_never_consulted() {
        let mut library = library(vec![model(REFERENCE, true), model("fallback-model", false)]);
        library.default_models.primary = Some(REFERENCE.to_owned());
        library.default_models.fast = Some("fallback-model".to_owned());

        // A configured and enabled primary slot does not make an unknown reference
        // resolvable.
        assert_eq!(
            resolve_workspace_model_reference(Some(&library), &reference("missing-model")),
            WorkspaceModelResolution::Unresolvable
        );
        // The selector keywords are not model ids either.
        for selector in ["primary", "fast"] {
            assert_eq!(
                resolve_workspace_model_reference(Some(&library), &reference(selector)),
                WorkspaceModelResolution::Unresolvable,
                "selector {selector:?} must not be resolved through a default slot"
            );
        }
        // A disabled default target has no enabled substitute: no first-enabled
        // fallback exists on this path.
        assert_eq!(
            resolve_workspace_model_reference(Some(&library), &reference("fallback-model")),
            WorkspaceModelResolution::Unresolvable
        );
        assert_eq!(
            library.models.iter().filter(|model| model.enabled).count(),
            1,
            "the fixture keeps exactly one enabled model, so no fallback can match"
        );
    }

    /// Blocks a regression where a tier that binds no model still asks for the
    /// library, or where re-projection moves an `Off` or `Baseline` tier.
    ///
    /// The load count itself is asserted where the read happens, in the host status
    /// projection: this module never reads.
    #[test]
    fn off_and_baseline_observations_come_back_unchanged() {
        let library = library(vec![model(REFERENCE, true)]);

        let off = derive_mode(
            ModeFacts {
                enabled: None,
                model_ref: Some(reference(REFERENCE)),
                delivery: CapabilityDelivery::Delivered,
            },
            |_| panic!("an off tier must not resolve a workspace model reference"),
        );
        let off_again = rederive_with_model_library(&off, Some(&library));
        assert_eq!(off_again, off);
        assert_eq!(off_again.tier, WorkspaceIntelligenceTier::Off);
        assert_eq!(off_again.model_ref, None);

        let baseline = derive_mode(
            ModeFacts {
                enabled: Some(true),
                model_ref: None,
                delivery: CapabilityDelivery::Delivered,
            },
            |_| panic!("a baseline tier must not resolve a workspace model reference"),
        );
        let baseline_again = rederive_with_model_library(&baseline, Some(&library));
        assert_eq!(baseline_again, baseline);
        assert_eq!(baseline_again.tier, WorkspaceIntelligenceTier::Baseline);
        assert!(!baseline_again.is_degraded());
    }
}
