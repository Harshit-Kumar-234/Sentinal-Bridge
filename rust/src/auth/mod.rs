//! Auth module: Zero-approval hardware trust & Wake-on-LAN.
//! Uses Ed25519 challenge-response and 256-bit Master Passkey.

use anyhow::{anyhow, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use parking_lot::Mutex;
use rand::rngs::OsRng;
use rand::RngCore;
use std::sync::Arc;

/// 256-bit Master Passkey constant shared across Sentinel devices.
pub const MASTER_PASSKEY: [u8; 32] = *b"SENTINEL_PASSKEY_256_MASTER_KEY!";

/// Deterministic 256-bit private seed for the trusted tablet client.
pub const TRUSTED_TABLET_SEED: [u8; 32] = *b"SENTINEL_TABLET_ED25519_SECRET_!";

/// Public key of the trusted tablet client derived deterministically from TRUSTED_TABLET_SEED.
pub fn get_trusted_tablet_pubkey() -> [u8; 32] {
    let signing_key = SigningKey::from_bytes(&TRUSTED_TABLET_SEED);
    signing_key.verifying_key().to_bytes()
}

/// Create the canonical challenge data to be signed: `nonce || MASTER_PASSKEY`.
pub fn build_challenge_payload(nonce: &[u8; 32]) -> [u8; 64] {
    let mut payload = [0u8; 64];
    payload[..32].copy_from_slice(nonce);
    payload[32..].copy_from_slice(&MASTER_PASSKEY);
    payload
}

#[derive(Debug, Clone)]
pub struct AuthState {
    pub is_authenticated: bool,
    pub remote_peer_id: Option<String>,
}

pub struct AuthManager {
    state: Arc<Mutex<AuthState>>,
    signing_key: SigningKey,
}

impl Default for AuthManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthManager {
    /// Initialize with deterministic trusted tablet seed (or generate for custom nodes).
    pub fn new() -> Self {
        let signing_key = SigningKey::from_bytes(&TRUSTED_TABLET_SEED);
        Self {
            state: Arc::new(Mutex::new(AuthState {
                is_authenticated: false,
                remote_peer_id: None,
            })),
            signing_key,
        }
    }

    /// Generate 32-byte cryptographically secure random nonce for zero-click challenge.
    pub fn generate_challenge_nonce() -> [u8; 32] {
        let mut nonce = [0u8; 32];
        OsRng.fill_bytes(&mut nonce);
        nonce
    }

    pub fn verifying_key_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    /// Sign the canonical challenge payload `nonce || MASTER_PASSKEY`.
    pub fn sign_challenge(&self, nonce: &[u8; 32]) -> [u8; 64] {
        let payload = build_challenge_payload(nonce);
        let sig: Signature = self.signing_key.sign(&payload);
        sig.to_bytes()
    }

    /// Verify tablet client challenge signature against `TRUSTED_TABLET_PUBKEY`.
    pub fn verify_tablet_response(
        nonce: &[u8; 32],
        client_pubkey: &[u8; 32],
        signature_bytes: &[u8; 64],
    ) -> Result<bool> {
        let expected_pubkey = get_trusted_tablet_pubkey();
        if client_pubkey != &expected_pubkey {
            return Err(anyhow!("Untrusted tablet public key. Zero-approval rejected."));
        }

        let verifying_key = VerifyingKey::from_bytes(client_pubkey)
            .map_err(|e| anyhow!("Invalid Ed25519 public key: {e}"))?;
        let payload = build_challenge_payload(nonce);
        let signature = Signature::from_bytes(signature_bytes);

        verifying_key
            .verify(&payload, &signature)
            .map_err(|e| anyhow!("Cryptographic signature verification failed: {e}"))?;

        Ok(true)
    }

    /// Sign the pre-shared master passkey payload for synchronous 1-roundtrip handshake.
    pub fn sign_auth_hello(&self) -> [u8; 64] {
        let mut msg = [0u8; 32 + 19];
        msg[..32].copy_from_slice(&MASTER_PASSKEY);
        msg[32..].copy_from_slice(b"SENTINEL_AUTH_HELLO");
        let sig: Signature = self.signing_key.sign(&msg);
        sig.to_bytes()
    }

    /// Verify synchronous 1-roundtrip AUTH_HELLO signature against trusted tablet public key.
    pub fn verify_auth_hello(sig_bytes: &[u8; 64]) -> Result<bool> {
        let expected_pubkey = get_trusted_tablet_pubkey();
        let verifying_key = VerifyingKey::from_bytes(&expected_pubkey)
            .map_err(|e| anyhow!("Invalid Ed25519 public key: {e}"))?;
        let mut msg = [0u8; 32 + 19];
        msg[..32].copy_from_slice(&MASTER_PASSKEY);
        msg[32..].copy_from_slice(b"SENTINEL_AUTH_HELLO");
        let signature = Signature::from_bytes(sig_bytes);

        verifying_key
            .verify(&msg, &signature)
            .map_err(|e| anyhow!("Zero-click auth verification failed: {e}"))?;

        Ok(true)
    }

    pub fn set_authenticated(&self, peer_id: String) {
        let mut s = self.state.lock();
        s.is_authenticated = true;
        s.remote_peer_id = Some(peer_id);
    }

    pub fn is_authenticated(&self) -> bool {
        self.state.lock().is_authenticated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zero_click_challenge_response_handshake() {
        let host_nonce = AuthManager::generate_challenge_nonce();
        let client_auth = AuthManager::new();

        // Client signs nonce || MASTER_PASSKEY
        let client_pubkey = client_auth.verifying_key_bytes();
        let signature = client_auth.sign_challenge(&host_nonce);

        // Host verifies
        let is_valid = AuthManager::verify_tablet_response(&host_nonce, &client_pubkey, &signature).unwrap();
        assert!(is_valid);

        // Tampered nonce should fail
        let mut tampered_nonce = host_nonce;
        tampered_nonce[0] ^= 0xFF;
        assert!(AuthManager::verify_tablet_response(&tampered_nonce, &client_pubkey, &signature).is_err());

        // Untrusted pubkey should fail
        let untrusted_pubkey = [0x42u8; 32];
        assert!(AuthManager::verify_tablet_response(&host_nonce, &untrusted_pubkey, &signature).is_err());
    }
}
