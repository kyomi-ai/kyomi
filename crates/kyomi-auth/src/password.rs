// SPDX-License-Identifier: AGPL-3.0-or-later

//! Password hashing and verification.
//!
//! Supports both bcrypt (legacy passwords) and argon2id (new passwords).
//! During migration, existing bcrypt hashes are verified but new hashes use
//! argon2id.

use argon2::{
    Argon2,
    PasswordHash as Argon2PasswordHash,
    PasswordHasher,
    PasswordVerifier,
    password_hash::SaltString,
    password_hash::rand_core::OsRng,
};

/// Hash a password using argon2id (recommended for new passwords).
pub fn hash_password(password: &str) -> kyomi_core::Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let argon2 = Argon2::default();

    argon2
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| kyomi_core::Error::Internal(format!("password hash failed: {e}")))
}

/// What a login checks when there is no password to check: an argon2id hash
/// with [`hash_password`]'s parameters, so the answer takes as long as a wrong
/// password does.
pub const UNKNOWN_ACCOUNT_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$B9ICjQLrDn4Dv8KrRfMasA$wchcqILRVblBO2rLDlc/sWNvx7T/rnuiShV00AoDsg8";

#[cfg(test)]
thread_local! {
    /// How many passwords this test thread has checked.
    pub(crate) static VERIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Verify a password against a stored hash.
///
/// Automatically detects whether the hash is bcrypt or argon2id.
pub fn verify_password(password: &str, hash: &str) -> kyomi_core::Result<bool> {
    #[cfg(test)]
    VERIFICATIONS.with(|count| count.set(count.get() + 1));
    if hash.starts_with("$2b$") || hash.starts_with("$2a$") {
        // Legacy bcrypt hash
        Ok(bcrypt::verify(password, hash)
            .map_err(|e| kyomi_core::Error::Internal(format!("bcrypt verify: {e}")))?)
    } else {
        // argon2id hash
        let parsed = Argon2PasswordHash::new(hash)
            .map_err(|e| kyomi_core::Error::Internal(format!("invalid hash format: {e}")))?;

        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dummy must cost what a real hash costs.
    #[test]
    fn the_dummy_hash_has_the_parameters_of_a_new_hash() {
        let parts = |hash: &str| {
            let parsed = Argon2PasswordHash::new(hash).unwrap();
            (
                parsed.algorithm.as_str().to_string(),
                parsed.version,
                parsed.params.as_str().to_string(),
                parsed.salt.unwrap().as_str().len(),
                parsed.hash.unwrap().len(),
            )
        };
        assert_eq!(parts(UNKNOWN_ACCOUNT_HASH), parts(&hash_password("x").unwrap()));
    }

    #[test]
    fn hash_and_verify_argon2() {
        let password = "correct-horse-battery-staple";
        let hash = hash_password(password).unwrap();

        assert!(hash.starts_with("$argon2"));
        assert!(verify_password(password, &hash).unwrap());
        assert!(!verify_password("wrong-password", &hash).unwrap());
    }

    #[test]
    fn verify_bcrypt_legacy() {
        let password = "legacy-password";
        // Pre-generate a bcrypt hash (cost=4 for fast tests)
        let hash = bcrypt::hash(password, 4).unwrap();

        assert!(verify_password(password, &hash).unwrap());
        assert!(!verify_password("wrong", &hash).unwrap());
    }
}
