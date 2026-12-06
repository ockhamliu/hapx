//! The session's source-text backing installation.
//!
//! This module owns the one call that decorates the session's [`LoaderIo`]
//! with a mapping policy, and the token type that proves the call happened.
//! It is a separate module so the token's field is private to [`install_backing`]
//! itself rather than to `server`: code in `server/mod.rs` (where a future entry
//! point would be added) cannot construct a [`BackedLoader`] even by accident.

use std::sync::Arc;

use crate::base_db::{LoaderIo, MappedLoaderIo};
use crate::config::ServerConfig;
use crate::text::MappingMode;

/// A [`LoaderIo`] that has passed through [`install_backing`].
///
/// The dispatch loop takes this type rather than a bare `Arc<dyn LoaderIo>` so
/// a **third** entry point cannot hand it a provider that skipped the session's
/// backing policy. The tuple field is private to this module and
/// [`install_backing`] is the only function that fills it, so
/// `dispatch::run(connection, config, Arc::new(FsLoaderIo), ..)` — the shape
/// that once bypassed the mapped policy at the debug entry — is a type error
/// instead of a code-review rule.
///
/// The wrapper carries no behaviour of its own: it is the proof that the
/// wrapping already happened, and [`BackedLoader::into_loader_io`] gives the
/// dispatch loop the provider back. The type itself is nameable through the
/// `pub(crate) use` in `server`, but its constructor is private to this module:
/// nothing outside [`backing`](self) can **construct** a value of this type,
/// which is the whole point.
///
/// The boundary is deliberately narrow: the type proves that
/// [`install_backing`] was called, **not** that the wrapped provider is the
/// session's own provider. An entry point can still explicitly call
/// `install_backing(&another_config, Arc::new(FsLoaderIo))` and hand the result
/// on — the same class of deliberate, reviewable action as changing the field's
/// visibility. What the type removes is the *silent* pass-through of a bare
/// loader, which is the mistake that bypassed the debug entry before.
pub(crate) struct BackedLoader(Arc<dyn LoaderIo>);

impl BackedLoader {
    /// The provider this loader proves was installed.
    pub(crate) fn into_loader_io(self) -> Arc<dyn LoaderIo> {
        self.0
    }
}

/// Install the session's source-text backing policy over `loader_io`, and
/// return the proof that it happened.
///
/// **The one installation site.** Every entry point that starts a dispatch
/// loop goes through this function: the in-memory/release path
/// ([`run_connection_with_io_and_policy`](super::run_connection_with_io_and_policy))
/// and the debug stdio path
/// ([`run_connection_with_stage_trace`](super::run_connection_with_stage_trace),
/// which `run_stdio` uses). The default `owned` returns the provider untouched,
/// so an unchanged invocation pays no extra layer and observes no extra
/// bookkeeping.
/// A selected policy wraps that same provider, so every other method's answer
/// is unchanged and only the text generation's backing differs.
///
/// Keeping this in one function is deliberate: a second copy at the debug
/// entry is exactly how the mapped policy was once bypassed under
/// `debug_assertions` while the release path kept working. Its return type now
/// makes that convention a compile-time requirement.
pub(crate) fn install_backing(config: &ServerConfig, loader_io: Arc<dyn LoaderIo>) -> BackedLoader {
    if matches!(config.backing_policy().mode(), MappingMode::Owned) {
        return BackedLoader(loader_io);
    }
    let backing = config.backing_policy().clone();
    BackedLoader(Arc::new(MappedLoaderIo::with_cache(
        loader_io,
        backing,
        config.backing_cache_bytes(),
    )))
}
