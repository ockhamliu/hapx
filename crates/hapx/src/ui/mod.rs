//! The UI domain owner.
//!
//! `commands::ui` is a CLI adapter: it translates clap arguments, resolves the
//! device/toolchain, runs these owners at the device boundary and projects the
//! result onto stdout/stderr. Everything below is owned here instead:
//!
//! * [`bounds`] — the one bounds decoder (four signed integers, `i64`) shared
//!   by display and click;
//! * [`layout`] — the normalized layout tree, depth/collapse rules, the id
//!   lookup, center resolution and the layout dump mechanism;
//! * [`window`] — parsing `hidumper` window tables;
//! * [`screenshot`] — output format, snapshot arguments and the screenshot
//!   plan;
//! * [`input`] — the `uitest uiInput` argument vocabulary;
//! * [`device`] — the injectable execution boundary for layout, windows and
//!   input.
//!
//! The pure model, selection and plan functions depend on neither `clap`, nor
//! a `Context`, nor `SystemCommandExecutor`, and no owner here depends on
//! `commands`. Only [`device`] knows a `Context` and a `CommandExecutor`.
//!
//! The accepted compatibility boundary for the bounds unification is recorded
//! in [docs/commands.md#ui](../../../../docs/commands.md#ui).

mod bounds;
pub(crate) mod device;
pub(crate) mod input;
pub(crate) mod layout;
pub(crate) mod screenshot;
pub(crate) mod transfer;
pub(crate) mod window;

#[cfg(test)]
mod test_support;
