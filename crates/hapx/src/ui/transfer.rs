//! The legacy remote-file plan used when a device cannot encode a screenshot.
//!
//! The compound screenshot path is preferred. Older devices without `base64`
//! fall back to create, receive and cleanup as three HDC calls.

use std::path::PathBuf;

use crate::process;

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct TransferPlan {
    pub(crate) create: process::CommandSpec,
    pub(crate) receive: process::CommandSpec,
    pub(crate) cleanup: process::CommandSpec,
    pub(crate) local: PathBuf,
}
