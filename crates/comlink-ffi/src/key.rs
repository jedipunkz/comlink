//! Device key generation (DESIGN.md §4.4, §7.2).

use russh::keys::ssh_key::LineEnding;
use russh::keys::ssh_key::private::{Ed25519Keypair, Ed25519PrivateKey};
use russh::keys::{PrivateKey, decode_secret_key};

use crate::ComlinkError;

/// A new key pair in OpenSSH format.
#[derive(Debug, Clone, uniffi::Record)]
pub struct GeneratedKey {
    /// `-----BEGIN OPENSSH PRIVATE KEY-----` (unencrypted; the app encrypts
    /// it before storing).
    pub private_key_openssh: String,
    /// `ssh-ed25519 AAAA... comment`, for `authorized_keys`.
    pub public_key_openssh: String,
}

/// Generate an Ed25519 key from the system random source.
#[uniffi::export]
pub fn generate_ed25519_key(comment: String) -> Result<GeneratedKey, ComlinkError> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut seed = [0u8; Ed25519PrivateKey::BYTE_SIZE];
    SystemRandom::new()
        .fill(&mut seed)
        .map_err(|_| invalid("system random source failed"))?;
    let mut key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
    seed.fill(0);
    key.set_comment(comment);
    let private_key_openssh = key.to_openssh(LineEnding::LF).map_err(invalid)?.to_string();
    let public_key_openssh = key.public_key().to_openssh().map_err(invalid)?;
    Ok(GeneratedKey {
        private_key_openssh,
        public_key_openssh,
    })
}

/// The `authorized_keys` line of an OpenSSH private key.
#[uniffi::export]
pub fn public_key_of(private_key_openssh: String) -> Result<String, ComlinkError> {
    let key = parse_private_key(&private_key_openssh)?;
    key.public_key().to_openssh().map_err(invalid)
}

pub(crate) fn parse_private_key(openssh: &str) -> Result<PrivateKey, ComlinkError> {
    decode_secret_key(openssh, None).map_err(invalid)
}

fn invalid(e: impl std::fmt::Display) -> ComlinkError {
    ComlinkError::InvalidKey {
        message: e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_key_round_trips() {
        let a = generate_ed25519_key("phone".into()).unwrap();
        assert!(
            a.private_key_openssh
                .starts_with("-----BEGIN OPENSSH PRIVATE KEY-----")
        );
        assert!(a.public_key_openssh.starts_with("ssh-ed25519 "));
        assert!(a.public_key_openssh.ends_with(" phone"));
        assert_eq!(
            public_key_of(a.private_key_openssh.clone()).unwrap(),
            a.public_key_openssh
        );
        let b = generate_ed25519_key("phone".into()).unwrap();
        assert_ne!(a.public_key_openssh, b.public_key_openssh);
    }

    #[test]
    fn garbage_is_an_invalid_key() {
        assert!(matches!(
            public_key_of("nope".into()),
            Err(ComlinkError::InvalidKey { .. })
        ));
    }
}
