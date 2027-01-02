//! Smoke tests for the shipped CLI process, not a duplicate Clap schema.

use std::{
    error::Error,
    process::{Command, Output},
};

fn gitforge(args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_gitforge"))
        .args(args)
        .output()
}

#[test]
fn root_help_lists_every_top_level_command() -> Result<(), Box<dyn Error>> {
    let output = gitforge(&["--help"])?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8_lossy(&output.stdout);
    for command in [
        "auth", "admin", "repo", "git", "pipeline", "runner", "sync", "check", "review",
    ] {
        assert!(help.contains(command), "root help omits {command}");
    }
    Ok(())
}

#[test]
fn every_top_level_command_help_renders() -> Result<(), Box<dyn Error>> {
    for command in [
        "auth", "admin", "repo", "git", "pipeline", "runner", "sync", "check", "review",
    ] {
        let output = gitforge(&[command, "--help"])?;
        assert!(
            output.status.success(),
            "`gitforge {command} --help` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.stdout.is_empty(),
            "`gitforge {command} --help` returned empty output"
        );
    }
    Ok(())
}

#[test]
fn version_is_available_without_a_server() -> Result<(), Box<dyn Error>> {
    let output = gitforge(&["--version"])?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("gitforge "));
    Ok(())
}

#[test]
fn invalid_invocations_return_usage_errors_instead_of_panicking() -> Result<(), Box<dyn Error>> {
    for args in [
        &["admin", "--username", "nobody"][..],
        &["pipeline", "--ref", "main"][..],
        &["pipeline", "--file", "/tmp/missing.yml"][..],
        &["__bad-command__"][..],
    ] {
        let output = gitforge(args)?;
        assert_eq!(
            output.status.code(),
            Some(2),
            "`gitforge {}` returned an unexpected status: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Usage:"),
            "`gitforge {}` did not explain the usage error",
            args.join(" ")
        );
    }
    Ok(())
}
