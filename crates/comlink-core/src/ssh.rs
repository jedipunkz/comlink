//! SSH transport (DESIGN.md §6, §7).
//!
//! Connects to sshd, verifies the host key against a [`HostKeyStore`],
//! authenticates with public keys, and runs the agent bridge command over an
//! exec channel whose stdin/stdout carry the comlink protocol.

use std::any::Any;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, Handle};
use russh::keys::agent::client::AgentClient;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{ChannelStream, client::Msg};

use crate::wait::UserWait;

pub const DEFAULT_PORT: u16 = 22;
pub const DEFAULT_AGENT_COMMAND: &str = "comlink-agent bridge";
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const KEEPALIVE_MAX: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("ssh: {0}")]
    Protocol(#[from] russh::Error),
    #[error("connect to {host}:{port}: {source}")]
    Connect {
        host: String,
        port: u16,
        source: std::io::Error,
    },
    #[error("connect to {host}:{port}: timed out")]
    ConnectTimeout { host: String, port: u16 },
    #[error(
        "HOST KEY FOR {host}:{port} HAS CHANGED (now {fingerprint}). Refusing to connect. \
         If the change is expected, remove the old entry from the known hosts store."
    )]
    HostKeyChanged {
        host: String,
        port: u16,
        fingerprint: String,
    },
    #[error("unknown host key for {host}:{port} ({fingerprint}); not accepted")]
    HostKeyUnknown {
        host: String,
        port: u16,
        fingerprint: String,
    },
    #[error("host key store: {0}")]
    HostKeyStore(String),
    #[error("authentication as {user} failed (tried: {})", tried.join(", "))]
    AuthFailed { user: String, tried: Vec<String> },
    #[error("exec of agent command failed: {0}")]
    Exec(String),
}

impl SshError {
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            SshError::HostKeyChanged { .. }
                | SshError::HostKeyUnknown { .. }
                | SshError::HostKeyStore(_)
                | SshError::AuthFailed { .. }
        )
    }
}

/// How to authenticate. Methods are tried in order until one succeeds.
#[derive(Clone)]
pub enum SshAuth {
    /// OpenSSH private key file.
    KeyFile {
        path: PathBuf,
        passphrase: Option<String>,
    },
    /// An in-memory private key (e.g. decrypted by the Android app).
    Key(Arc<PrivateKey>),
    /// Keys offered by the agent at `$SSH_AUTH_SOCK`.
    Agent,
    /// The `password` method, then `keyboard-interactive` answered with the
    /// password (servers that leave passwords to PAM).
    Password(String),
}

impl std::fmt::Debug for SshAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SshAuth::KeyFile { path, .. } => write!(f, "key file {}", path.display()),
            SshAuth::Key(_) => write!(f, "in-memory key"),
            SshAuth::Agent => write!(f, "ssh-agent"),
            SshAuth::Password(_) => write!(f, "password"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyStatus {
    Known,
    Unknown,
    Changed,
}

/// Persistent known-hosts storage. The app and the CLI provide their own.
pub trait HostKeyStore: Send + Sync {
    fn check(&self, host: &str, port: u16, key: &PublicKey) -> Result<HostKeyStatus, String>;
    fn learn(&self, host: &str, port: u16, key: &PublicKey) -> Result<(), String>;
}

/// OpenSSH-format known_hosts file (hashed entries are understood).
pub struct KnownHostsFile {
    pub path: PathBuf,
}

impl HostKeyStore for KnownHostsFile {
    /// Any recorded key for `host:port` that differs from `key` counts as
    /// `Changed`, whatever its algorithm. (`russh::keys::check_known_hosts_path`
    /// only compares keys of the same algorithm, which would let a
    /// man-in-the-middle offering another key type downgrade a known host to
    /// a first-connection prompt.)
    fn check(&self, host: &str, port: u16, key: &PublicKey) -> Result<HostKeyStatus, String> {
        if !self.path.exists() {
            return Ok(HostKeyStatus::Unknown);
        }
        let recorded = russh::keys::known_hosts::known_host_keys_path(host, port, &self.path)
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        Ok(classify(recorded.iter().map(|(_, k)| k), key))
    }

    fn learn(&self, host: &str, port: u16, key: &PublicKey) -> Result<(), String> {
        let err = |e: &dyn std::fmt::Display| format!("{}: {e}", self.path.display());
        // The host list is private: directory 0700, file 0600.
        if let Some(parent) = self.path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| err(&e))?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .map_err(|e| err(&e))?;
        russh::keys::known_hosts::learn_known_hosts_path(host, port, key, &self.path)
            .map_err(|e| err(&e))
    }
}

fn classify<'a>(
    recorded: impl Iterator<Item = &'a PublicKey>,
    offered: &PublicKey,
) -> HostKeyStatus {
    let mut any = false;
    for k in recorded {
        if k == offered {
            return HostKeyStatus::Known;
        }
        any = true;
    }
    if any {
        HostKeyStatus::Changed
    } else {
        HostKeyStatus::Unknown
    }
}

/// Algorithms offered to the server. Same as russh's defaults minus
/// SHA-1 based `ssh-rsa` host key signatures (disabled by default in
/// OpenSSH since 8.8) and minus compression, which comlink does not need.
fn preferred_algorithms() -> russh::Preferred {
    use russh::keys::{Algorithm, EcdsaCurve};
    use std::borrow::Cow;
    russh::Preferred {
        key: Cow::Owned(vec![
            Algorithm::Ed25519,
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP384,
            },
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP521,
            },
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha512),
            },
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha256),
            },
        ]),
        compression: Cow::Borrowed(&[russh::compression::NONE]),
        ..russh::Preferred::DEFAULT
    }
}

/// Information shown when asking the user to trust a new host key.
#[derive(Debug, Clone)]
pub struct HostKeyPrompt {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    /// `SHA256:...`, as printed by `ssh-keygen -lf`.
    pub fingerprint: String,
}

pub type AskFn = Arc<dyn Fn(&HostKeyPrompt) -> bool + Send + Sync>;

/// What to do with a host key that is not in the store.
#[derive(Clone)]
pub enum UnknownHostPolicy {
    Reject,
    /// Ask (blocking call); store the key if accepted.
    Ask(AskFn),
}

#[derive(Clone)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: Vec<SshAuth>,
    /// Shell command run on the server; its stdin/stdout carry the protocol.
    pub agent_command: String,
    pub host_keys: Arc<dyn HostKeyStore>,
    pub unknown_host: UnknownHostPolicy,
}

struct ClientHandler {
    host: String,
    port: u16,
    store: Arc<dyn HostKeyStore>,
    unknown: UnknownHostPolicy,
    wait: UserWait,
}

impl client::Handler for ClientHandler {
    type Error = SshError;

    async fn check_server_key(
        &mut self,
        server_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = server_key else {
            return Err(SshError::HostKeyStore(
                "host certificates are not supported".into(),
            ));
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        match self
            .store
            .check(&self.host, self.port, key)
            .map_err(SshError::HostKeyStore)?
        {
            HostKeyStatus::Known => Ok(true),
            HostKeyStatus::Changed => Err(SshError::HostKeyChanged {
                host: self.host.clone(),
                port: self.port,
                fingerprint,
            }),
            HostKeyStatus::Unknown => {
                let ask = match &self.unknown {
                    UnknownHostPolicy::Reject => None,
                    UnknownHostPolicy::Ask(f) => Some(Arc::clone(f)),
                };
                let prompt = HostKeyPrompt {
                    host: self.host.clone(),
                    port: self.port,
                    algorithm: key.algorithm().to_string(),
                    fingerprint: fingerprint.clone(),
                };
                let accepted = match ask {
                    None => false,
                    Some(f) => {
                        // Not counted against the connect timeout (#66).
                        let _asking = self.wait.begin();
                        tokio::task::spawn_blocking(move || f(&prompt))
                            .await
                            .unwrap_or(false)
                    }
                };
                if !accepted {
                    return Err(SshError::HostKeyUnknown {
                        host: self.host.clone(),
                        port: self.port,
                        fingerprint,
                    });
                }
                self.store
                    .learn(&self.host, self.port, key)
                    .map_err(SshError::HostKeyStore)?;
                Ok(true)
            }
        }
    }
}

/// Keeps the SSH session alive for as long as the connection uses it.
struct SessionKeep(#[allow(dead_code)] Handle<ClientHandler>);

/// Connect, authenticate and start the agent command. Returns the channel
/// stream and an object that must be kept alive while the stream is in use.
/// Time spent on a host key question is recorded in `wait`.
pub async fn open(
    cfg: &SshConfig,
    wait: &UserWait,
) -> Result<(ChannelStream<Msg>, Arc<dyn Any + Send + Sync>), SshError> {
    let tcp = tokio::time::timeout(
        TCP_CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect((cfg.host.as_str(), cfg.port)),
    )
    .await
    .map_err(|_| SshError::ConnectTimeout {
        host: cfg.host.clone(),
        port: cfg.port,
    })?
    .map_err(|source| SshError::Connect {
        host: cfg.host.clone(),
        port: cfg.port,
        source,
    })?;
    let _ = tcp.set_nodelay(true);

    let mut config = client::Config::default();
    config.keepalive_interval = Some(KEEPALIVE_INTERVAL);
    config.keepalive_max = KEEPALIVE_MAX;
    config.preferred = preferred_algorithms();
    let handler = ClientHandler {
        host: cfg.host.clone(),
        port: cfg.port,
        store: Arc::clone(&cfg.host_keys),
        unknown: cfg.unknown_host.clone(),
        wait: wait.clone(),
    };
    let mut handle = client::connect_stream(Arc::new(config), tcp, handler).await?;

    authenticate(&mut handle, cfg).await?;

    let channel = handle.channel_open_session().await?;
    channel
        .exec(true, cfg.agent_command.as_bytes())
        .await
        .map_err(|e| SshError::Exec(e.to_string()))?;
    let stream = channel.into_stream();
    Ok((stream, Arc::new(SessionKeep(handle))))
}

async fn authenticate(handle: &mut Handle<ClientHandler>, cfg: &SshConfig) -> Result<(), SshError> {
    let mut tried = Vec::new();
    for method in &cfg.auth {
        match method {
            SshAuth::KeyFile { path, passphrase } => {
                let key = match russh::keys::load_secret_key(path, passphrase.as_deref()) {
                    Ok(k) => k,
                    Err(e) => {
                        tried.push(format!("{} (unusable: {e})", path.display()));
                        continue;
                    }
                };
                tried.push(path.display().to_string());
                if try_key(handle, &cfg.user, Arc::new(key)).await? {
                    return Ok(());
                }
            }
            SshAuth::Key(key) => {
                tried.push("in-memory key".into());
                if try_key(handle, &cfg.user, Arc::clone(key)).await? {
                    return Ok(());
                }
            }
            SshAuth::Agent => {
                let mut agent = match AgentClient::connect_env().await {
                    Ok(a) => a,
                    Err(e) => {
                        tried.push(format!("ssh-agent (unavailable: {e})"));
                        continue;
                    }
                };
                let identities = agent.request_identities().await.unwrap_or_default();
                tried.push(format!("ssh-agent ({} keys)", identities.len()));
                for id in identities {
                    let key = id.public_key().into_owned();
                    let hash = handle.best_supported_rsa_hash().await?.flatten();
                    match handle
                        .authenticate_publickey_with(&cfg.user, key, hash, &mut agent)
                        .await
                    {
                        Ok(r) if r.success() => return Ok(()),
                        // A key the server rejects, or one the agent refuses
                        // to sign with: try the next one.
                        Ok(_) | Err(_) => {}
                    }
                }
            }
            SshAuth::Password(password) => {
                tried.push("password".into());
                if handle
                    .authenticate_password(&cfg.user, password.as_str())
                    .await?
                    .success()
                    || keyboard_interactive(handle, &cfg.user, password).await?
                {
                    return Ok(());
                }
            }
        }
    }
    Err(SshError::AuthFailed {
        user: cfg.user.clone(),
        tried,
    })
}

/// Answer hidden prompts with the password, visible ones (not asking for
/// a password) with nothing.
async fn keyboard_interactive(
    handle: &mut Handle<ClientHandler>,
    user: &str,
    password: &str,
) -> Result<bool, SshError> {
    use client::KeyboardInteractiveAuthResponse as Reply;
    let mut reply = handle
        .authenticate_keyboard_interactive_start(user, None)
        .await?;
    // Some servers send a round without prompts first; more rounds than
    // this ask for something else (e.g. a one-time code).
    for _ in 0..3 {
        let Reply::InfoRequest { prompts, .. } = reply else {
            break;
        };
        let answers = prompts
            .iter()
            .map(|p| {
                if p.echo {
                    String::new()
                } else {
                    password.to_string()
                }
            })
            .collect();
        reply = handle
            .authenticate_keyboard_interactive_respond(answers)
            .await?;
    }
    Ok(matches!(reply, Reply::Success))
}

async fn try_key(
    handle: &mut Handle<ClientHandler>,
    user: &str,
    key: Arc<PrivateKey>,
) -> Result<bool, SshError> {
    let hash = handle.best_supported_rsa_hash().await?.flatten();
    let r = handle
        .authenticate_publickey(user, PrivateKeyWithHashAlg::new(key, hash))
        .await?;
    Ok(r.success())
}

/// Default identity files tried by the CLI, like OpenSSH.
/// Result of [`check_key_file`].
#[derive(Debug, PartialEq, Eq)]
pub enum KeyFileStatus {
    /// Loads with the given passphrase (or needs none).
    Usable,
    /// Encrypted, and no passphrase was given.
    Encrypted,
    /// Unreadable, unsupported, or the passphrase is wrong.
    Unusable(String),
}

/// Load a private key file without connecting, so a client can ask for its
/// passphrase before authentication starts.
pub fn check_key_file(path: &Path, passphrase: Option<&str>) -> KeyFileStatus {
    match russh::keys::load_secret_key(path, passphrase) {
        Ok(_) => KeyFileStatus::Usable,
        Err(russh::keys::Error::KeyIsEncrypted) => KeyFileStatus::Encrypted,
        Err(e) => KeyFileStatus::Unusable(e.to_string()),
    }
}

pub fn default_identity_files() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let ssh = PathBuf::from(home).join(".ssh");
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|n| ssh.join(n))
        .filter(|p| p.exists())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    mod password {
        use super::*;
        use russh::MethodKind;
        use russh::server::{self, Auth, Response};
        use std::borrow::Cow;
        use std::time::Duration;

        struct AnyHost;
        impl HostKeyStore for AnyHost {
            fn check(&self, _: &str, _: u16, _: &PublicKey) -> Result<HostKeyStatus, String> {
                Ok(HostKeyStatus::Known)
            }
            fn learn(&self, _: &str, _: u16, _: &PublicKey) -> Result<(), String> {
                Ok(())
            }
        }

        /// Accepts "pw" through `password`, or only through
        /// `keyboard-interactive` (after a visible prompt for a name).
        struct Server {
            pam: bool,
        }
        impl server::Handler for Server {
            type Error = russh::Error;

            async fn auth_password(
                &mut self,
                _: &str,
                password: &str,
            ) -> Result<Auth, Self::Error> {
                Ok(if !self.pam && password == "pw" {
                    Auth::Accept
                } else {
                    Auth::reject()
                })
            }

            async fn auth_keyboard_interactive<'a>(
                &'a mut self,
                _: &str,
                _: &str,
                response: Option<Response<'a>>,
            ) -> Result<Auth, Self::Error> {
                if !self.pam {
                    return Ok(Auth::reject());
                }
                let Some(mut answers) = response else {
                    return Ok(Auth::Partial {
                        name: "".into(),
                        instructions: "".into(),
                        prompts: Cow::Owned(vec![
                            ("Name: ".into(), true),
                            ("Password: ".into(), false),
                        ]),
                    });
                };
                let (name, password) = (answers.next(), answers.next());
                Ok(
                    if name.as_deref() == Some(b"".as_ref())
                        && password.as_deref() == Some(b"pw".as_ref())
                    {
                        Auth::Accept
                    } else {
                        Auth::reject()
                    },
                )
            }
        }

        async fn login(pam: bool, password: &str) -> Result<(), SshError> {
            let (client_io, server_io) = tokio::io::duplex(1 << 16);
            let mut config = server::Config::default();
            config.methods = (&[MethodKind::Password, MethodKind::KeyboardInteractive][..]).into();
            config.auth_rejection_time = Duration::from_millis(1);
            config.keys = vec![PrivateKey::from(
                russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[7; 32]),
            )];
            let config = Arc::new(config);
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, server_io, Server { pam }).await {
                    let _ = session.await;
                }
            });
            let cfg = SshConfig {
                host: "test".into(),
                port: 22,
                user: "me".into(),
                auth: vec![SshAuth::Password(password.into())],
                agent_command: String::new(),
                host_keys: Arc::new(AnyHost),
                unknown_host: UnknownHostPolicy::Reject,
            };
            let handler = ClientHandler {
                host: cfg.host.clone(),
                port: cfg.port,
                store: Arc::clone(&cfg.host_keys),
                unknown: UnknownHostPolicy::Reject,
                wait: UserWait::default(),
            };
            let mut config = client::Config::default();
            config.preferred = preferred_algorithms();
            let mut handle = client::connect_stream(Arc::new(config), client_io, handler).await?;
            authenticate(&mut handle, &cfg).await
        }

        #[tokio::test]
        async fn password_and_keyboard_interactive() {
            login(false, "pw").await.unwrap();
            login(true, "pw").await.unwrap();
            for pam in [false, true] {
                let err = login(pam, "wrong").await.unwrap_err();
                assert!(matches!(err, SshError::AuthFailed { .. }), "{err:?}");
            }
        }
    }

    const ED25519_A: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
    const ED25519_B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBkSA2rZ9Kz8xgNVoLCmqFJCYwuj0GRFVYXnZtmC+Pbo";
    const ECDSA: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBEHYHmbg+jlVT+8LUuO62SBU7DWubs7YBn7dXCxhgwE9AJn8ClYaB71ySaJLhhfMCB4Ac5t40YCNhe8IvwsfVrk=";

    fn key(s: &str) -> PublicKey {
        PublicKey::from_openssh(s).unwrap()
    }

    fn store_with(lines: &str) -> (tempfile::TempDir, KnownHostsFile) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        std::fs::write(&path, lines).unwrap();
        (dir, KnownHostsFile { path })
    }

    #[test]
    fn same_key_is_known_other_key_same_type_is_changed() {
        let (_d, s) = store_with(&format!("[h]:2222 {ED25519_A}\n"));
        assert_eq!(
            s.check("h", 2222, &key(ED25519_A)).unwrap(),
            HostKeyStatus::Known
        );
        assert_eq!(
            s.check("h", 2222, &key(ED25519_B)).unwrap(),
            HostKeyStatus::Changed
        );
        assert_eq!(
            s.check("other", 2222, &key(ED25519_B)).unwrap(),
            HostKeyStatus::Unknown
        );
        assert_eq!(
            s.check("h", 22, &key(ED25519_B)).unwrap(),
            HostKeyStatus::Unknown
        );
    }

    #[test]
    fn key_of_another_algorithm_is_changed_not_unknown() {
        let (_d, s) = store_with(&format!("[h]:2222 {ED25519_A}\n"));
        assert_eq!(
            s.check("h", 2222, &key(ECDSA)).unwrap(),
            HostKeyStatus::Changed
        );
    }

    #[test]
    fn hashed_entries_are_understood() {
        // As written by `ssh-keygen -H` for [h]:2222.
        let host = "|1|AAECAwQFBgcICQoLDA0ODxAREhM=|Avm5UpIGgve3xVXVINJ50c+pB5g=";
        let (_d, s) = store_with(&format!("{host} {ED25519_A}\n"));
        assert_eq!(
            s.check("h", 2222, &key(ED25519_A)).unwrap(),
            HostKeyStatus::Known
        );
        assert_eq!(
            s.check("h", 2222, &key(ED25519_B)).unwrap(),
            HostKeyStatus::Changed
        );
    }

    #[test]
    fn learn_creates_private_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let s = KnownHostsFile {
            path: dir.path().join("sub/known_hosts"),
        };
        s.learn("h", 2222, &key(ED25519_A)).unwrap();
        assert_eq!(
            s.check("h", 2222, &key(ED25519_A)).unwrap(),
            HostKeyStatus::Known
        );
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&s.path), 0o600);
        assert_eq!(mode(s.path.parent().unwrap()), 0o700);
    }

    #[test]
    fn check_key_file_reports_encryption_and_bad_passphrase() {
        use russh::keys::ssh_key::{Cipher, Kdf, LineEnding};
        let plain = PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(
            &[9; 32],
        ));
        // One bcrypt round keeps the test fast; the salt is fixed so no RNG is needed.
        let kdf = Kdf::Bcrypt {
            salt: vec![1; 16],
            rounds: 1,
        };
        let encrypted = plain
            .encrypt_with(Cipher::Aes256Ctr, kdf, 7, "secret")
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, k: &PrivateKey| {
            let path = dir.path().join(name);
            std::fs::write(&path, k.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
            path
        };
        let plain_path = write("plain", &plain);
        let enc_path = write("enc", &encrypted);

        assert_eq!(check_key_file(&plain_path, None), KeyFileStatus::Usable);
        assert_eq!(check_key_file(&enc_path, None), KeyFileStatus::Encrypted);
        assert_eq!(
            check_key_file(&enc_path, Some("secret")),
            KeyFileStatus::Usable
        );
        assert!(matches!(
            check_key_file(&enc_path, Some("wrong")),
            KeyFileStatus::Unusable(_)
        ));
        assert!(matches!(
            check_key_file(&dir.path().join("missing"), None),
            KeyFileStatus::Unusable(_)
        ));
    }
}
