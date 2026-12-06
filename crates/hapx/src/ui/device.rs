//! The injectable device boundary of the UI domain.
//!
//! This is the only UI module that knows both a [`Context`] and a
//! [`process::CommandExecutor`]. It runs the plans the pure owners build:
//!
//! * [`dump`] — run the compound layout command and parse its document;
//! * [`windows`] — read and parse the device window table;
//! * [`inject`] — send one `uitest uiInput` action through the silent channel.
//!
//! Tests drive these operations with a recording executor.

use std::{fs, path::Path};

use anyhow::{Context as _, Result};
use serde_json::Value;

use super::{layout, transfer::TransferPlan, window};
use crate::{context::Context, process};

pub(crate) fn transfer(
    context: &Context,
    plan: &TransferPlan,
    executor: &impl process::CommandExecutor,
) -> Result<Vec<u8>> {
    let result = executor
        .capture(context, &plan.create)
        .map(|_| ())
        .and_then(|()| executor.capture(context, &plan.receive).map(|_| ()))
        .and_then(|()| {
            fs::read(&plan.local)
                .with_context(|| format!("failed to read {}", plan.local.display()))
        });
    let remote_cleanup = executor
        .capture(context, &plan.cleanup)
        .context("failed to clean remote screenshot file")
        .map(|_| ());
    let local_cleanup = match fs::remove_file(&plan.local) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to clean local temporary file {}",
                plan.local.display()
            )
        }),
    };
    match (result, remote_cleanup, local_cleanup) {
        (Err(error), _, _) => Err(error),
        (Ok(_), Err(error), _) | (Ok(_), Ok(()), Err(error)) => Err(error),
        (Ok(bytes), Ok(()), Ok(())) => Ok(bytes),
    }
}

/// Dump the device layout and parse it into the raw document the model reads.
pub(crate) fn dump(
    context: &Context,
    hdc: &Path,
    serial: &str,
    window: Option<u32>,
    executor: &impl process::CommandExecutor,
) -> Result<Value> {
    let command = layout::dump_command(hdc, serial, window, std::process::id());
    let output = crate::device::capture_hdc_query(context, &command, executor)?;
    let (logs, payload) = layout::split_output(&output)?;
    report_tool_logs(context, logs);
    layout::parse_dump(payload.as_bytes())
}

pub(crate) fn report_tool_logs(context: &Context, logs: &str) {
    let logs = logs.trim();
    if context.verbose && !logs.is_empty() {
        crate::output::stderr(logs);
        crate::output::stderr_line("");
    }
}

/// Read the device window table through the shared capture channel.
///
/// `hidumper` output is data, not progress: the caller formats it, so the
/// capture channel is used and `--verbose` still forwards the command line.
pub(crate) fn windows(
    context: &Context,
    hdc: &Path,
    serial: &str,
    executor: &impl process::CommandExecutor,
) -> Result<window::Snapshot> {
    let raw =
        crate::device::capture_hdc_query(context, &window::discovery_plan(hdc, serial), executor)?;
    Ok(window::parse(&raw))
}

/// Inject one `uitest uiInput` action through the silent channel.
///
/// The device acknowledges an input action on its own stdout; that
/// acknowledgement is neither hapx's result nor, on success, a diagnostic, so
/// the shared silent channel drops it and `--verbose` forwards it to stderr.
pub(crate) fn inject(
    context: &Context,
    hdc: &Path,
    serial: &str,
    args: &[String],
    executor: &impl process::CommandExecutor,
) -> Result<()> {
    let mut command = vec!["-t".into(), serial.into(), "shell".into()];
    command.extend_from_slice(args);
    executor.run_silently(
        context,
        &crate::device::apply_server_reuse(&process::CommandSpec::new(hdc).args(command)),
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use anyhow::anyhow;

    use super::{inject, transfer, windows};
    use crate::{
        process,
        ui::{
            test_support::{Invocation, RecordingExecutor, context},
            transfer::TransferPlan,
        },
    };

    #[test]
    fn legacy_screenshot_fallback_cleans_local_file_after_create_failure() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("partial.png");
        fs::write(&local, b"partial").unwrap();
        let plan = TransferPlan {
            create: process::CommandSpec::new("/sdk/hdc").args(["snapshot"]),
            receive: process::CommandSpec::new("/sdk/hdc").args(["file", "recv"]),
            cleanup: process::CommandSpec::new("/sdk/hdc").args(["shell", "rm"]),
            local: local.clone(),
        };
        let executor =
            RecordingExecutor::with_results([Err(anyhow!("snapshot failed")), Ok(String::new())]);

        let error = transfer(&context(), &plan, &executor).unwrap_err();

        assert_eq!(error.to_string(), "snapshot failed");
        assert!(!local.exists());
        assert_eq!(
            *executor.invocations.borrow(),
            [
                Invocation::Capture(plan.create),
                Invocation::Capture(plan.cleanup),
            ]
        );
    }

    #[test]
    fn layout_dump_uses_one_compound_hdc_call() {
        let response = concat!(
            "DumpLayout saved to:/data/local/tmp/hapx-layout-42.json\n",
            "\n__HAPX_LAYOUT_DUMP_STATUS__ 0\n",
            "__HAPX_LAYOUT_OUTPUT__\n",
            r#"{"attributes":{"type":"Root","bounds":"[0,0][1320,2232]"}}"#,
            "\n\n__HAPX_LAYOUT_READ_STATUS__ 0\n",
        );
        let executor = RecordingExecutor::with_results([Ok(response.to_owned())]);
        let value = super::dump(
            &context(),
            Path::new("/sdk/hdc"),
            "device-1",
            Some(10),
            &executor,
        )
        .unwrap();
        assert_eq!(value["attributes"]["type"], "Root");
        let invocations = executor.invocations.borrow();
        assert_eq!(invocations.len(), 1);
        assert!(matches!(
            &invocations[0],
            Invocation::Capture(spec)
                if spec.args.iter().any(|arg| arg.to_string_lossy().contains("dumpLayout"))
                    && spec.args.iter().any(|arg| arg.to_string_lossy().contains("cat"))
                    && spec.args.iter().any(|arg| arg.to_string_lossy().contains("rm"))
        ));
    }

    #[test]
    fn window_discovery_captures_the_hidumper_table() {
        let raw = "WindowName DisplayId Pid WinId Type\nMainWindow 0 100 10 1\n\
                   Focus window: 10\n";
        let executor = RecordingExecutor::with_results([Ok(raw.to_owned())]);

        let snapshot = windows(&context(), Path::new("/sdk/hdc"), "device-1", &executor).unwrap();

        assert_eq!(snapshot.windows[0].id, "10");
        let invocations = executor.invocations.borrow();
        assert_eq!(invocations.len(), 1);
        assert!(matches!(
            &invocations[0],
            Invocation::Capture(spec)
                if spec.program == Path::new("/sdk/hdc")
                    && spec.args.contains(&"hidumper".into())
                    && spec.args.contains(&"WindowManagerService".into())
        ));
    }

    #[test]
    fn input_injection_uses_the_silent_channel_for_every_action() {
        for args in [
            vec!["uitest", "uiInput", "click", "100", "100"],
            vec!["uitest", "uiInput", "text", "hello"],
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let executor = RecordingExecutor::with_results([Ok("No Error\n".to_owned())]);

            inject(
                &context(),
                Path::new("/sdk/hdc"),
                "device-1",
                &args,
                &executor,
            )
            .unwrap();

            let expected = std::iter::once("-t".to_owned())
                .chain(std::iter::once("device-1".to_owned()))
                .chain(std::iter::once("shell".to_owned()))
                .chain(args.clone());
            assert_eq!(
                *executor.invocations.borrow(),
                [Invocation::Silent(
                    process::CommandSpec::new("/sdk/hdc").args(expected)
                )],
                "action {args:?}"
            );
        }
    }

    #[test]
    fn input_injection_failure_keeps_the_device_diagnostic() {
        let executor = RecordingExecutor::with_results([Err(anyhow!(
            "uitest uiInput click failed: device offline"
        ))]);

        let error = inject(
            &context(),
            Path::new("/sdk/hdc"),
            "device-1",
            &[
                "uitest".to_owned(),
                "uiInput".to_owned(),
                "click".to_owned(),
            ],
            &executor,
        )
        .unwrap_err();

        assert!(error.to_string().contains("device offline"), "{error}");
    }
}
