//! Import/module resolution against the project model, `oh_modules`, and
//! SDK declarations (design §12).

pub mod ambient;
pub mod bootstrap;
pub mod imports;
pub mod packages;
pub mod sdk;
pub mod target;

pub use ambient::{
    AmbientDeclaration, AmbientDiscovery, AmbientNameIndex, MAX_AMBIENT_SCAN_FILES,
    declared_ambient_names,
};
pub use bootstrap::{
    AmbientCandidates, MAX_AMBIENT_NAMES, MAX_AMBIENT_UNMATCHED, MAX_BOOTSTRAP_FILES,
    SdkBootstrapPlan, ambient_candidate_names,
};
pub use imports::{
    BUILTIN_SPECIFIERS, INDEX_NAMES, ImportProbe, ImportResolution, ImportResolutionError,
    RELATIVE_SUFFIXES, is_relative, package_entry, resolve_import, resolve_import_probed_in,
};
pub use packages::{PackageIndex, is_scoped_package, unscoped};
pub use sdk::{DeviceCapabilities, DeviceCapabilityMap, DeviceLookup, SdkModel};
pub use target::ModuleTarget;
