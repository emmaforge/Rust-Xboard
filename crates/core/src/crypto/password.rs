use std::sync::{Arc, LazyLock};

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use md5::Md5;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::crypto::constant_time_eq_str;
use crate::error::{AppError, AppResult};

/// Maximum allowed plaintext password byte length to prevent CPU/memory DoS (`H9` / `L13`).
pub const MAX_PASSWORD_BYTES: usize = 128;

/// Resolves the password hashing concurrency cap from `PASSWORD_HASH_MAX_CONCURRENCY` or host CPU parallelism.
pub fn resolve_password_hash_max_concurrency() -> usize {
    let default_cap = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(2, 16);
    std::env::var("PASSWORD_HASH_MAX_CONCURRENCY")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default_cap)
        .clamp(1, 64)
}

/// Bounded concurrency permit pool so concurrent Argon2id/Bcrypt operations never starve Tokio workers (`H9`).
static PASSWORD_CPU_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(resolve_password_hash_max_concurrency())));

/// Executes a blocking password CPU task while holding an owned semaphore permit *inside* the
/// `spawn_blocking` closure so cancelling the outer request future never releases the permit
/// before the underlying Argon2id/Bcrypt hash finishes.
async fn run_blocking_with_permit<F, T>(semaphore: Arc<Semaphore>, task: F) -> AppResult<T>
where
    F: FnOnce() -> AppResult<T> + Send + 'static,
    T: Send + 'static,
{
    let permit = semaphore
        .acquire_owned()
        .await
        .map_err(|_| AppError::Internal(anyhow::anyhow!("Password semaphore closed")))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        task()
    })
    .await
    .map_err(|err| AppError::Internal(anyhow::anyhow!("Password blocking task panicked: {err}")))?
}

/// Precomputed Argon2id PHC hash used to equalize timing when a login email does not exist (`H1`).
static DUMMY_ARGON2_HASH: LazyLock<String> = LazyLock::new(|| {
    Argon2::default()
        .hash_password(b"xboard_dummy_timing_equalization_secret")
        .map(|h| h.to_string())
        .unwrap_or_default()
});

/// Validates a new or updated password (`8..=128` chars and `<= 128` UTF-8 bytes) (`L13`).
pub fn validate_new_password(password: &str) -> AppResult<()> {
    if password.is_empty() {
        return Err(AppError::validation("Password can not be empty"));
    }
    let char_count = password.chars().count();
    if char_count < 8 {
        return Err(AppError::validation(
            "Password must be at least 8 characters",
        ));
    }
    if char_count > MAX_PASSWORD_BYTES || password.len() > MAX_PASSWORD_BYTES {
        return Err(AppError::validation(
            "Password must not exceed 128 characters",
        ));
    }
    Ok(())
}

/// Validates a login password input without blocking legacy `< 8` char accounts (`L14`),
/// while still enforcing `<= 128` bytes to block oversized DoS inputs (`H9`).
pub fn validate_login_password(password: &str) -> AppResult<()> {
    if password.is_empty() {
        return Err(AppError::validation("Password can not be empty"));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(AppError::validation(
            "Password must not exceed 128 characters",
        ));
    }
    Ok(())
}

/// Result of verifying a user's plaintext password against stored database credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordVerifyOutcome {
    /// Whether the supplied plaintext password matched.
    pub valid: bool,
    /// `true` when the stored credential uses a legacy algorithm (`md5`, `sha256`, salted variants,
    /// or low-cost hash) and must be transparently upgraded to Argon2id on login.
    pub needs_rehash: bool,
}

/// Hashes a new or upgraded password synchronously using Argon2id PHC string format (`$argon2id$v=19$...`).
pub fn hash_password_argon2(password: &str) -> AppResult<String> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(AppError::validation(
            "Password must not exceed 128 characters",
        ));
    }
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|err| AppError::Internal(anyhow::anyhow!("Argon2 password hashing failed: {err}")))
}

/// Non-blocking Argon2id hashing executed on Tokio's blocking threadpool under a bounded semaphore (`H9`).
pub async fn hash_password_argon2_async(password: &str) -> AppResult<String> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(AppError::validation(
            "Password must not exceed 128 characters",
        ));
    }
    let owned = password.to_string();
    run_blocking_with_permit(Arc::clone(&PASSWORD_CPU_SEMAPHORE), move || {
        hash_password_argon2(&owned)
    })
    .await
}

/// Alias for `hash_password_argon2`.
pub fn hash_password(password: &str) -> AppResult<String> {
    hash_password_argon2(password)
}

/// Hashes a password with Bcrypt (`$2b$12$...`), provided for legacy compatibility tests/tools.
pub fn hash_password_bcrypt(password: &str) -> AppResult<String> {
    bcrypt::hash(password, bcrypt::DEFAULT_COST)
        .map_err(|err| AppError::Internal(anyhow::anyhow!("Bcrypt password hashing failed: {err}")))
}

/// Verifies a plaintext password against Xboard's full matrix of modern and legacy formats:
/// - Explicit `password_algo` (`md5`, `sha256`, `md5salt`, `sha256salt`) from `Helper::multiPasswordVerify`
/// - Modern Argon2 (`$argon2id$`, `$argon2i$`, `$argon2d$`)
/// - PHP `password_hash` Bcrypt (`$2y$`, `$2b$`, `$2a$`)
pub fn verify_password(
    password: &str,
    stored_hash: &str,
    password_algo: Option<&str>,
    password_salt: Option<&str>,
) -> AppResult<PasswordVerifyOutcome> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Ok(PasswordVerifyOutcome {
            valid: false,
            needs_rehash: false,
        });
    }
    let algo = password_algo.map(str::trim).filter(|s| !s.is_empty());

    match algo {
        Some("md5") => {
            let computed = hex::encode(Md5::digest(password.as_bytes()));
            let valid = constant_time_eq_str(&computed, &stored_hash.to_ascii_lowercase());
            Ok(PasswordVerifyOutcome {
                valid,
                needs_rehash: valid,
            })
        }
        Some("sha256") => {
            let computed = hex::encode(Sha256::digest(password.as_bytes()));
            let valid = constant_time_eq_str(&computed, &stored_hash.to_ascii_lowercase());
            Ok(PasswordVerifyOutcome {
                valid,
                needs_rehash: valid,
            })
        }
        Some("md5salt") => {
            let salt = password_salt.unwrap_or("");
            let mut hasher = Md5::new();
            hasher.update(password.as_bytes());
            hasher.update(salt.as_bytes());
            let computed = hex::encode(hasher.finalize());
            let valid = constant_time_eq_str(&computed, &stored_hash.to_ascii_lowercase());
            Ok(PasswordVerifyOutcome {
                valid,
                needs_rehash: valid,
            })
        }
        Some("sha256salt") => {
            let salt = password_salt.unwrap_or("");
            let mut hasher = Sha256::new();
            hasher.update(password.as_bytes());
            hasher.update(salt.as_bytes());
            let computed = hex::encode(hasher.finalize());
            let valid = constant_time_eq_str(&computed, &stored_hash.to_ascii_lowercase());
            Ok(PasswordVerifyOutcome {
                valid,
                needs_rehash: valid,
            })
        }
        Some(unknown) => Err(AppError::Internal(anyhow::anyhow!(
            "Unsupported legacy password_algo: {unknown}"
        ))),
        None => verify_modern_password(password, stored_hash),
    }
}

/// Returns true for the legacy hash algorithms inherited from the PHP panel
/// (`md5`, `sha256`, `md5salt`, `sha256salt`). Used by the `legacy_password_verify_enabled`
/// kill-switch (F-18) and by callers that need to know a stored hash is legacy.
pub fn is_legacy_password_algo(password_algo: Option<&str>) -> bool {
    matches!(
        password_algo.map(str::trim).filter(|s| !s.is_empty()),
        Some("md5") | Some("sha256") | Some("md5salt") | Some("sha256salt")
    )
}

/// Non-blocking password verification executed on `spawn_blocking` under a bounded semaphore (`H9`).
///
/// L-4: a legacy hash verifies in well under a millisecond while a modern Argon2id
/// verify (or the dummy verify run for unknown emails) takes ~50–100 ms — that gap is
/// a timing oracle for "does this account still have a legacy hash?". When the stored
/// algo is legacy, a dummy Argon2id verify is run in addition, so a legacy login takes
/// about as long as a modern one regardless of whether the password was right.
pub async fn verify_password_async(
    password: &str,
    stored_hash: &str,
    password_algo: Option<&str>,
    password_salt: Option<&str>,
) -> AppResult<PasswordVerifyOutcome> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Ok(PasswordVerifyOutcome {
            valid: false,
            needs_rehash: false,
        });
    }
    let pw = password.to_string();
    let hash = stored_hash.to_string();
    let algo = password_algo.map(str::to_string);
    let salt = password_salt.map(str::to_string);
    let is_legacy = is_legacy_password_algo(algo.as_deref());
    let outcome = run_blocking_with_permit(Arc::clone(&PASSWORD_CPU_SEMAPHORE), move || {
        verify_password(&pw, &hash, algo.as_deref(), salt.as_deref())
    })
    .await?;
    if is_legacy {
        // L-4 timing equalization (see doc comment above). The dummy Argon2 verify
        // runs through the blocking verifier directly — NOT via
        // `dummy_verify_password_async`, which calls back into this function and
        // would make it async-recursive (E0733).
        let sample = password.to_string();
        let dummy_hash = DUMMY_ARGON2_HASH.clone();
        let _ = run_blocking_with_permit(Arc::clone(&PASSWORD_CPU_SEMAPHORE), move || {
            verify_modern_password(&sample, &dummy_hash)
        })
        .await;
    }
    Ok(outcome)
}

/// Performs a dummy Argon2id verification on `spawn_blocking` when a user email is not found,
/// preventing timing-based account enumeration (`H1`).
pub async fn dummy_verify_password_async(password: &str) {
    // Q-L1: `&password[..MAX_PASSWORD_BYTES]` is a byte-index slice and
    // panics when byte 128 falls inside a multi-byte UTF-8 character
    // (`byte index 128 is not a char boundary`). Truncate on a char
    // boundary instead (back off at most 3 bytes: the longest UTF-8
    // character is 4 bytes), so the dummy Argon2id verify still runs
    // (timing equalization) for any input.
    let sample = if password.len() > MAX_PASSWORD_BYTES {
        let mut end = MAX_PASSWORD_BYTES;
        while !password.is_char_boundary(end) {
            end -= 1;
        }
        &password[..end]
    } else {
        password
    };
    let dummy_hash = DUMMY_ARGON2_HASH.clone();
    let _ = verify_password_async(sample, &dummy_hash, None, None).await;
}

fn verify_modern_password(password: &str, stored_hash: &str) -> AppResult<PasswordVerifyOutcome> {
    if stored_hash.starts_with("$argon2") {
        let parsed = PasswordHash::new(stored_hash).map_err(|err| {
            AppError::Internal(anyhow::anyhow!("Malformed Argon2 PHC string: {err}"))
        })?;
        let valid = Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok();
        return Ok(PasswordVerifyOutcome {
            valid,
            needs_rehash: false,
        });
    }

    if stored_hash.starts_with("$2y$")
        || stored_hash.starts_with("$2b$")
        || stored_hash.starts_with("$2a$")
    {
        let valid = bcrypt::verify(password, stored_hash).unwrap_or(false);
        return Ok(PasswordVerifyOutcome {
            valid,
            needs_rehash: false,
        });
    }

    Ok(PasswordVerifyOutcome {
        valid: false,
        needs_rehash: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argon2_roundtrip_succeeds() {
        let hash = hash_password_argon2("S3cureP@ssw0rd!").unwrap();
        assert!(hash.starts_with("$argon2id$"));

        let ok = verify_password("S3cureP@ssw0rd!", &hash, None, None).unwrap();
        assert!(ok.valid);
        assert!(!ok.needs_rehash);

        let bad = verify_password("wrong-password", &hash, None, None).unwrap();
        assert!(!bad.valid);
    }

    #[test]
    fn php_2y_bcrypt_compatibility_works() {
        let php_hash = "$2y$10$92IXUNpkjO0rOQ5byMi.Ye4oKoEa3Ro9llC/.og/at2.uheWG/igi";
        let ok = verify_password("password", php_hash, None, None).unwrap();
        assert!(ok.valid);
        assert!(!ok.needs_rehash);

        let wrong = verify_password("not-password", php_hash, None, None).unwrap();
        assert!(!wrong.valid);
    }

    #[test]
    fn legacy_md5_and_sha256_salted_variants_verify_and_flag_rehash() {
        let plain = "xboard123";
        let salt = "s@lt99";

        let md5_hash = hex::encode(Md5::digest(plain.as_bytes()));
        let res_md5 = verify_password(plain, &md5_hash, Some("md5"), None).unwrap();
        assert!(res_md5.valid && res_md5.needs_rehash);

        let sha256_hash = hex::encode(Sha256::digest(format!("{plain}{salt}").as_bytes()));
        let res_sha256_salt =
            verify_password(plain, &sha256_hash, Some("sha256salt"), Some(salt)).unwrap();
        assert!(res_sha256_salt.valid && res_sha256_salt.needs_rehash);

        let bad = verify_password("wrong", &sha256_hash, Some("sha256salt"), Some(salt)).unwrap();
        assert!(!bad.valid && !bad.needs_rehash);
    }

    /// F-18: the legacy-algo predicate covers exactly the four migrated formats.
    #[test]
    fn legacy_password_algo_predicate() {
        for algo in ["md5", "sha256", "md5salt", "sha256salt", " md5 "] {
            assert!(
                is_legacy_password_algo(Some(algo)),
                "{algo} must count as legacy"
            );
        }
        assert!(!is_legacy_password_algo(None));
        assert!(!is_legacy_password_algo(Some("")));
        assert!(!is_legacy_password_algo(Some("argon2id")));
        assert!(!is_legacy_password_algo(Some("bcrypt")));
    }

    /// L-4: a legacy verify via the async path still returns the right outcome
    /// (timing equalization is done by the extra dummy Argon2 verify inside).
    #[tokio::test]
    async fn legacy_verify_async_still_verifies_and_flags_rehash() {
        let md5_hash = hex::encode(Md5::digest("xboard123".as_bytes()));
        let ok = verify_password_async("xboard123", &md5_hash, Some("md5"), None)
            .await
            .unwrap();
        assert!(ok.valid && ok.needs_rehash);
        let bad = verify_password_async("nope", &md5_hash, Some("md5"), None)
            .await
            .unwrap();
        assert!(!bad.valid);
    }

    #[tokio::test]
    async fn async_argon2_and_length_bounds_work() {
        assert!(validate_new_password("short").is_err());
        assert!(validate_new_password(&"a".repeat(129)).is_err());
        assert!(validate_login_password("short6").is_ok());
        assert!(validate_login_password(&"a".repeat(129)).is_err());

        let hash = hash_password_argon2_async("AsyncSafePass#123")
            .await
            .unwrap();
        let outcome = verify_password_async("AsyncSafePass#123", &hash, None, None)
            .await
            .unwrap();
        assert!(outcome.valid);
    }

    /// Q-L1: truncating an overlong password for the dummy verify must not
    /// panic when byte 128 falls inside a multi-byte UTF-8 character
    /// (the old `&password[..128]` byte slice panicked with
    /// `byte index 128 is not a char boundary` on these inputs).
    #[tokio::test]
    async fn dummy_verify_does_not_panic_on_multibyte_boundary() {
        // 127 ASCII bytes + a 3-byte char: byte 128 is inside the char.
        let straddling = format!("{}€", "a".repeat(127));
        assert_eq!(straddling.len(), 130);
        assert!(!straddling.is_char_boundary(128));
        dummy_verify_password_async(&straddling).await;

        // 43 three-byte chars (129 bytes): byte 128 is inside the 43rd char.
        let multibyte = "中".repeat(43);
        assert_eq!(multibyte.len(), 129);
        assert!(!multibyte.is_char_boundary(128));
        dummy_verify_password_async(&multibyte).await;

        // Boundary-aligned multibyte input (128 bytes, no truncation) and
        // plain-ASCII overlong input still run the dummy verify.
        let aligned = format!("{}ab", "中".repeat(42));
        assert_eq!(aligned.len(), 128);
        dummy_verify_password_async(&aligned).await;
        dummy_verify_password_async(&"a".repeat(200)).await;
    }

    #[tokio::test]
    async fn cancelled_future_holds_password_permit_until_blocking_work_completes() {
        use std::sync::mpsc;
        use std::time::Duration;

        let sem = Arc::new(Semaphore::new(1));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let sem_clone = Arc::clone(&sem);
        let handle = tokio::spawn(async move {
            run_blocking_with_permit(sem_clone, move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .await
        });

        // Wait until the blocking thread has entered the closure.
        tokio::task::spawn_blocking(move || {
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap();

        // Abort the outer async task (simulating client disconnect / HTTP timeout).
        handle.abort();
        let _ = handle.await;

        // Permit MUST still be held by the running blocking closure.
        assert_eq!(sem.available_permits(), 0);
        assert!(sem.try_acquire().is_err());

        // Release the blocking closure and wait briefly for permit drop.
        release_tx.send(()).unwrap();
        let permit = tokio::time::timeout(Duration::from_secs(2), sem.acquire())
            .await
            .expect("permit should be released once blocking task finishes")
            .unwrap();
        drop(permit);
        assert_eq!(sem.available_permits(), 1);
    }
}
