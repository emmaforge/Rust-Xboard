pub mod ech;
pub mod password;
pub mod vlessenc;

use sha2::{Digest, Sha256};
use subtle::{Choice, ConstantTimeEq};

/// Length-leak-free constant-time string comparison (`H7` / `M11` / `L1`):
/// Hashes both inputs into fixed 32-byte SHA-256 digests so comparison execution time
/// never short-circuits on differing string lengths, combined in constant time with equal-length check.
pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    let digest_a = Sha256::digest(a.as_bytes());
    let digest_b = Sha256::digest(b.as_bytes());
    let hashes_eq = digest_a[..].ct_eq(&digest_b[..]);
    let len_eq = Choice::from(u8::from(a.len() == b.len()));
    (hashes_eq & len_eq).into()
}

/// Computes lowercase SHA-256 hex digest (used for Sanctum `personal_access_tokens` lookup).
pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(digest)
}
