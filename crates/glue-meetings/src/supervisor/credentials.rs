//! Supervisor session credential hashing and one-time passwords (S7-04).
//!
//! Each session credential is a high-entropy, URL-safe one-time password shown
//! once at creation or reset. Only a versioned, self-describing PBKDF2-HMAC-
//! SHA-256 hash is persisted in the supervisor registry; plaintext passwords
//! and hashes are never logged, placed in events, or written to the portable
//! session folder.
//!
//! # Hash format
//!
//! ```text
//! pbkdf2-sha256$<iterations>$<salt_hex>$<digest_hex>
//! ```
//!
//! * Algorithm identifier: [`HASH_ALGORITHM`] (`pbkdf2-sha256`).
//! * Iterations: decimal count in `1..=5_000_000`; production hashes use
//!   [`Pbkdf2Params::DEFAULT_ITERATIONS`] (210,000). Low counts are accepted
//!   only so test vectors and explicit test parameters work; [`needs_rehash`]
//!   reports hashes whose count differs from the current default.
//! * Salt: 16..=64 random bytes encoded as lowercase hex (16 bytes generated
//!   by default via OS randomness, unique per hash).
//! * Digest: 32-byte PBKDF2 output encoded as lowercase hex.
//!
//! The complete string is printable ASCII without whitespace and fits the
//! [`CredentialHash`] bounds enforced by the S7-03 registry.
//!
//! # Verification semantics
//!
//! [`verify_password`] distinguishes malformed/unsupported hash input (typed
//! [`CredentialError`]) from a well-formed hash that does not match the
//! password (`Ok(false)`). Empty or over-long candidate passwords are treated
//! as mismatches (`Ok(false)`) without running PBKDF2, bounding authentication
//! work. Digest comparison uses [`constant_time_eq`] over fixed-length buffers.

use std::fmt;

use chrono::{DateTime, Utc};
use getrandom::getrandom;
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::models::{CredentialHash, ModelError, MAX_CREDENTIAL_HASH_LEN};
use super::registry::{RegistryError, SupervisorRegistry};

/// Algorithm identifier embedded in stored credential hashes.
pub const HASH_ALGORITHM: &str = "pbkdf2-sha256";

/// Default PBKDF2 iteration count for production session credentials.
pub const DEFAULT_ITERATIONS: u32 = 210_000;

/// Minimum accepted PBKDF2 iteration count (for explicit test seams/vectors).
pub const MIN_ITERATIONS: u32 = 1;

/// Maximum accepted PBKDF2 iteration count (bounds verification work).
pub const MAX_ITERATIONS: u32 = 5_000_000;

/// Generated salt length in bytes.
pub const SALT_LEN: usize = 16;

/// Minimum accepted salt length in bytes.
pub const MIN_SALT_LEN: usize = 16;

/// Maximum accepted salt length in bytes.
pub const MAX_SALT_LEN: usize = 64;

/// Derived key (digest) length in bytes.
pub const DERIVED_KEY_LEN: usize = 32;

/// Maximum derived key length exposed by the raw PBKDF2 helper.
pub const MAX_DERIVED_KEY_LEN: usize = 1024;

/// Minimum candidate password length in UTF-8 bytes.
pub const MIN_PASSWORD_BYTES: usize = 1;

/// Maximum candidate password length in UTF-8 bytes.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// Length of generated one-time passwords in characters.
pub const ONE_TIME_PASSWORD_LEN: usize = 24;

/// Unambiguous URL-safe alphabet used for one-time passwords.
///
/// Excludes `0`, `O`, `I`, `l` and `1` to avoid transcription ambiguity.
/// 24 characters from this 57-symbol alphabet carry about 140 bits of entropy.
pub const ONE_TIME_PASSWORD_ALPHABET: &str =
    "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";

const HMAC_BLOCK_LEN: usize = 64;
const HMAC_OUTPUT_LEN: usize = 32;
const RANDOM_FILL_ROUNDS: usize = 32;

/// Typed credential generation, hashing and verification errors.
///
/// Error messages never include plaintext passwords or credential hash strings.
#[derive(Debug, Error)]
pub enum CredentialError {
    /// Candidate password was empty.
    #[error("password must not be empty")]
    EmptyPassword,

    /// Candidate password exceeded [`MAX_PASSWORD_BYTES`].
    #[error("password exceeds maximum length of {max} bytes")]
    PasswordTooLong { max: usize },

    /// Iteration count was outside `MIN_ITERATIONS..=MAX_ITERATIONS`.
    #[error("invalid PBKDF2 iteration count: {0}")]
    InvalidIterations(u32),

    /// Requested derived key length was outside the supported range.
    #[error("invalid derived key length: {0}")]
    InvalidKeyLength(usize),

    /// Salt length was outside `MIN_SALT_LEN..=MAX_SALT_LEN` bytes.
    #[error("invalid salt length: expected {min}..={max} bytes, got {actual}")]
    SaltLengthMismatch {
        min: usize,
        max: usize,
        actual: usize,
    },

    /// Operating system randomness was unavailable or unusable.
    #[error("failed to obtain operating system randomness: {0}")]
    RandomSource(String),

    /// Stored hash string was structurally malformed.
    #[error("malformed credential hash: {reason}")]
    MalformedHash { reason: String },

    /// Hash string named an algorithm other than [`HASH_ALGORITHM`].
    #[error("unsupported credential hash algorithm")]
    UnsupportedAlgorithm,

    /// Decoded digest did not have the required length.
    #[error("credential hash digest length mismatch: expected {expected} bytes, got {actual}")]
    HashLengthMismatch { expected: usize, actual: usize },

    /// Generated hash failed [`CredentialHash`] validation.
    #[error(transparent)]
    InvalidCredentialHash(#[from] ModelError),

    /// Registry persistence failed.
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

/// Validated PBKDF2-HMAC-SHA-256 parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pbkdf2Params {
    iterations: u32,
}

impl Pbkdf2Params {
    /// Current production iteration count.
    pub const DEFAULT: Self = Self {
        iterations: DEFAULT_ITERATIONS,
    };

    /// Creates parameters with an explicit iteration count.
    ///
    /// Counts must be within `MIN_ITERATIONS..=MAX_ITERATIONS`.
    pub fn new(iterations: u32) -> Result<Self, CredentialError> {
        validate_iterations(iterations)?;
        Ok(Self { iterations })
    }

    /// Returns the iteration count.
    pub const fn iterations(self) -> u32 {
        self.iterations
    }
}

impl Default for Pbkdf2Params {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A generated one-time session password.
///
/// `Debug` and `Display` are redacted. Use [`OneTimePassword::expose_secret`]
/// (or [`OneTimePassword::as_str`]) only to display the password once at
/// creation or reset. This type intentionally has no serialization impl.
#[derive(Clone)]
pub struct OneTimePassword(String);

impl OneTimePassword {
    /// Exposes the plaintext password for one-time display or hashing.
    ///
    /// Never log, serialize or persist the returned value.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// Alias for [`OneTimePassword::expose_secret`].
    ///
    /// Never log, serialize or persist the returned value.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Length of the password in bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when the password is empty (never true for generated passwords).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for OneTimePassword {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("OneTimePassword")
            .field(&"<redacted>")
            .finish()
    }
}

impl fmt::Display for OneTimePassword {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

struct ParsedCredentialHash {
    iterations: u32,
    salt: Vec<u8>,
    digest: Vec<u8>,
}

/// Generates a one-time password using OS randomness.
pub fn generate_one_time_password() -> Result<OneTimePassword, CredentialError> {
    generate_password_with_fill(fill_os_random)
}

/// Generates a one-time password from a caller-supplied byte-fill seam.
///
/// Intended for deterministic tests; production callers use
/// [`generate_one_time_password`]. The fill function must produce independent
/// uniform bytes.
pub fn generate_password_with_fill<F>(mut fill: F) -> Result<OneTimePassword, CredentialError>
where
    F: FnMut(&mut [u8]) -> Result<(), CredentialError>,
{
    let alphabet = ONE_TIME_PASSWORD_ALPHABET.as_bytes();
    let alphabet_len = alphabet.len();
    let limit = 256 - (256 % alphabet_len);
    let mut output = String::with_capacity(ONE_TIME_PASSWORD_LEN);
    let mut buffer = [0u8; 32];

    for _ in 0..RANDOM_FILL_ROUNDS {
        fill(&mut buffer)?;
        for byte in buffer {
            let value = usize::from(byte);
            if value < limit {
                output.push(char::from(alphabet[value % alphabet_len]));
                if output.len() == ONE_TIME_PASSWORD_LEN {
                    return Ok(OneTimePassword(output));
                }
            }
        }
    }
    Err(CredentialError::RandomSource(
        "random source rejected too many samples".to_owned(),
    ))
}

/// Generates a 16-byte salt from OS randomness.
pub fn generate_salt() -> Result<[u8; SALT_LEN], CredentialError> {
    generate_salt_with_fill(fill_os_random)
}

/// Generates a 16-byte salt from a caller-supplied byte-fill seam.
pub fn generate_salt_with_fill<F>(mut fill: F) -> Result<[u8; SALT_LEN], CredentialError>
where
    F: FnMut(&mut [u8]) -> Result<(), CredentialError>,
{
    let mut salt = [0u8; SALT_LEN];
    fill(&mut salt)?;
    Ok(salt)
}

/// Computes HMAC-SHA-256 of `data` under `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; HMAC_OUTPUT_LEN] {
    HmacSha256::new(key).mac(data)
}

/// Derives a key with PBKDF2-HMAC-SHA-256.
///
/// Exposed for known-vector tests and future KDF integrations. Iteration and
/// output-length bounds are enforced to bound work.
pub fn pbkdf2_hmac_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    output_len: usize,
) -> Result<Vec<u8>, CredentialError> {
    validate_iterations(iterations)?;
    if output_len == 0 || output_len > MAX_DERIVED_KEY_LEN {
        return Err(CredentialError::InvalidKeyLength(output_len));
    }

    let prf = HmacSha256::new(password);
    let block_count = output_len.div_ceil(HMAC_OUTPUT_LEN);
    let mut output = Vec::with_capacity(block_count * HMAC_OUTPUT_LEN);

    for block_index in 1..=block_count {
        let Ok(block_number) = u32::try_from(block_index) else {
            return Err(CredentialError::InvalidKeyLength(output_len));
        };
        let mut input = Vec::with_capacity(salt.len() + 4);
        input.extend_from_slice(salt);
        input.extend_from_slice(&block_number.to_be_bytes());

        let mut u = prf.mac(&input);
        let mut block = u;
        for _ in 1..iterations {
            u = prf.mac(&u);
            for (block_byte, u_byte) in block.iter_mut().zip(u.iter()) {
                *block_byte ^= *u_byte;
            }
        }
        output.extend_from_slice(&block);
    }

    output.truncate(output_len);
    Ok(output)
}

/// Hashes a password with the default parameters and a fresh OS-random salt.
pub fn hash_password(password: &str) -> Result<CredentialHash, CredentialError> {
    hash_password_with_params(password, Pbkdf2Params::default())
}

/// Hashes a password with explicit parameters and a fresh OS-random salt.
pub fn hash_password_with_params(
    password: &str,
    params: Pbkdf2Params,
) -> Result<CredentialHash, CredentialError> {
    let salt = generate_salt()?;
    hash_password_with_salt(password, params, &salt)
}

/// Hashes a password with explicit parameters and salt.
///
/// The salt must be `MIN_SALT_LEN..=MAX_SALT_LEN` bytes. Production callers
/// should use [`hash_password`] or [`hash_password_with_params`].
pub fn hash_password_with_salt(
    password: &str,
    params: Pbkdf2Params,
    salt: &[u8],
) -> Result<CredentialHash, CredentialError> {
    let password_bytes = validate_password(password)?;
    validate_salt(salt)?;
    let iterations = params.iterations();
    validate_iterations(iterations)?;
    let digest = pbkdf2_hmac_sha256(password_bytes, salt, iterations, DERIVED_KEY_LEN)?;
    let raw = format!(
        "{HASH_ALGORITHM}${iterations}${}${}",
        encode_hex(salt),
        encode_hex(&digest)
    );
    Ok(CredentialHash::new(raw)?)
}

/// Verifies a candidate password against a stored hash string.
///
/// Returns `Ok(false)` for a well-formed hash that does not match, and for
/// empty or over-long candidate passwords. Malformed hashes, unsupported
/// algorithms, invalid iteration counts, bad salt lengths and digest length
/// mismatches return typed errors.
pub fn verify_password(password: &str, hash: &str) -> Result<bool, CredentialError> {
    let parsed = parse_credential_hash(hash)?;
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES {
        return Ok(false);
    }
    let derived = pbkdf2_hmac_sha256(
        password.as_bytes(),
        &parsed.salt,
        parsed.iterations,
        DERIVED_KEY_LEN,
    )?;
    Ok(constant_time_eq(&derived, &parsed.digest))
}

/// Verifies a candidate password against a validated [`CredentialHash`].
pub fn verify_credential_hash(
    password: &str,
    hash: &CredentialHash,
) -> Result<bool, CredentialError> {
    verify_password(password, hash.as_str())
}

/// Reports whether a stored hash should be rehashed with current defaults.
///
/// Returns `true` when the parsed iteration count differs from
/// [`Pbkdf2Params::DEFAULT_ITERATIONS`]. Malformed input returns a typed error.
pub fn needs_rehash(hash: &str) -> Result<bool, CredentialError> {
    let parsed = parse_credential_hash(hash)?;
    Ok(parsed.iterations != DEFAULT_ITERATIONS)
}

/// [`needs_rehash`] for a validated [`CredentialHash`].
pub fn needs_rehash_credential(hash: &CredentialHash) -> Result<bool, CredentialError> {
    needs_rehash(hash.as_str())
}

/// Compares two byte slices without data-dependent early exit.
///
/// Slices of different lengths return `false`; equal-length slices always
/// scan every byte and combine differences with bitwise OR.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left_byte, right_byte) in left.iter().zip(right.iter()) {
        difference |= left_byte ^ right_byte;
    }
    std::hint::black_box(difference) == 0
}

/// Generates, hashes and stores an explicit session password.
///
/// Returns the stored [`CredentialHash`] (redacted `Debug`/`Display`) for
/// callers that need it; the plaintext password is supplied by the caller and
/// should not be persisted or logged.
pub fn set_session_password(
    registry: &SupervisorRegistry,
    session_id: &str,
    password: &str,
    now: DateTime<Utc>,
) -> Result<CredentialHash, CredentialError> {
    set_session_password_with_params(registry, session_id, password, Pbkdf2Params::default(), now)
}

/// [`set_session_password`] with explicit PBKDF2 parameters.
pub fn set_session_password_with_params(
    registry: &SupervisorRegistry,
    session_id: &str,
    password: &str,
    params: Pbkdf2Params,
    now: DateTime<Utc>,
) -> Result<CredentialHash, CredentialError> {
    let hash = hash_password_with_params(password, params)?;
    registry.set_credential_hash(session_id, &hash, now)?;
    Ok(hash)
}

/// Generates a new one-time password, stores only its hash and returns it.
///
/// The plaintext [`OneTimePassword`] is returned once to the caller for display;
/// only the PBKDF2 hash is written to the supervisor registry, and the
/// registry's `session.credential_reset` event never contains the password or
/// hash. Trashed or missing sessions return a registry error.
pub fn reset_session_credential(
    registry: &SupervisorRegistry,
    session_id: &str,
    now: DateTime<Utc>,
) -> Result<OneTimePassword, CredentialError> {
    reset_session_credential_with_params(registry, session_id, Pbkdf2Params::default(), now)
}

/// [`reset_session_credential`] with explicit PBKDF2 parameters.
pub fn reset_session_credential_with_params(
    registry: &SupervisorRegistry,
    session_id: &str,
    params: Pbkdf2Params,
    now: DateTime<Utc>,
) -> Result<OneTimePassword, CredentialError> {
    let password = generate_one_time_password()?;
    let hash = hash_password_with_params(password.expose_secret(), params)?;
    registry.set_credential_hash(session_id, &hash, now)?;
    Ok(password)
}

/// Verifies a candidate password against a session's stored credential hash.
///
/// Missing sessions, trashed sessions and sessions without a stored credential
/// hash return `Ok(false)`. Registry and hash parsing failures return typed
/// errors.
pub fn verify_session_password(
    registry: &SupervisorRegistry,
    session_id: &str,
    password: &str,
) -> Result<bool, CredentialError> {
    match registry.get_session(session_id) {
        Ok(Some(record)) if record.is_trashed() => return Ok(false),
        Ok(Some(_)) => {}
        Ok(None) | Err(RegistryError::NotFound(_)) => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    match registry.get_credential_hash(session_id) {
        Ok(Some(hash)) => verify_credential_hash(password, &hash),
        Ok(None) => Ok(false),
        Err(RegistryError::NotFound(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Verifies a candidate password against a non-trashed session's stored hash
/// looked up by public slug.
///
/// Unknown slugs, trashed sessions and credential-less sessions return
/// `Ok(false)`.
pub fn verify_slug_password(
    registry: &SupervisorRegistry,
    slug: &str,
    password: &str,
) -> Result<bool, CredentialError> {
    match registry.get_credential_hash_by_slug(slug) {
        Ok(Some(hash)) => verify_credential_hash(password, &hash),
        Ok(None) => Ok(false),
        Err(RegistryError::NotFound(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

struct HmacSha256 {
    inner: Sha256,
    outer: Sha256,
}

impl HmacSha256 {
    fn new(key: &[u8]) -> Self {
        let mut key_block = [0u8; HMAC_BLOCK_LEN];
        if key.len() > HMAC_BLOCK_LEN {
            let mut hasher = Sha256::new();
            hasher.update(key);
            let digest = hasher.finalize();
            key_block[..HMAC_OUTPUT_LEN].copy_from_slice(&digest);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }

        let mut inner_pad = [0x36u8; HMAC_BLOCK_LEN];
        let mut outer_pad = [0x5cu8; HMAC_BLOCK_LEN];
        for index in 0..HMAC_BLOCK_LEN {
            inner_pad[index] ^= key_block[index];
            outer_pad[index] ^= key_block[index];
        }

        let mut inner = Sha256::new();
        inner.update(inner_pad);
        let mut outer = Sha256::new();
        outer.update(outer_pad);
        Self { inner, outer }
    }

    fn mac(&self, data: &[u8]) -> [u8; HMAC_OUTPUT_LEN] {
        let mut inner = self.inner.clone();
        inner.update(data);
        let inner_digest = inner.finalize();

        let mut outer = self.outer.clone();
        outer.update(inner_digest);
        outer.finalize().into()
    }
}

fn fill_os_random(buffer: &mut [u8]) -> Result<(), CredentialError> {
    getrandom(buffer).map_err(|error| CredentialError::RandomSource(error.to_string()))
}

fn validate_password(password: &str) -> Result<&[u8], CredentialError> {
    let bytes = password.as_bytes();
    if bytes.is_empty() {
        return Err(CredentialError::EmptyPassword);
    }
    if bytes.len() > MAX_PASSWORD_BYTES {
        return Err(CredentialError::PasswordTooLong {
            max: MAX_PASSWORD_BYTES,
        });
    }
    Ok(bytes)
}

fn validate_iterations(iterations: u32) -> Result<(), CredentialError> {
    if !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) {
        return Err(CredentialError::InvalidIterations(iterations));
    }
    Ok(())
}

fn validate_salt(salt: &[u8]) -> Result<(), CredentialError> {
    if !(MIN_SALT_LEN..=MAX_SALT_LEN).contains(&salt.len()) {
        return Err(CredentialError::SaltLengthMismatch {
            min: MIN_SALT_LEN,
            max: MAX_SALT_LEN,
            actual: salt.len(),
        });
    }
    Ok(())
}

fn parse_credential_hash(raw: &str) -> Result<ParsedCredentialHash, CredentialError> {
    if raw.is_empty() {
        return Err(malformed("hash is empty"));
    }
    if raw.len() > MAX_CREDENTIAL_HASH_LEN {
        return Err(malformed("hash exceeds maximum length"));
    }

    let mut parts = raw.split('$');
    let algorithm = parts.next().unwrap_or_default();
    let iterations_raw = parts.next();
    let salt_raw = parts.next();
    let digest_raw = parts.next();
    let extra = parts.next();

    if algorithm.is_empty() {
        return Err(malformed("missing algorithm identifier"));
    }
    if algorithm != HASH_ALGORITHM {
        return Err(CredentialError::UnsupportedAlgorithm);
    }
    let (Some(iterations_raw), Some(salt_raw), Some(digest_raw), None) =
        (iterations_raw, salt_raw, digest_raw, extra)
    else {
        return Err(malformed("expected four '$'-separated fields"));
    };

    let iterations = iterations_raw
        .parse::<u32>()
        .map_err(|_| malformed("iteration count is not a valid integer"))?;
    validate_iterations(iterations)?;

    let salt = decode_hex(salt_raw).ok_or_else(|| malformed("salt is not valid hex"))?;
    validate_salt(&salt)?;

    let digest = decode_hex(digest_raw).ok_or_else(|| malformed("digest is not valid hex"))?;
    if digest.len() != DERIVED_KEY_LEN {
        return Err(CredentialError::HashLengthMismatch {
            expected: DERIVED_KEY_LEN,
            actual: digest.len(),
        });
    }

    Ok(ParsedCredentialHash {
        iterations,
        salt,
        digest,
    })
}

fn malformed(reason: &str) -> CredentialError {
    CredentialError::MalformedHash {
        reason: reason.to_owned(),
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn decode_hex(raw: &str) -> Option<Vec<u8>> {
    let bytes = raw.as_bytes();
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let mut output = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let high = hex_nibble(chunk[0])?;
        let low = hex_nibble(chunk[1])?;
        output.push((high << 4) | low);
    }
    Some(output)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
