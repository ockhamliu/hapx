use std::fs;

use anyhow::{Context as _, Result, bail};

use crate::context::Context;
use crate::output::{self, Status};
use crate::toolchain::ToolchainStore;

use super::{RefreshCommand, ToolchainRefreshArgs};

pub(super) fn refresh(
    store: &ToolchainStore,
    args: ToolchainRefreshArgs,
    context: &Context,
) -> Result<()> {
    let all = matches!(args.command, Some(RefreshCommand::All));
    let list = if all {
        store.list()?
    } else {
        vec![
            store.find(
                args.name_or_prefix
                    .as_deref()
                    .context("provide a toolchain name or use `refresh all`")?,
            )?,
        ]
    };
    for old in list {
        if old.status == "missing" {
            if !all {
                bail!(
                    "toolchain '{}' target is missing; use `hapx toolchain unlink {}` to remove the registration",
                    old.name,
                    old.name
                );
            }
            store.unlink(&old.name, args.dry_run)?;
            output::status(
                context,
                if args.dry_run {
                    Status::Checking
                } else {
                    Status::Removed
                },
                format_args!(
                    "missing toolchain link {}{}",
                    old.name,
                    if args.dry_run { " (dry run)" } else { "" }
                ),
            );
            continue;
        }
        let was_default = store.is_default(&old.name)?;
        let probed = crate::toolchain::probe(&old.root)?;
        if old.name == probed.name {
            output::status(
                context,
                Status::Finished,
                format_args!("{} is current", old.name),
            );
            continue;
        }
        if args.dry_run {
            output::status(
                context,
                Status::Checking,
                format_args!("rename {} -> {} (dry run)", old.name, probed.name),
            );
        } else {
            fs::rename(store.root.join(&old.name), store.root.join(&probed.name))?;
            if was_default {
                store.set_default(&probed.name)?;
            }
            output::status(
                context,
                Status::Renamed,
                format_args!("{} -> {}", old.name, probed.name),
            );
        }
    }
    if all && let Some(name) = store.prune_stale_default(args.dry_run)? {
        output::status(
            context,
            if args.dry_run {
                Status::Checking
            } else {
                Status::Removed
            },
            format_args!(
                "stale user default {}{}",
                name,
                if args.dry_run { " (dry run)" } else { "" }
            ),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::component::create_link;
    use super::*;

    #[test]
    fn named_refresh_preserves_missing_registration_while_refresh_all_prunes_it() {
        let directory = tempfile::tempdir().unwrap();
        let store = ToolchainStore {
            root: directory.path().join("toolchains"),
        };
        let name = "api-6.0.2.130-clt-6.0.2.642";
        let registration = store.root.join(name);
        fs::create_dir_all(&registration).unwrap();
        create_link(
            &directory.path().join("removed-clt"),
            &registration.join("clt"),
        )
        .unwrap();
        store.set_default(name).unwrap();
        let context = Context {
            verbose: false,
            quiet: true,
            requested_toolchain: None,
            cwd: directory.path().to_path_buf(),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        };

        let error = refresh(
            &store,
            ToolchainRefreshArgs {
                name_or_prefix: Some(name.to_owned()),
                command: None,
                dry_run: false,
            },
            &context,
        )
        .unwrap_err();
        assert!(error.to_string().contains("toolchain unlink"));
        assert!(registration.exists());
        assert!(store.is_default(name).unwrap());

        refresh(
            &store,
            ToolchainRefreshArgs {
                name_or_prefix: None,
                command: Some(RefreshCommand::All),
                dry_run: true,
            },
            &context,
        )
        .unwrap();
        assert!(registration.exists());
        assert!(store.is_default(name).unwrap());

        refresh(
            &store,
            ToolchainRefreshArgs {
                name_or_prefix: None,
                command: Some(RefreshCommand::All),
                dry_run: false,
            },
            &context,
        )
        .unwrap();
        assert!(!registration.exists());
        assert_eq!(store.default_name().unwrap(), None);
    }
}
