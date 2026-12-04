//! SSH transport (DESIGN.md §6, §7).
//!
//! Connects to sshd, verifies the host key against a [`HostKeyStore`],
//! authenticates with public keys, and runs the agent bridge command over an
//! exec channel whose stdin/stdout carry the comlink protocol.

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, Handle};
use russh::keys::agent::client::AgentClient;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{ChannelStream, client::Msg};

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
}

impl std::fmt::Debug for SshAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SshAuth::KeyFile { path, .. } => write!(f, "key file {}", path.display()),
            SshAuth::Key(_) => write!(f, "in-memory key"),
            SshAuth::Agent => write!(f, "ssh-agent"),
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
    fn check(&self, host: &str, port: u16, key: &PublicKey) -> Result<HostKeyStatus, String> {
        if !self.path.exists() {
            return Ok(HostKeyStatus::Unknown);
        }
        match russh::keys::check_known_hosts_path(host, port, key, &self.path) {
            Ok(true) => Ok(HostKeyStatus::Known),
            Ok(false) => Ok(HostKeyStatus::Unknown),
            Err(russh::keys::Error::KeyChanged { .. }) => Ok(HostKeyStatus::Changed),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }

    fn learn(&self, host: &str, port: u16, key: &PublicKey) -> Result<(), String> {
        russh::keys::known_hosts::learn_known_hosts_path(host, port, key, &self.path)
            .map_err(|e| format!("{}: {e}", self.path.display()))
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
                    Some(f) => tokio::task::spawn_blocking(move || f(&prompt))
                        .await
                        .unwrap_or(false),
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
pub async fn open(
    cfg: &SshConfig,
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

    let config = Arc::new(client::Config {
        keepalive_interval: Some(KEEPALIVE_INTERVAL),
        keepalive_max: KEEPALIVE_MAX,
        ..Default::default()
    });
    let handler = ClientHandler {
        host: cfg.host.clone(),
        port: cfg.port,
        store: Arc::clone(&cfg.host_keys),
        unknown: cfg.unknown_host.clone(),
    };
    let mut handle = client::connect_stream(config, tcp, handler).await?;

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
        }
    }
    Err(SshError::AuthFailed {
        user: cfg.user.clone(),
        tried,
    })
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
