use anyhow::{bail, Result};
use std::io::{self, BufRead, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    Prompt,
    Deny,
    Allow,
}

pub fn confirm_shell_execution(mode: ApprovalMode, command: &str, cwd: &str) -> Result<()> {
    match mode {
        ApprovalMode::Allow => Ok(()),
        ApprovalMode::Deny => bail!("shell execution denied by approval policy"),
        ApprovalMode::Prompt => {
            eprintln!("[APPROVAL REQUIRED] cwd={cwd}");
            eprintln!("  cmd: {command}");
            eprint!("Execute? [y/N]: ");
            io::stderr().flush()?;

            let mut line = String::new();
            io::stdin().lock().read_line(&mut line)?;
            match line.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => Ok(()),
                _ => bail!("shell execution rejected by user"),
            }
        }
    }
}
