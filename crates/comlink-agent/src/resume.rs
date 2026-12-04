//! `comlink-agent resume-exec`: register a resume command for this
//! process, then become the program (DESIGN.md §5.7).

use std::ffi::CString;
use std::io::Write;

use anyhow::{Context, bail};

use crate::term::MAX_RESUME_COMMAND;

/// Quote `args` for a POSIX shell.
pub fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if !a.is_empty()
                && a.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./=:,@%+".contains(&b))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The registration sequence for process `pid`.
pub fn registration(token: &str, pid: u32, command: &str) -> Vec<u8> {
    format!("\x1b]7737;resume;{token};{pid};{command}\x07").into_bytes()
}

/// Register, then exec `command`. Returns only on failure. Outside a
/// comlink pane (no token) the program is run without registering.
pub fn exec(resume: Option<String>, command: &[String]) -> anyhow::Error {
    match try_exec(resume, command) {
        Ok(never) => match never {},
        Err(e) => e,
    }
}

fn try_exec(
    resume: Option<String>,
    command: &[String],
) -> anyhow::Result<std::convert::Infallible> {
    let Some(program) = command.first() else {
        bail!("no program given");
    };
    let resume = resume.unwrap_or_else(|| shell_join(command));
    if resume.len() > MAX_RESUME_COMMAND || resume.contains(['\x07', '\x1b']) {
        bail!(
            "the resume command must be at most {MAX_RESUME_COMMAND} bytes without control sequences"
        );
    }
    if let Ok(token) = std::env::var("COMLINK_PANE_TOKEN") {
        // The terminal, even if stdout is redirected.
        let mut tty = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/tty")
            .context("open /dev/tty")?;
        tty.write_all(&registration(&token, std::process::id(), &resume))?;
        tty.flush()?;
    }
    let argv: Vec<CString> = command
        .iter()
        .map(|a| CString::new(a.as_str()))
        .collect::<Result<_, _>>()
        .context("argument contains a NUL byte")?;
    let err = nix::unistd::execvp(&argv[0], &argv).unwrap_err();
    Err(err).with_context(|| format!("run {program}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{ResumeRequest, TermModel};

    #[test]
    fn quotes_only_what_needs_it() {
        let args = ["claude", "--model=x", "it's", "", "a b"].map(String::from);
        assert_eq!(shell_join(&args), r"claude --model=x 'it'\''s' '' 'a b'");
    }

    #[test]
    fn registration_is_understood_by_the_terminal_model() {
        let mut t = TermModel::new(10, 3, 0, Some("tok".into()));
        t.process(&registration("tok", 99, "claude --continue; echo ok"));
        assert_eq!(
            t.take_resume(),
            Some(ResumeRequest {
                pid: 99,
                command: "claude --continue; echo ok".into()
            })
        );
    }
}
