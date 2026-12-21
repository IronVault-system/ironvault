//! Pre/post backup hook execution.
//!
//! Hook commands are explicit, trusted configuration entries executed by the
//! agent with the agent's own privileges (via the platform shell). They are
//! intended for application dumps/quiescing and cleanup; they are never
//! supplied by the server.

use std::process::Command;

use anyhow::{bail, Context};

pub(crate) struct HookContext<'a> {
    pub agent_id: &'a str,
    pub job: &'a str,
    pub run_id: &'a str,
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", command]);
        cmd
    }
}

fn output_excerpt(bytes: &[u8]) -> String {
    const LIMIT: usize = 4000;
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.chars().count() <= LIMIT {
        trimmed.to_string()
    } else {
        let tail: String = trimmed
            .chars()
            .rev()
            .take(LIMIT)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("...{tail}")
    }
}

/// Run hook commands in order. The first failing command aborts the phase with
/// an error including the phase, command, exit status, and bounded output.
pub(crate) fn run_commands(
    phase: &str,
    commands: &[String],
    context: &HookContext<'_>,
) -> anyhow::Result<()> {
    for (index, command) in commands.iter().enumerate() {
        let mut cmd = shell_command(command);
        cmd.env("IRONVAULT_AGENT_ID", context.agent_id)
            .env("IRONVAULT_JOB", context.job)
            .env("IRONVAULT_RUN_ID", context.run_id)
            .env("IRONVAULT_HOOK", phase)
            .env("IRONVAULT_HOOK_INDEX", (index + 1).to_string());
        let output = cmd
            .output()
            .with_context(|| format!("{phase} hook {} could not start: {command}", index + 1))?;
        if !output.status.success() {
            let status = output
                .status
                .code()
                .map(|code| format!("exit code {code}"))
                .unwrap_or_else(|| "terminated by signal".to_string());
            let stderr = output_excerpt(&output.stderr);
            let stdout = output_excerpt(&output.stdout);
            let mut message = format!("{phase} hook {} failed ({status}): {command}", index + 1);
            if !stderr.is_empty() {
                message.push_str(&format!("\nstderr: {stderr}"));
            }
            if !stdout.is_empty() {
                message.push_str(&format!("\nstdout: {stdout}"));
            }
            bail!(message);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context<'a>() -> HookContext<'a> {
        HookContext {
            agent_id: "agent-1",
            job: "docs",
            run_id: "run-123",
        }
    }

    #[test]
    fn runs_commands_in_order_with_environment() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker.txt");
        let commands = vec![
            format!(
                "printf '%s|%s|%s|%s\\n' \"$IRONVAULT_AGENT_ID\" \"$IRONVAULT_JOB\" \"$IRONVAULT_RUN_ID\" \"$IRONVAULT_HOOK\" > '{}'",
                marker.display()
            ),
            format!("printf 'second\\n' >> '{}'", marker.display()),
        ];
        run_commands("pre_backup", &commands, &context()).unwrap();
        let text = std::fs::read_to_string(marker).unwrap();
        assert_eq!(text, "agent-1|docs|run-123|pre_backup\nsecond\n");
    }

    #[test]
    fn failed_command_reports_phase_status_and_output() {
        let err = run_commands(
            "post_backup",
            &["echo hook-out; echo hook-err >&2; exit 7".to_string()],
            &context(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("post_backup hook 1 failed"));
        assert!(err.contains("exit code 7"));
        assert!(err.contains("stderr: hook-err"));
        assert!(err.contains("stdout: hook-out"));
    }

    #[test]
    fn empty_command_list_is_noop() {
        run_commands("pre_backup", &[], &context()).unwrap();
    }
}
