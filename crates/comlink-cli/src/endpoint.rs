//! Builds the client endpoint from command-line options.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Args;
use comlink_core::Endpoint;
use comlink_core::ssh::{
    DEFAULT_AGENT_COMMAND, DEFAULT_PORT, HostKeyPrompt, KeyFileStatus, KnownHostsFile, SshAuth,
    SshConfig, UnknownHostPolicy, check_key_file, default_identity_files,
};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;

#[derive(Debug, Args)]
pub struct EndpointArgs {
    /// Connect over SSH: [user@]host[:port]. Without it, the agent on this
    /// machine is used.
    #[arg(long, env = "COMLINK_SSH", value_name = "[USER@]HOST[:PORT]")]
    pub ssh: Option<String>,

    /// SSH port (overrides the port in --ssh).
    #[arg(short = 'p', long)]
    pub port: Option<u16>,

    /// SSH private key file; repeatable. Asks for the passphrase of an
    /// encrypted key. Default: ssh-agent, then
    /// ~/.ssh/id_ed25519, id_ecdsa, id_rsa.
    #[arg(short = 'i', long = "identity", value_name = "FILE")]
    pub identities: Vec<PathBuf>,

    /// Command run on the server over SSH.
    #[arg(long, default_value = DEFAULT_AGENT_COMMAND)]
    pub agent_command: String,

    /// Known hosts file. Default: ~/.config/comlink/known_hosts.
    #[arg(long, value_name = "FILE")]
    pub known_hosts: Option<PathBuf>,

    /// Local mode: connect to this daemon socket directly instead of running
    /// `comlink-agent bridge`.
    #[arg(long, value_name = "PATH", conflicts_with = "ssh")]
    pub socket: Option<PathBuf>,
}

/// Parsed `[user@]host[:port]`. IPv6 addresses go in brackets: `[::1]:22`.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
}

pub fn parse_target(s: &str) -> Result<Target> {
    let (user, rest) = match s.rsplit_once('@') {
        Some((u, r)) if !u.is_empty() => (Some(u.to_string()), r),
        Some(_) => bail!("empty user in {s:?}"),
        None => (None, s),
    };
    let (host, port) = if let Some(after) = rest.strip_prefix('[') {
        let (h, tail) = after
            .split_once(']')
            .with_context(|| format!("missing ']' in {s:?}"))?;
        let port = match tail {
            "" => None,
            t => Some(
                t.strip_prefix(':')
                    .with_context(|| format!("expected ':port' after ']' in {s:?}"))?,
            ),
        };
        (h.to_string(), port)
    } else {
        match rest.split_once(':') {
            Some((h, p)) if !p.contains(':') => (h.to_string(), Some(p)),
            Some(_) => bail!("IPv6 addresses must be written in brackets: [{rest}]"),
            None => (rest.to_string(), None),
        }
    };
    if host.is_empty() {
        bail!("empty host in {s:?}");
    }
    let port = port
        .map(|p| {
            p.parse::<u16>()
                .with_context(|| format!("invalid port {p:?}"))
        })
        .transpose()?;
    Ok(Target { user, host, port })
}

fn default_known_hosts() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(base.join("comlink").join("known_hosts"))
}

/// OpenSSH-style confirmation on the terminal. Only an explicit "yes" accepts.
fn ask_on_terminal(p: &HostKeyPrompt) -> bool {
    if !std::io::stdin().is_terminal() {
        eprintln!(
            "Host key for [{}]:{} is unknown ({} {}) and stdin is not a terminal; refusing.",
            p.host, p.port, p.algorithm, p.fingerprint
        );
        return false;
    }
    let mut err = std::io::stderr();
    let _ = write!(
        err,
        "The authenticity of host '[{}]:{}' can't be established.\n\
         {} key fingerprint is {}.\n\
         Are you sure you want to continue connecting (yes/no)? ",
        p.host, p.port, p.algorithm, p.fingerprint
    );
    let _ = err.flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    line.trim() == "yes"
}

const PASSPHRASE_TRIES: usize = 3;

/// Auth method for an `-i` key. An encrypted key gets its passphrase asked on
/// the terminal, up to three tries like OpenSSH. An empty answer, three wrong
/// ones, or no terminal leave it without a passphrase: authentication then
/// reports it as unusable and moves on to the next key.
fn identity_auth(path: &Path, interactive: bool) -> Result<SshAuth> {
    let without = || SshAuth::KeyFile {
        path: path.to_path_buf(),
        passphrase: None,
    };
    if !interactive
        || !std::io::stdin().is_terminal()
        || check_key_file(path, None) != KeyFileStatus::Encrypted
    {
        return Ok(without());
    }
    let prompt = format!("Enter passphrase for key '{}': ", path.display());
    for _ in 0..PASSPHRASE_TRIES {
        let pass = read_hidden(&prompt)?;
        if pass.is_empty() {
            break;
        }
        if check_key_file(path, Some(&pass)) == KeyFileStatus::Usable {
            return Ok(SshAuth::KeyFile {
                path: path.to_path_buf(),
                passphrase: Some(pass),
            });
        }
        eprintln!("Bad passphrase.");
    }
    Ok(without())
}

/// Read a line from the terminal without echoing it. Ctrl-C aborts.
fn read_hidden(prompt: &str) -> Result<String> {
    let mut err = std::io::stderr();
    write!(err, "{prompt}")?;
    err.flush()?;
    terminal::enable_raw_mode()?;
    let line = read_hidden_raw();
    // Restore the terminal before acting on the result, error or not.
    let restored = terminal::disable_raw_mode();
    eprintln!();
    restored?;
    line?.context("passphrase entry cancelled")
}

/// Key loop of [`read_hidden`], run in raw mode. `None` means cancelled.
fn read_hidden_raw() -> Result<Option<String>> {
    let mut line = String::new();
    loop {
        let Event::Key(k) = event::read()? else {
            continue;
        };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Enter => return Ok(Some(line)),
            KeyCode::Char('c') if ctrl => return Ok(None),
            KeyCode::Backspace => {
                line.pop();
            }
            KeyCode::Char(c) if !ctrl => line.push(c),
            _ => {}
        }
    }
}

impl EndpointArgs {
    /// `interactive`: ask about unknown host keys (otherwise reject them).
    pub fn build(&self, interactive: bool) -> Result<Endpoint> {
        let Some(ssh) = &self.ssh else {
            if let Some(sock) = &self.socket {
                return Ok(Endpoint::Unix(sock.clone()));
            }
            return Ok(Endpoint::Command(vec![
                "comlink-agent".into(),
                "bridge".into(),
            ]));
        };
        let t = parse_target(ssh)?;
        let port = match (self.port, t.port) {
            (Some(a), Some(b)) if a != b => bail!("conflicting ports: -p {a} and {ssh}"),
            (Some(p), _) | (None, Some(p)) => p,
            (None, None) => DEFAULT_PORT,
        };
        let user = match t.user {
            Some(u) => u,
            None => std::env::var("USER").context("no user in --ssh and $USER is not set")?,
        };
        let auth = if self.identities.is_empty() {
            let mut a = Vec::new();
            if std::env::var_os("SSH_AUTH_SOCK").is_some() {
                a.push(SshAuth::Agent);
            }
            a.extend(
                default_identity_files()
                    .into_iter()
                    .map(|path| SshAuth::KeyFile {
                        path,
                        passphrase: None,
                    }),
            );
            if a.is_empty() {
                bail!("no SSH keys: start ssh-agent, create ~/.ssh/id_ed25519, or pass -i FILE");
            }
            a
        } else {
            self.identities
                .iter()
                .map(|path| identity_auth(path, interactive))
                .collect::<Result<_>>()?
        };
        let known_hosts = match &self.known_hosts {
            Some(p) => p.clone(),
            None => default_known_hosts()?,
        };
        let unknown_host = if interactive {
            UnknownHostPolicy::Ask(Arc::new(ask_on_terminal))
        } else {
            UnknownHostPolicy::Reject
        };
        Ok(Endpoint::Ssh(Arc::new(SshConfig {
            host: t.host,
            port,
            user,
            auth,
            agent_command: self.agent_command.clone(),
            host_keys: Arc::new(KnownHostsFile { path: known_hosts }),
            unknown_host,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(user: Option<&str>, host: &str, port: Option<u16>) -> Target {
        Target {
            user: user.map(Into::into),
            host: host.into(),
            port,
        }
    }

    #[test]
    fn parses_targets() {
        assert_eq!(parse_target("host").unwrap(), t(None, "host", None));
        assert_eq!(
            parse_target("me@host").unwrap(),
            t(Some("me"), "host", None)
        );
        assert_eq!(
            parse_target("me@host:2222").unwrap(),
            t(Some("me"), "host", Some(2222))
        );
        assert_eq!(parse_target("[::1]:22").unwrap(), t(None, "::1", Some(22)));
        assert_eq!(
            parse_target("a@b@host").unwrap(),
            t(Some("a@b"), "host", None)
        );
    }

    #[test]
    fn rejects_bad_targets() {
        for bad in [
            "",
            "@host",
            "me@",
            "host:",
            "host:99999",
            "::1",
            "[::1",
            "[::1]x",
        ] {
            assert!(parse_target(bad).is_err(), "{bad:?} should fail");
        }
    }
}
