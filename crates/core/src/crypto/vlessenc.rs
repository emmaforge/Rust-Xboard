//! VLESS Encryption (`xray vlessenc`) keypair generation.
//!
//! Produces the exact pair `xray vlessenc` prints, without shelling out to
//! Xray:
//!
//! ```text
//! decryption: mlkem768x25519plus.native.600s.<base64url seed | private key>
//! encryption: mlkem768x25519plus.native.0rtt.<base64url public key>
//! ```
//!
//! Two static authentications exist (same as `xray vlessenc` — "Choose one
//! Authentication to use, do not mix them"):
//!
//! - `mlkem768` (default, post-quantum): the decryption string carries a
//!   random 64-byte seed (`d || z`); the encapsulation (public) key is
//!   derived from it with FIPS 203 key generation, exactly like Go's
//!   `crypto/mlkem.NewDecapsulationKey768(seed)` in Xray's `mlkem768.go`.
//!   The derived public key is 1184 bytes.
//! - `x25519` (not post-quantum): the decryption string carries a random
//!   32-byte private key (RFC 7748 clamped, like Xray's `genCurve25519`);
//!   the encryption string carries the matching 32-byte public key.
//!
//! The ephemeral per-connection handshake is ML-KEM-768 + X25519 either
//! way, so the handshake itself is post-quantum safe regardless; the
//! authentication choice only decides whether the *static* key can be
//! broken by a future quantum computer to impersonate the server.
//!
//! # No domain in these strings
//!
//! Verified against Xray-core source (`main/commands/all/vlessenc.go`,
//! `main/commands/all/mlkem768.go`, `infra/conf/vless.go`, and the official
//! VLESS docs): the `encryption` / `decryption` strings carry **only**
//! method / mode / rtt-or-ticket / padding / key material. There is no
//! domain segment, and the domain plays no part in key derivation —
//! `xray vlessenc` takes no arguments at all. The camouflage domain lives
//! in the Reality `server_name` (SNI), a separate node field. A domain must
//! never be embedded in these strings: Xray's inbound validation requires
//! every key segment to base64-decode to exactly 32 or 64 bytes, so a
//! domain segment would be misparsed as padding or rejected outright.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ml_kem::{DecapsulationKey, MlKem768};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::crypto::ech::x25519_public_from_private;
use crate::error::{AppError, AppResult};

/// Static authentication for a VLESS Encryption keypair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VlessencAuth {
    /// ML-KEM-768 (post-quantum). Default.
    Mlkem768,
    /// X25519 (not post-quantum).
    X25519,
}

impl VlessencAuth {
    /// Parses the `auth` request value; `None` / empty defaults to ML-KEM-768.
    pub fn parse(value: Option<&str>) -> AppResult<Self> {
        match value.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::Mlkem768),
            Some("mlkem768") => Ok(Self::Mlkem768),
            Some("x25519") => Ok(Self::X25519),
            Some(other) => Err(AppError::validation(format!(
                "unsupported vlessenc auth `{other}` (expected mlkem768 or x25519)"
            ))),
        }
    }

    /// Serialized form used in [`VlessencKeyPair::auth`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mlkem768 => "mlkem768",
            Self::X25519 => "x25519",
        }
    }
}

/// A matching VLESS Encryption keypair, byte-for-byte the same shape
/// `xray vlessenc` prints: the server `decryption` string and the client
/// `encryption` string for one node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct VlessencKeyPair {
    /// Static authentication in use: `mlkem768` or `x25519`.
    pub auth: String,
    /// Server inbound string: `mlkem768x25519plus.native.600s.<base64url seed|private key>`.
    pub decryption: String,
    /// Client outbound string: `mlkem768x25519plus.native.0rtt.<base64url public key>`.
    pub encryption: String,
}

/// Generates a fresh VLESS Encryption keypair for `auth`.
///
/// The two strings are a real keypair, not two independent random blobs:
/// the `encryption` public key is derived from the `decryption` seed /
/// private key, so an Xray server configured with `decryption` accepts
/// clients configured with `encryption`.
pub fn generate_vlessenc_key_pair(auth: VlessencAuth) -> AppResult<VlessencKeyPair> {
    match auth {
        VlessencAuth::Mlkem768 => {
            let mut seed = [0u8; 64];
            rand::rng().fill(&mut seed);
            Ok(build_mlkem768_pair(&seed))
        }
        VlessencAuth::X25519 => {
            let mut private_key = [0u8; 32];
            rand::rng().fill(&mut private_key);
            Ok(build_x25519_pair(&private_key))
        }
    }
}

/// Builds the ML-KEM-768 pair from a 64-byte seed (`d || z`), mirroring
/// Go's `mlkem.NewDecapsulationKey768(seed)` used by `xray vlessenc` /
/// `xray mlkem768`: the encapsulation key is derived deterministically
/// from the seed with FIPS 203 key generation.
pub fn build_mlkem768_pair(seed: &[u8; 64]) -> VlessencKeyPair {
    let dk = DecapsulationKey::<MlKem768>::from_seed((*seed).into());
    // `KeyExport::to_bytes` yields the 1184-byte encapsulation key.
    use ml_kem::kem::KeyExport;
    let public_key = dk.encapsulation_key().to_bytes();
    VlessencKeyPair {
        auth: VlessencAuth::Mlkem768.as_str().to_string(),
        decryption: format!(
            "mlkem768x25519plus.native.600s.{}",
            URL_SAFE_NO_PAD.encode(seed)
        ),
        encryption: format!(
            "mlkem768x25519plus.native.0rtt.{}",
            URL_SAFE_NO_PAD.encode(public_key.as_slice())
        ),
    }
}

/// Builds the X25519 pair from a 32-byte private key, mirroring Xray's
/// `genCurve25519`: the scalar is RFC 7748 clamped before the public key
/// is derived.
pub fn build_x25519_pair(private_key: &[u8; 32]) -> VlessencKeyPair {
    let mut clamped = *private_key;
    clamped[0] &= 248;
    clamped[31] &= 127;
    clamped[31] |= 64;
    let public_key = x25519_public_from_private(&clamped);
    VlessencKeyPair {
        auth: VlessencAuth::X25519.as_str().to_string(),
        decryption: format!(
            "mlkem768x25519plus.native.600s.{}",
            URL_SAFE_NO_PAD.encode(clamped)
        ),
        encryption: format!(
            "mlkem768x25519plus.native.0rtt.{}",
            URL_SAFE_NO_PAD.encode(public_key)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use ml_kem::kem::{Decapsulate, Encapsulate, KeyExport};

    fn b64_decode_len(s: &str) -> usize {
        B64.decode(s).unwrap().len()
    }

    fn split_key(s: &str) -> Vec<&str> {
        s.split('.').collect()
    }

    #[test]
    fn mlkem768_pair_matches_xray_vlessenc_shape() {
        let pair = generate_vlessenc_key_pair(VlessencAuth::Mlkem768).unwrap();
        assert_eq!(pair.auth, "mlkem768");

        let dec = split_key(&pair.decryption);
        assert_eq!(dec.len(), 4);
        assert_eq!(dec[0], "mlkem768x25519plus");
        assert_eq!(dec[1], "native");
        assert_eq!(dec[2], "600s");
        // ML-KEM-768 seed: 64 bytes -> 86 raw-base64url chars.
        assert_eq!(dec[3].len(), 86);
        assert_eq!(b64_decode_len(dec[3]), 64);

        let enc = split_key(&pair.encryption);
        assert_eq!(enc.len(), 4);
        assert_eq!(enc[0], "mlkem768x25519plus");
        assert_eq!(enc[1], "native");
        assert_eq!(enc[2], "0rtt");
        // ML-KEM-768 encapsulation key: 1184 bytes -> 1579 raw-base64url chars.
        assert_eq!(enc[3].len(), 1579);
        assert_eq!(b64_decode_len(enc[3]), 1184);
    }

    #[test]
    fn mlkem768_seed_derives_encapsulation_key_deterministically() {
        // Same seed must always derive the same public key (FIPS 203
        // keygen is deterministic) — this is the property Xray relies on
        // when it re-derives the keypair from the stored seed.
        let seed = [0x42u8; 64];
        let a = build_mlkem768_pair(&seed);
        let b = build_mlkem768_pair(&seed);
        assert_eq!(a, b);

        let other = build_mlkem768_pair(&[0x43u8; 64]);
        assert_ne!(a.encryption, other.encryption);
        assert_ne!(a.decryption, other.decryption);
    }

    #[test]
    fn mlkem768_encaps_decaps_round_trip_proves_pairing() {
        // The generated encryption (public) key and decryption (seed)
        // must be a real keypair: encapsulating to the public key and
        // decapsulating with the seed-derived private key yields the
        // same shared secret.
        let pair = generate_vlessenc_key_pair(VlessencAuth::Mlkem768).unwrap();
        let seed_b64 = split_key(&pair.decryption)[3];
        let seed_bytes = B64.decode(seed_b64).unwrap();
        let seed: [u8; 64] = seed_bytes.try_into().unwrap();
        let dk = DecapsulationKey::<MlKem768>::from_seed(seed.into());

        let ek_bytes = B64.decode(split_key(&pair.encryption)[3]).unwrap();
        assert_eq!(
            dk.encapsulation_key().to_bytes().as_slice(),
            ek_bytes.as_slice()
        );

        let (ct, shared_enc) = dk
            .encapsulation_key()
            .encapsulate_with_rng(&mut rand::rng());
        let shared_dec = dk.decapsulate(&ct);
        assert_eq!(shared_enc, shared_dec);
    }

    #[test]
    fn mlkem768_two_generations_differ() {
        let a = generate_vlessenc_key_pair(VlessencAuth::Mlkem768).unwrap();
        let b = generate_vlessenc_key_pair(VlessencAuth::Mlkem768).unwrap();
        assert_ne!(a.decryption, b.decryption);
        assert_ne!(a.encryption, b.encryption);
    }

    #[test]
    fn x25519_pair_matches_xray_vlessenc_shape() {
        let pair = generate_vlessenc_key_pair(VlessencAuth::X25519).unwrap();
        assert_eq!(pair.auth, "x25519");

        let dec = split_key(&pair.decryption);
        assert_eq!(dec.len(), 4);
        assert_eq!(dec[0], "mlkem768x25519plus");
        assert_eq!(dec[1], "native");
        assert_eq!(dec[2], "600s");
        // X25519 private key: 32 bytes -> 43 raw-base64url chars.
        assert_eq!(dec[3].len(), 43);
        assert_eq!(b64_decode_len(dec[3]), 32);

        let enc = split_key(&pair.encryption);
        assert_eq!(enc.len(), 4);
        assert_eq!(enc[2], "0rtt");
        assert_eq!(enc[3].len(), 43);
        assert_eq!(b64_decode_len(enc[3]), 32);

        // The public key must be the X25519 scalar mult of the private key.
        let priv_bytes = B64.decode(dec[3]).unwrap();
        let priv_key: [u8; 32] = priv_bytes.try_into().unwrap();
        assert_eq!(
            x25519_public_from_private(&priv_key).as_slice(),
            B64.decode(enc[3]).unwrap().as_slice()
        );
    }

    #[test]
    fn x25519_two_generations_differ() {
        let a = generate_vlessenc_key_pair(VlessencAuth::X25519).unwrap();
        let b = generate_vlessenc_key_pair(VlessencAuth::X25519).unwrap();
        assert_ne!(a.decryption, b.decryption);
        assert_ne!(a.encryption, b.encryption);
    }

    #[test]
    fn auth_parse_defaults_and_rejects_unknown() {
        assert_eq!(VlessencAuth::parse(None).unwrap(), VlessencAuth::Mlkem768);
        assert_eq!(
            VlessencAuth::parse(Some("")).unwrap(),
            VlessencAuth::Mlkem768
        );
        assert_eq!(
            VlessencAuth::parse(Some("mlkem768")).unwrap(),
            VlessencAuth::Mlkem768
        );
        assert_eq!(
            VlessencAuth::parse(Some("x25519")).unwrap(),
            VlessencAuth::X25519
        );
        assert!(VlessencAuth::parse(Some("bogus")).is_err());
    }
}
