//! P3 delivery-profile declaration of the workspace intelligence host.
//!
//! This module is the pure, exhaustive half of the program's three-profile
//! statement: the admission rule that decides whether a delivery surface may host
//! workspace intelligence at all, the wiring fact that decides whether THIS build's
//! composition roots really call `WorkspaceIntelligenceHost::bootstrap` for it, and
//! the flat camelCase row the app-facing status projects.
//!
//! It is compiled unconditionally — with or without `workspace-intelligence-host` —
//! because the declaration is a fact about this source tree, not about a running
//! host: the table names the composition roots the tree carries, and a build without
//! the host feature answers `NotCompiled` through the host handle as before while
//! still reporting the same declaration (a surface that renders it must read
//! `surfaceAvailable` first, since a `supported` row beside `host_not_compiled`
//! describes the tree, not the running process).
//!
//! The two facts stay apart on purpose:
//!
//! - [`profile_support`] is the delivery admission gate. A surface a deployment
//!   cannot host is answered with its typed `profile_*` code, and no wiring fact may
//!   soften that answer;
//! - `surface_is_wired` is the source-level wiring fact. An admitted surface no
//!   composition root in this tree starts a host for answers `PROFILE_NOT_WIRED`
//!   instead of claiming support, so a profile is never silently unmanned.
//!
//! Both tables are written without a wildcard arm: a new delivery surface or a new
//! runtime deployment fails to compile here instead of silently inheriting an
//! answer. In this tree all three P3 profiles are wired on the embedded deployment,
//! so [`p3_profile_declarations`] answers `Supported` for each of them; `PROFILE_NOT_WIRED`
//! is the answer a later tree uses when it admits a surface it does not start a host
//! for.

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

use openbitfun_services_core::runtime_ownership::RuntimeDeployment;

use super::host::{WorkspaceIntelligenceHostSurface, WorkspaceIntelligenceHostUnsupportedProfile};

/// Stable code of an admitted delivery surface this build starts no host for.
pub(crate) const PROFILE_NOT_WIRED: &'static str = "profile_not_wired";

/// What this build declares for one delivery profile.
///
/// The wire shape is the facade's flat camelCase object — `{"supported":true}`, or
/// `{"supported":false,"reason":"<code>"}` with a stable reason code — and it is
/// written by hand because serde's own tag shapes cannot derive it from a
/// data-carrying enum:
///
/// - [`Self::Supported`]: a composition root in this source tree calls `bootstrap`
///   for the profile's delivery surface;
/// - [`Self::Unavailable`]: none does, and `reason` is a stable code — the admission
///   rule's own `profile_*` code, or `PROFILE_NOT_WIRED` for an admitted surface no
///   composition root starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIntelligenceProfileWiring {
    /// This build wires the host for the profile's delivery surface.
    Supported,
    /// This build does not, for the stable reason code.
    Unavailable { reason: &'static str },
}

impl Serialize for WorkspaceIntelligenceProfileWiring {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Supported => {
                let mut value =
                    serializer.serialize_struct("WorkspaceIntelligenceProfileWiring", 1)?;
                value.serialize_field("supported", &true)?;
                value.end()
            }
            Self::Unavailable { reason } => {
                let mut value =
                    serializer.serialize_struct("WorkspaceIntelligenceProfileWiring", 2)?;
                value.serialize_field("supported", &false)?;
                value.serialize_field("reason", reason)?;
                value.end()
            }
        }
    }
}

/// One delivery profile's declaration, as the status projection carries it.
///
/// The row declares what THIS BUILD wired for the profile; it is never an
/// observation of the running host, so a host that failed to bootstrap, is stopping
/// or is not compiled still declares the profile it was built for. `profile` is a
/// stable profile id (not localized copy) and `wiring` carries stable codes only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceIntelligenceProfileDeclaration {
    /// Stable profile id: `desktop`, `cli` or `server`.
    pub profile: &'static str,
    /// What this build wired for the profile's delivery surface.
    pub wiring: WorkspaceIntelligenceProfileWiring,
}

/// The three P3 delivery profiles, in declaration order.
///
/// Each profile names the delivery surface its composition root admits beside its
/// own runtime: `desktop` the desktop host's `Desktop`, `cli` the CLI's interactive
/// surface, and `server` the loopback app server's `ServerLoopback`. The CLI admits
/// a second surface (`CliExecution`) for batch executions; [`profile_wiring`]
/// answers for either of them, and the two cannot disagree while both are wired the
/// same way.
pub(crate) const P3_PROFILES: [(&str, WorkspaceIntelligenceHostSurface); 3] = [
    ("desktop", WorkspaceIntelligenceHostSurface::Desktop),
    ("cli", WorkspaceIntelligenceHostSurface::CliInteractive),
    ("server", WorkspaceIntelligenceHostSurface::ServerLoopback),
];

/// Exhaustive delivery gate.
///
/// There is deliberately no wildcard arm: a new surface or a new
/// [`RuntimeDeployment`] variant fails to compile here instead of silently
/// inheriting an answer. Mapped variants: `RuntimeDeployment::Embedded` (an
/// embedded runtime owns the workspace) and `RuntimeDeployment::Shared` (a
/// shared runtime owns it and has not drained), which no surface may admit.
pub(crate) fn profile_support(
    surface: WorkspaceIntelligenceHostSurface,
    deployment: RuntimeDeployment,
) -> Result<(), WorkspaceIntelligenceHostUnsupportedProfile> {
    use RuntimeDeployment::{Embedded, Shared};
    use WorkspaceIntelligenceHostSurface as Surface;
    use WorkspaceIntelligenceHostUnsupportedProfile as Unsupported;
    match (surface, deployment) {
        (Surface::Desktop, Embedded) => Ok(()),
        // A shared runtime owns the workspace and has not drained it: that is
        // exactly the tenure this host must not admit, on every surface.
        (Surface::Desktop, Shared) => Err(Unsupported::SharedRuntime),
        (Surface::CliInteractive, Embedded) => Ok(()),
        // Same rule on every surface: a shared deployment is refused as such
        // whenever the surface itself would have been admitted.
        (Surface::CliInteractive, Shared) => Err(Unsupported::SharedRuntime),
        (Surface::CliExecution, Embedded) => Ok(()),
        (Surface::CliExecution, Shared) => Err(Unsupported::SharedRuntime),
        (Surface::ServerLoopback, Embedded) => Ok(()),
        (Surface::ServerLoopback, Shared) => Err(Unsupported::SharedRuntime),
        (Surface::ServerStdio, Embedded) => Err(Unsupported::ServerStdio),
        (Surface::ServerStdio, Shared) => Err(Unsupported::ServerStdio),
        (Surface::Daemon, Embedded) => Err(Unsupported::Daemon),
        (Surface::Daemon, Shared) => Err(Unsupported::Daemon),
        (Surface::DetachedDispatch, Embedded) => Err(Unsupported::DetachedDispatch),
        (Surface::DetachedDispatch, Shared) => Err(Unsupported::DetachedDispatch),
        (Surface::Management, Embedded) => Err(Unsupported::Management),
        (Surface::Management, Shared) => Err(Unsupported::Management),
        (Surface::SharedRuntime, Embedded) => Err(Unsupported::SharedRuntime),
        (Surface::SharedRuntime, Shared) => Err(Unsupported::SharedRuntime),
        (Surface::Acp, Embedded) => Err(Unsupported::Acp),
        (Surface::Acp, Shared) => Err(Unsupported::Acp),
        (Surface::SdkHostApp, Embedded) => Err(Unsupported::SdkHostApp),
        (Surface::SdkHostApp, Shared) => Err(Unsupported::SdkHostApp),
        (Surface::PeerController, Embedded) => Err(Unsupported::PeerController),
        (Surface::PeerController, Shared) => Err(Unsupported::PeerController),
    }
}

/// The P3 wiring fact: whether a composition root in this source tree calls
/// `bootstrap` for one delivery surface.
///
/// Admission and wiring are two different questions and this module keeps them
/// apart: [`profile_support`] decides whether a delivery profile may host workspace
/// intelligence, while this predicate decides whether *this tree* starts a host
/// there. It is consulted only for surfaces the admission gate already admitted;
/// every other surface is answered by its own `profile_*` code before this predicate
/// runs. The arms are written out (no wildcard) so a new surface has to state its
/// wiring instead of inheriting one.
fn surface_is_wired(surface: WorkspaceIntelligenceHostSurface) -> bool {
    use WorkspaceIntelligenceHostSurface as Surface;
    match surface {
        // The desktop app is a composition root: it admits `Desktop` with the
        // deployment its own runtime ownership was built with.
        Surface::Desktop => true,
        // The CLI admits `CliInteractive` (the interactive TUI and session
        // resume/continue) and `CliExecution` (batch execution) beside the runtime
        // it builds for the invocation.
        Surface::CliInteractive | Surface::CliExecution => true,
        // The loopback app server admits `ServerLoopback` beside its own listener.
        Surface::ServerLoopback => true,
        // Refused by the admission gate before this predicate is consulted.
        Surface::ServerStdio
        | Surface::Daemon
        | Surface::DetachedDispatch
        | Surface::Management
        | Surface::SharedRuntime
        | Surface::Acp
        | Surface::SdkHostApp
        | Surface::PeerController => false,
    }
}

/// The wiring status of one delivery surface in this build.
///
/// The admission rule decides first and its typed answer is never replaced: a
/// surface the deployment refuses keeps its own `profile_*` code. An admitted
/// surface is [`WorkspaceIntelligenceProfileWiring::Supported`] only when this
/// build's own composition roots start a host for it; an admitted surface nobody
/// starts answers [`PROFILE_NOT_WIRED`], so a profile that is not wired is explicit
/// and never silently unmanned.
pub(crate) fn profile_wiring(
    surface: WorkspaceIntelligenceHostSurface,
    deployment: RuntimeDeployment,
) -> WorkspaceIntelligenceProfileWiring {
    match profile_support(surface, deployment) {
        Err(unsupported) => WorkspaceIntelligenceProfileWiring::Unavailable {
            reason: unsupported.code(),
        },
        Ok(()) if surface_is_wired(surface) => WorkspaceIntelligenceProfileWiring::Supported,
        Ok(()) => WorkspaceIntelligenceProfileWiring::Unavailable {
            reason: PROFILE_NOT_WIRED,
        },
    }
}

/// The three P3 profile declarations for one deployment.
///
/// The status projection calls this with `RuntimeDeployment::Embedded`, the
/// deployment a user of this build can actually be in: a shared deployment is
/// refused by the host state itself and by the admission rule, so it is not a
/// per-row value here. The rows are pure data — no host read, no IO and no clock —
/// and keep `P3_PROFILES` order. A composition that fabricates a status instead
/// of reading a host (the desktop host slot answering for a drained or skipped
/// install) calls this same table rather than restating it.
pub fn p3_profile_declarations(
    deployment: RuntimeDeployment,
) -> Vec<WorkspaceIntelligenceProfileDeclaration> {
    P3_PROFILES
        .iter()
        .map(|(profile, surface)| WorkspaceIntelligenceProfileDeclaration {
            profile,
            wiring: profile_wiring(*surface, deployment),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use WorkspaceIntelligenceHostSurface as Surface;

    /// The declaration's own answer as one code: `supported`, or the refusal's code.
    fn wiring_code(wiring: WorkspaceIntelligenceProfileWiring) -> &'static str {
        match wiring {
            WorkspaceIntelligenceProfileWiring::Supported => "supported",
            WorkspaceIntelligenceProfileWiring::Unavailable { reason } => reason,
        }
    }

    #[test]
    fn the_three_p3_profiles_are_declared_by_their_wiring() {
        let rows = p3_profile_declarations(RuntimeDeployment::Embedded);
        let ids: Vec<&str> = rows.iter().map(|row| row.profile).collect();
        assert_eq!(ids, ["desktop", "cli", "server"], "{rows:?}");
        for row in &rows {
            assert_eq!(
                row.wiring,
                WorkspaceIntelligenceProfileWiring::Supported,
                "this build wires every one of the three P3 profiles: {row:?}"
            );
        }
        // The CLI profile row names the interactive surface, so the second CLI
        // surface must answer alike while both are wired the same way.
        assert_eq!(
            profile_wiring(Surface::CliInteractive, RuntimeDeployment::Embedded),
            profile_wiring(Surface::CliExecution, RuntimeDeployment::Embedded)
        );
    }

    #[test]
    fn a_shared_deployment_is_refused_for_every_p3_profile() {
        for row in p3_profile_declarations(RuntimeDeployment::Shared) {
            assert_eq!(
                row.wiring,
                WorkspaceIntelligenceProfileWiring::Unavailable {
                    reason: "profile_shared_runtime"
                },
                "{} on a shared deployment",
                row.profile
            );
        }
    }

    /// The whole admission table, code for code, on both deployments.
    ///
    /// The explicit table is the point: a surface or a deployment that changes an
    /// answer fails here instead of quietly changing the declaration a surface
    /// renders.
    #[test]
    fn every_surface_answers_its_admission_code_or_the_wiring_fact() {
        use RuntimeDeployment::{Embedded, Shared};
        let table: [(Surface, &str, &str); 12] = [
            (Surface::Desktop, "supported", "profile_shared_runtime"),
            (Surface::CliInteractive, "supported", "profile_shared_runtime"),
            (Surface::CliExecution, "supported", "profile_shared_runtime"),
            (Surface::ServerLoopback, "supported", "profile_shared_runtime"),
            (Surface::ServerStdio, "profile_server_stdio", "profile_server_stdio"),
            (Surface::Daemon, "profile_daemon", "profile_daemon"),
            (Surface::DetachedDispatch, "profile_detached_dispatch", "profile_detached_dispatch"),
            (Surface::Management, "profile_management", "profile_management"),
            (Surface::SharedRuntime, "profile_shared_runtime", "profile_shared_runtime"),
            (Surface::Acp, "profile_acp", "profile_acp"),
            (Surface::SdkHostApp, "profile_sdk_host_app", "profile_sdk_host_app"),
            (Surface::PeerController, "profile_peer_controller", "profile_peer_controller"),
        ];
        for (surface, embedded, shared) in table {
            for (deployment, expected) in [(Embedded, embedded), (Shared, shared)] {
                assert_eq!(
                    wiring_code(profile_wiring(surface, deployment)),
                    expected,
                    "{surface:?} on {deployment:?}"
                );
                // The gate is the same fact: a refused pair keeps its own code, and
                // a supported row is one the gate admits.
                match profile_support(surface, deployment) {
                    Ok(()) => assert_eq!(
                        expected, "supported",
                        "{surface:?} is admitted on {deployment:?} but the table refuses it"
                    ),
                    Err(unsupported) => assert_eq!(
                        expected,
                        unsupported.code(),
                        "{surface:?} on {deployment:?} must keep the gate's own code"
                    ),
                }
            }
        }
    }

    /// The wire shape one surface renders, pinned exactly.
    #[test]
    fn the_declaration_serializes_as_the_facade_camel_case_object() {
        let rows = p3_profile_declarations(RuntimeDeployment::Embedded);
        let json = serde_json::to_string(&rows).expect("the declaration must serialize");
        assert_eq!(
            json,
            r#"[{"profile":"desktop","wiring":{"supported":true}},"#
                .to_owned()
                + r#"{"profile":"cli","wiring":{"supported":true}},"#
                + r#"{"profile":"server","wiring":{"supported":true}}]"#
        );
        let refused = WorkspaceIntelligenceProfileDeclaration {
            profile: "cli",
            wiring: WorkspaceIntelligenceProfileWiring::Unavailable {
                reason: PROFILE_NOT_WIRED,
            },
        };
        let json = serde_json::to_string(&refused).expect("a refusal must serialize");
        assert_eq!(
            json,
            r#"{"profile":"cli","wiring":{"supported":false,"reason":"profile_not_wired"}}"#
        );
    }
}
