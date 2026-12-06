//! Project-local physical resources chosen after workspace discovery.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEnvironment {
    pub sdk_root: PathBuf,
    pub deveco_root: Option<PathBuf>,
    pub cache_root: PathBuf,
}

impl ProjectEnvironment {
    pub(crate) fn validate(&self) -> Result<(), String> {
        for (name, path) in [
            ("SDK", Some(&self.sdk_root)),
            ("cache", Some(&self.cache_root)),
            ("DevEco", self.deveco_root.as_ref()),
        ] {
            if let Some(path) = path
                && !path.is_absolute()
            {
                return Err(format!("{name} root must be absolute: {}", path.display()));
            }
        }
        Ok(())
    }
}

/// The host selects installations and caches; the library never searches its
/// caller's toolchain registry or substitutes the startup directory's SDK.
pub trait ProjectEnvironmentResolver: Send + Sync + fmt::Debug {
    /// `project_root` keeps the normalized spelling selected by shared discovery.
    fn resolve(&self, project_root: &Path) -> Result<ProjectEnvironment, String>;
}

#[derive(Clone)]
pub(crate) struct ProjectEnvironmentHandle(Arc<dyn ProjectEnvironmentResolver>);

impl ProjectEnvironmentHandle {
    pub(crate) fn new(resolver: Arc<dyn ProjectEnvironmentResolver>) -> Self {
        Self(resolver)
    }
    pub(crate) fn resolve(&self, root: &Path) -> Result<ProjectEnvironment, String> {
        self.0.resolve(root)
    }
}

impl fmt::Debug for ProjectEnvironmentHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProjectEnvironmentResolver")
    }
}

impl PartialEq for ProjectEnvironmentHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for ProjectEnvironmentHandle {}
