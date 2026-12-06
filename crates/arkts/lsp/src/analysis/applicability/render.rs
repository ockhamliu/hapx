//! Human-readable applicability reasons.
//!
//! One renderer for every consumer: completion detail notes, hover sections
//! and diagnostic messages all read the structured
//! [`ApplicabilityReason`] list through this module, so the same declaration
//! cannot say "requires API 12" in completion and "API 11" in hover.

use crate::analysis::sdk_surface::{
    ApiVersion, ApplicabilityReason, ApplicabilityUnknown, ApplicabilityVerdict,
    AtomicServiceRefusal, AtomicServiceUnknown, CompatibilitySeverity, DeclarationApplicability,
    ProtectionKind, Unknown, Unsupported,
};

/// A compact `API n` / `major.minor.patch` label.
pub fn version_label(version: ApiVersion) -> String {
    if version.minor == 0 && version.patch == 0 {
        format!("API {}", version.major)
    } else {
        format!("{}.{}.{}", version.major, version.minor, version.patch)
    }
}

/// The device label: the concrete device list when the answer is partial.
fn device_list(app: &DeclarationApplicability) -> String {
    app.devices
        .selected
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn unsupported_label(reason: &Unsupported) -> String {
    match reason {
        Unsupported::NoBlockAtLevel => "no declaration block at this API level".to_owned(),
        Unsupported::SysCapMissing { capability, device } => {
            format!("requires SysCap `{capability}` on `{device}`")
        }
        Unsupported::ModelMismatch { required } => {
            format!("only available for the `{required:?}` application model")
        }
        Unsupported::SystemApiOnly => "system applications only (`@systemapi`)".to_owned(),
        Unsupported::ReservedDevice { device } => format!("reserved from `{device}`"),
    }
}

fn annotation_unknown_label(reason: &Unknown) -> String {
    match reason {
        Unknown::NoDeviceMapping => "the SDK publishes no device mapping".to_owned(),
        Unknown::DeviceUndeclared { device } => {
            format!("the SDK does not declare device `{device}`")
        }
        Unknown::NoBlockVersion => "no declaration block states a readable @since".to_owned(),
        Unknown::ModelUndeclared => "the application model is not stated".to_owned(),
        Unknown::FactsIncomplete => "the declaration's annotation facts are incomplete".to_owned(),
        Unknown::NoAnnotations => "the declaration carries no annotation block".to_owned(),
        Unknown::DeviceIncomplete { device } => {
            format!("device `{device}` has unreadable device-define files")
        }
    }
}

fn applicability_unknown_label(reason: &ApplicabilityUnknown) -> String {
    match reason {
        ApplicabilityUnknown::FactsIncomplete => {
            "the declaration's annotation facts are incomplete".to_owned()
        }
        ApplicabilityUnknown::NoAnnotations => {
            "the declaration carries no annotation block".to_owned()
        }
        ApplicabilityUnknown::NoBlockVersion { level } => {
            format!("no readable block at {}", version_label(*level))
        }
        ApplicabilityUnknown::CompileSdkMissing => "compileSdkVersion is missing".to_owned(),
        ApplicabilityUnknown::CompatibleSdkMissing => "compatibleSdkVersion is missing".to_owned(),
        ApplicabilityUnknown::CompatibilityCheckUnknown { reason } => {
            format!("apiCompatibilityCheck is unreadable: {reason}")
        }
        ApplicabilityUnknown::DeviceUndeclared { device } => {
            format!("the SDK does not declare device `{device}`")
        }
        ApplicabilityUnknown::NoDeviceMapping => "the SDK publishes no device mapping".to_owned(),
        ApplicabilityUnknown::DeviceIncomplete { device } => {
            format!("device `{device}` has unreadable device-define files")
        }
        ApplicabilityUnknown::AppModelUndeclared => {
            "the application model is not stated".to_owned()
        }
        ApplicabilityUnknown::ContextProblem { detail } => detail.clone(),
    }
}

fn atomic_refusal_label(reason: &AtomicServiceRefusal) -> String {
    match reason {
        AtomicServiceRefusal::MarkerAbsent => {
            "not in the atomic-service API set (no @atomicservice marker)".to_owned()
        }
        AtomicServiceRefusal::OutsideMarkerRange => {
            "the @atomicservice range does not cover this SDK level".to_owned()
        }
    }
}

fn atomic_unknown_label(reason: &AtomicServiceUnknown) -> String {
    match reason {
        AtomicServiceUnknown::BundleTypeUnknown(detail)
        | AtomicServiceUnknown::RuntimeOsUnknown(detail) => (*detail).to_owned(),
        AtomicServiceUnknown::CompileSdkUnknown => "compileSdkVersion is missing".to_owned(),
        AtomicServiceUnknown::FactsIncomplete => {
            "the declaration's annotation facts are incomplete".to_owned()
        }
        AtomicServiceUnknown::MarkerUnreadable => {
            "the @atomicservice marker is unreadable".to_owned()
        }
        AtomicServiceUnknown::RuleEpochNotReached { since } => format!(
            "the atomic-service rule set starts at {}",
            version_label(*since)
        ),
    }
}

/// Every structured reason as one human-readable line, in the order the
/// evaluation produced it.
pub fn reason_lines(app: &DeclarationApplicability) -> Vec<String> {
    let mut lines = Vec::new();
    for reason in &app.reasons {
        let line = match reason {
            ApplicabilityReason::Available { since, compile } => format!(
                "available since {} (compileSdkVersion {})",
                version_label(*since),
                version_label(*compile)
            ),
            ApplicabilityReason::CompileExcluded { since, compile } => format!(
                "requires {} but compileSdkVersion is {}",
                version_label(*since),
                version_label(*compile)
            ),
            ApplicabilityReason::CompileUnknown(unknown) => {
                format!(
                    "compile boundary unknown: {}",
                    applicability_unknown_label(unknown)
                )
            }
            ApplicabilityReason::CompatibilityRisk {
                since,
                compatible,
                severity,
                guarded,
                suppressed,
            } => {
                let severity = match severity {
                    CompatibilitySeverity::Warning => "warning",
                    CompatibilitySeverity::Error => "error",
                };
                let mut text = format!(
                    "starts at {} but compatibleSdkVersion is {} ({severity}-level compatibility risk)",
                    version_label(*since),
                    version_label(*compatible)
                );
                if *guarded {
                    text.push_str("; covered by a version guard");
                }
                if *suppressed {
                    text.push_str("; compatibility warning suppressed");
                }
                text
            }
            ApplicabilityReason::CompatibilityUnknown(unknown) => {
                format!(
                    "compatibility unknown: {}",
                    applicability_unknown_label(unknown)
                )
            }
            ApplicabilityReason::TargetBefore { since, target } => format!(
                "newer behaviour starts at {} while targetSdkVersion is {}",
                version_label(*since),
                version_label(*target)
            ),
            ApplicabilityReason::TargetUnknown(unknown) => {
                format!(
                    "targetSdkVersion unknown: {}",
                    applicability_unknown_label(unknown)
                )
            }
            ApplicabilityReason::DeviceUnsupported { device, reason } => {
                format!("`{device}` is unsupported: {}", unsupported_label(reason))
            }
            ApplicabilityReason::DeviceUnknown { device, reason } => {
                format!(
                    "`{device}` is unknown: {}",
                    annotation_unknown_label(reason)
                )
            }
            ApplicabilityReason::DeviceGuarded { device, reason } => format!(
                "`{device}` is conditional under a runtime probe: {}",
                unsupported_label(reason)
            ),
            ApplicabilityReason::AtomicServiceNotSupported(reason) => {
                format!("atomic service: {}", atomic_refusal_label(reason))
            }
            ApplicabilityReason::AtomicServiceSupportedSince { since } => {
                format!("atomic service support starts at {}", version_label(*since))
            }
            ApplicabilityReason::AtomicServiceUnknown(reason) => {
                format!("atomic service unknown: {}", atomic_unknown_label(reason))
            }
            ApplicabilityReason::AtomicServiceRuntimeRisk { since, compatible } => format!(
                "atomic service support starts at {} but compatibleSdkVersion is {}",
                version_label(*since),
                version_label(*compatible)
            ),
            ApplicabilityReason::NoSelectedDevices => {
                "the module selects no deviceTypes".to_owned()
            }
            ApplicabilityReason::ContextProblem { code, detail } => {
                format!("project context `{code}`: {detail}")
            }
            ApplicabilityReason::ProtectionApplied { kind } => match kind {
                ProtectionKind::VersionGuard => "covered by a recognised version guard".to_owned(),
                ProtectionKind::CapabilityGuard => {
                    "covered by a recognised canIUse guard".to_owned()
                }
                ProtectionKind::CompatibilitySuppression => {
                    "compatibility warning suppressed by @SuppressWarnings".to_owned()
                }
                ProtectionKind::SysCapSuppression => {
                    "syscap warning suppressed by @SuppressWarnings".to_owned()
                }
            },
            ApplicabilityReason::ProtectionIgnored { detail } => {
                format!("protection not applied: {detail}")
            }
        };
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines
}

/// The short note a completion item's detail appends, or `None` when the
/// declaration needs no annotation (available, or the facts cannot decide).
pub fn candidate_note(app: &DeclarationApplicability) -> Option<String> {
    match app.verdict {
        ApplicabilityVerdict::Available | ApplicabilityVerdict::Unknown => None,
        ApplicabilityVerdict::Conditional => {
            let mut notes = Vec::new();
            for reason in &app.reasons {
                match reason {
                    ApplicabilityReason::CompatibilityRisk {
                        since, compatible, ..
                    } => notes.push(format!(
                        "requires {} (compatibleSdkVersion {})",
                        version_label(*since),
                        version_label(*compatible)
                    )),
                    ApplicabilityReason::TargetBefore { .. } => {}
                    ApplicabilityReason::DeviceUnsupported { device, reason } => notes.push(
                        format!("`{device}` unsupported: {}", unsupported_label(reason)),
                    ),
                    ApplicabilityReason::DeviceUnknown { device, .. } => {
                        notes.push(format!("`{device}` unknown"))
                    }
                    ApplicabilityReason::DeviceGuarded { device, .. } => {
                        notes.push(format!("`{device}` conditional"))
                    }
                    ApplicabilityReason::AtomicServiceRuntimeRisk { since, compatible } => notes
                        .push(format!(
                            "atomic service requires {} (compatibleSdkVersion {})",
                            version_label(*since),
                            version_label(*compatible)
                        )),
                    ApplicabilityReason::AtomicServiceSupportedSince { since } => {
                        notes.push(format!("atomic service since {}", version_label(*since)))
                    }
                    _ => {}
                }
            }
            if notes.is_empty() {
                notes = reason_lines(app);
            }
            Some(notes.join("; "))
        }
        ApplicabilityVerdict::NotAvailable => {
            let mut notes = reason_lines(app);
            notes.retain(|line| !line.starts_with("available since"));
            (!notes.is_empty()).then(|| notes.join("; "))
        }
    }
}

/// The block a hover appends after the declaration and its documentation.
///
/// Only the dimensions that apply are printed: an available declaration gets
/// no block at all, so hover output over an ordinary project file is unchanged.
pub fn hover_section(app: &DeclarationApplicability) -> Option<String> {
    if app.verdict == ApplicabilityVerdict::Available {
        return None;
    }
    let mut lines = reason_lines(app);
    if lines.is_empty() {
        return None;
    }
    if app.verdict == ApplicabilityVerdict::Conditional && !app.devices.selected.is_empty() {
        lines.push(format!("devices: {}", device_list(app)));
    }
    let mut section = String::from("\n\n---\n**API applicability**");
    match app.verdict {
        ApplicabilityVerdict::Conditional => section.push_str(": conditional"),
        ApplicabilityVerdict::NotAvailable => section.push_str(": not available"),
        ApplicabilityVerdict::Unknown => section.push_str(": unknown"),
        ApplicabilityVerdict::Available => {}
    }
    section.push('\n');
    for line in lines {
        section.push_str("- ");
        section.push_str(&line);
        section.push('\n');
    }
    Some(section)
}
