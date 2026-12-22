use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::{
    context::Context,
    process::{CommandExecutor, CommandSpec},
    toolchain::Toolchain,
};

pub(crate) fn verify_artifacts(
    context: &Context,
    toolchain: &Toolchain,
    artifacts: &[PathBuf],
    executor: &impl CommandExecutor,
) -> Result<()> {
    let scratch =
        tempfile::tempdir().context("failed to create signature verification directory")?;
    for (index, artifact) in artifacts.iter().enumerate() {
        let spec = verification_plan(
            &toolchain.java(),
            &toolchain.hap_sign_tool(),
            artifact,
            scratch.path(),
            index,
        );
        executor.run(context, &spec).with_context(|| {
            format!(
                "signature verification failed for {}; rebuild with valid signingConfigs",
                artifact.display()
            )
        })?;
    }
    Ok(())
}

fn verification_plan(
    java: &Path,
    tool: &Path,
    artifact: &Path,
    scratch: &Path,
    index: usize,
) -> CommandSpec {
    CommandSpec::new(java)
        .args([
            "-jar".into(),
            tool.as_os_str().to_owned(),
            "verify-app".into(),
            "-inFile".into(),
            artifact.as_os_str().to_owned(),
            "-outCertChain".into(),
            scratch.join(format!("{index}.cer")).into_os_string(),
            "-outProfile".into(),
            scratch.join(format!("{index}.p7b")).into_os_string(),
        ])
        .named("HAP signature verification")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, fs};

    struct Recorder {
        calls: RefCell<Vec<CommandSpec>>,
        fail_at: Option<usize>,
    }
    impl CommandExecutor for Recorder {
        fn run(&self, _context: &Context, spec: &CommandSpec) -> Result<()> {
            self.calls.borrow_mut().push(spec.clone());
            for index in [6, 8] {
                fs::write(Path::new(&spec.args[index]), "verification output")?;
            }
            if self.fail_at == Some(self.calls.borrow().len()) {
                anyhow::bail!("invalid signature");
            }
            Ok(())
        }
        fn capture(&self, _context: &Context, _spec: &CommandSpec) -> Result<String> {
            unreachable!()
        }
        fn replace(&self, _context: &Context, _spec: &CommandSpec) -> Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn verification_preserves_arguments_propagates_failure_and_cleans_outputs() {
        for fail_at in [None, Some(1), Some(2)] {
            let recorder = Recorder {
                calls: RefCell::default(),
                fail_at,
            };
            let context = Context {
                verbose: false,
                quiet: true,
                requested_toolchain: None,
                cwd: PathBuf::from("/project"),
                proxy: Default::default(),
                http: Default::default(),
                language_mode: None,
            };
            let toolchain = Toolchain {
                kind: "ide".into(),
                main: String::new(),
                name: "verify-test".into(),
                root: PathBuf::from("/sdk with spaces"),
                sdk: String::new(),
                status: String::new(),
            };
            let result = verify_artifacts(
                &context,
                &toolchain,
                &["/app with spaces.hap".into(), "/shared.hsp".into()],
                &recorder,
            );
            assert_eq!(result.is_err(), fail_at.is_some());
            if let Err(error) = result {
                assert!(format!("{error:#}").contains("invalid signature"));
            }
            let calls = recorder.calls.borrow();
            assert_eq!(calls.len(), fail_at.unwrap_or(2));
            assert_eq!(calls[0].args[1], toolchain.hap_sign_tool());
            assert_eq!(calls[0].args[2], "verify-app");
            assert_eq!(calls[0].args[4], "/app with spaces.hap");
            for call in calls.iter() {
                let output = Path::new(&call.args[6]);
                assert!(!output.exists());
                assert!(!output.parent().unwrap().exists());
            }
        }
    }
}
