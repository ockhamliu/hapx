use anyhow::Result;

use crate::{context::Context, project::Project};

pub fn handle(context: &Context) -> Result<()> {
    let project = Project::discover(&context.cwd)?;
    let toolchain = context.toolchain()?;
    super::build::hvigor(context, &toolchain, &project.root, &clean_args())
}

fn clean_args() -> [&'static str; 4] {
    ["clean", "--analyze=normal", "--parallel", "--no-daemon"]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_uses_a_non_daemon_parallel_hvigor_invocation() {
        assert_eq!(
            clean_args(),
            ["clean", "--analyze=normal", "--parallel", "--no-daemon"]
        );
    }
}
