//! Supervisor credential hashing, one-time passwords and registry workflow
//! tests (S7-04).

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use glue_core::db;
use glue_meetings::supervisor::credentials::{
    constant_time_eq, generate_one_time_password, generate_password_with_fill, hash_password,
    hash_password_with_params, hash_password_with_salt, hmac_sha256, needs_rehash,
    needs_rehash_credential, pbkdf2_hmac_sha256, reset_session_credential,
    reset_session_credential_with_params, set_session_password_with_params, verify_credential_hash,
    verify_password, verify_session_password, verify_slug_password, CredentialError, Pbkdf2Params,
    DEFAULT_ITERATIONS, DERIVED_KEY_LEN, HASH_ALGORITHM, MAX_ITERATIONS, MAX_PASSWORD_BYTES,
    ONE_TIME_PASSWORD_ALPHABET, ONE_TIME_PASSWORD_LEN,
};
use glue_meetings::supervisor::models::{CredentialHash, NewSession};
use glue_meetings::supervisor::registry::{RegistryError, SupervisorRegistry};
use tempfile::tempdir;

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn base_input(dir: &Path, id: &str, slug: &str) -> NewSession {
    NewSession::new(
        id,
        slug,
        dir.join("sessions").join(id),
        dir.join("run").join(format!("{slug}.sock")),
    )
}

fn low_params() -> Pbkdf2Params {
    Pbkdf2Params::new(1_000).expect("valid test iterations")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn assert_no_bytes(haystack: &[u8], needle: &str) {
    let needle = needle.as_bytes();
    assert!(
        !haystack
            .windows(needle.len())
            .any(|window| window == needle),
        "secret material found in persisted bytes"
    );
}

#[test]
fn hmac_and_pbkdf2_match_known_vectors() {
    // RFC 4231 HMAC-SHA-256 test cases 1 and 2.
    let key = [0x0bu8; 20];
    assert_eq!(
        hex(&hmac_sha256(&key, b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );

    // PBKDF2-HMAC-SHA-256 known vectors (password="password", salt="salt",
    // dkLen=32).
    let c1 = pbkdf2_hmac_sha256(b"password", b"salt", 1, 32).expect("derive c=1");
    assert_eq!(
        hex(&c1),
        "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
    );
    let c2 = pbkdf2_hmac_sha256(b"password", b"salt", 2, 32).expect("derive c=2");
    assert_eq!(
        hex(&c2),
        "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
    );
    let c4096 = pbkdf2_hmac_sha256(b"password", b"salt", 4096, 32).expect("derive c=4096");
    assert_eq!(
        hex(&c4096),
        "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
    );

    // RFC 7914 PBKDF2-HMAC-SHA-256 vector: password="passwd", salt="salt",
    // c=1, dkLen=64 (multi-block output).
    let rfc7914 = pbkdf2_hmac_sha256(b"passwd", b"salt", 1, 64).expect("derive RFC 7914");
    assert_eq!(
        hex(&rfc7914),
        "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc\
         49ca9cccf179b645991664b39d77ef317c71b845b1e30bd509112041d3a19783"
    );
}

#[test]
fn one_time_password_format_uniqueness_and_redaction() {
    // 57-symbol alphabet, 24 characters: comfortably above 128 bits.
    let entropy_bits =
        ONE_TIME_PASSWORD_LEN as f64 * (ONE_TIME_PASSWORD_ALPHABET.len() as f64).log2();
    assert!(entropy_bits >= 128.0, "entropy was {entropy_bits}");
    assert!((24..=32).contains(&ONE_TIME_PASSWORD_LEN));
    for ambiguous in ['0', 'O', 'I', 'l', '1'] {
        assert!(!ONE_TIME_PASSWORD_ALPHABET.contains(ambiguous));
    }

    let mut seen = HashSet::new();
    for _ in 0..64 {
        let password = generate_one_time_password().expect("generate password");
        let secret = password.expose_secret().to_owned();
        assert_eq!(password.as_str(), secret);
        assert_eq!(password.len(), ONE_TIME_PASSWORD_LEN);
        assert!(!password.is_empty());
        assert!(secret
            .chars()
            .all(|ch| ONE_TIME_PASSWORD_ALPHABET.contains(ch)));
        assert!(seen.insert(secret.clone()), "duplicate generated password");

        let debug = format!("{password:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains(&secret));
        let display = format!("{password}");
        assert_eq!(display, "<redacted>");
    }
}

#[test]
fn password_generation_fill_seam_rejects_out_of_range_samples() {
    let mut calls = 0usize;
    let password = generate_password_with_fill(|buffer| {
        calls += 1;
        // 228 is the rejection threshold for the 57-symbol alphabet.
        buffer.fill(if calls == 1 { 228 } else { 0 });
        Ok(())
    })
    .expect("deterministic password");
    assert_eq!(calls, 2);
    assert_eq!(password.as_str(), "A".repeat(ONE_TIME_PASSWORD_LEN));

    let error = generate_password_with_fill(|_| {
        Err(CredentialError::RandomSource(
            "entropy unavailable".to_owned(),
        ))
    })
    .expect_err("fill failure propagates");
    assert!(matches!(error, CredentialError::RandomSource(_)));
}

#[test]
fn hash_format_salt_uniqueness_and_password_validation() {
    let params = low_params();
    let password = "shared-password";
    let first = hash_password_with_params(password, params).expect("first hash");
    let second = hash_password_with_params(password, params).expect("second hash");
    assert_ne!(first.as_str(), second.as_str(), "salts must be unique");
    assert_ne!(first, second);

    for hash in [&first, &second] {
        let raw = hash.as_str();
        assert!(raw.starts_with(&format!("{HASH_ALGORITHM}$1000$")));
        assert!(raw.is_ascii());
        assert!(raw.bytes().all(|byte| byte.is_ascii_graphic()));
        assert!(!raw.contains(char::is_whitespace));
        let parts: Vec<&str> = raw.split('$').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], HASH_ALGORITHM);
        assert_eq!(parts[1], "1000");
        assert_eq!(parts[2].len(), 32, "16-byte salt as hex");
        assert_eq!(parts[3].len(), DERIVED_KEY_LEN * 2);
        assert!(CredentialHash::new(raw).is_ok());
        assert!(!raw.contains(password));
        assert!(verify_credential_hash(password, hash).expect("verify hash"));
    }

    let salt_a = hash_password_with_salt(password, params, &[7u8; 16]).expect("fixed salt");
    let salt_b = hash_password_with_salt(password, params, &[7u8; 16]).expect("fixed salt again");
    assert_eq!(salt_a, salt_b, "same password/params/salt is deterministic");

    let default_hash = hash_password("default-cost-password").expect("default hash");
    assert!(default_hash
        .as_str()
        .starts_with(&format!("{HASH_ALGORITHM}${DEFAULT_ITERATIONS}$")));
    assert!(!needs_rehash_credential(&default_hash).expect("needs rehash"));

    assert!(matches!(
        hash_password(""),
        Err(CredentialError::EmptyPassword)
    ));
    let too_long = "a".repeat(MAX_PASSWORD_BYTES + 1);
    assert!(matches!(
        hash_password(&too_long),
        Err(CredentialError::PasswordTooLong { .. })
    ));
    let max_password = "a".repeat(MAX_PASSWORD_BYTES);
    let max_hash = hash_password_with_params(&max_password, params).expect("max length password");
    assert!(verify_credential_hash(&max_password, &max_hash).expect("verify max length"));

    let unicode = "pässwörd-🔐-日本語";
    let unicode_hash = hash_password_with_params(unicode, params).expect("unicode password");
    assert!(verify_password(unicode, unicode_hash.as_str()).expect("verify unicode"));
    assert!(!verify_password("pässwörd-🔐-日本", unicode_hash.as_str()).expect("different unicode"));

    let short_salt = hash_password_with_salt(password, params, &[0u8; 15]).expect_err("short salt");
    assert!(matches!(
        short_salt,
        CredentialError::SaltLengthMismatch { .. }
    ));
}

#[test]
fn verify_password_handles_mismatches_and_typed_malformed_errors() {
    let params = low_params();
    let hash = hash_password_with_params("correct horse", params).expect("hash");
    let raw = hash.as_str();

    assert!(verify_password("correct horse", raw).expect("correct"));
    assert!(!verify_password("wrong horse", raw).expect("wrong"));
    assert!(!verify_password("", raw).expect("empty candidate"));
    let too_long = "x".repeat(MAX_PASSWORD_BYTES + 1);
    assert!(!verify_password(&too_long, raw).expect("over-long candidate"));
    assert!(!verify_password("Correct horse", raw).expect("case sensitive"));
    assert!(!verify_password(" correct horse", raw).expect("whitespace sensitive"));

    let salt_hex = "00".repeat(16);
    let digest_hex = "00".repeat(DERIVED_KEY_LEN);

    assert!(matches!(
        verify_password("x", ""),
        Err(CredentialError::MalformedHash { .. })
    ));
    assert!(matches!(
        verify_password("x", "argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA"),
        Err(CredentialError::UnsupportedAlgorithm)
    ));
    assert!(matches!(
        verify_password("x", "pbkdf2-sha256$1000$abcd"),
        Err(CredentialError::MalformedHash { .. })
    ));
    assert!(matches!(
        verify_password(
            "x",
            &format!("{HASH_ALGORITHM}$1000${salt_hex}${digest_hex}$extra")
        ),
        Err(CredentialError::MalformedHash { .. })
    ));
    assert!(matches!(
        verify_password(
            "x",
            &format!("{HASH_ALGORITHM}$abc${salt_hex}${digest_hex}")
        ),
        Err(CredentialError::MalformedHash { .. })
    ));
    assert!(matches!(
        verify_password("x", &format!("{HASH_ALGORITHM}$0${salt_hex}${digest_hex}")),
        Err(CredentialError::InvalidIterations(0))
    ));
    assert!(matches!(
        verify_password(
            "x",
            &format!("{HASH_ALGORITHM}${}${salt_hex}${digest_hex}", MAX_ITERATIONS + 1)
        ),
        Err(CredentialError::InvalidIterations(count)) if count == MAX_ITERATIONS + 1
    ));
    assert!(matches!(
        verify_password(
            "x",
            &format!("{HASH_ALGORITHM}$1000${}${digest_hex}", "zz".repeat(16))
        ),
        Err(CredentialError::MalformedHash { .. })
    ));
    assert!(matches!(
        verify_password(
            "x",
            &format!("{HASH_ALGORITHM}$1000${}${digest_hex}", "00".repeat(15))
        ),
        Err(CredentialError::SaltLengthMismatch { .. })
    ));
    assert!(matches!(
        verify_password(
            "x",
            &format!("{HASH_ALGORITHM}$1000${salt_hex}${}", "00".repeat(31))
        ),
        Err(CredentialError::HashLengthMismatch {
            expected: 32,
            actual: 31
        })
    ));
    assert!(matches!(
        verify_password(
            "x",
            &format!("{HASH_ALGORITHM}$1000${salt_hex}${}", "00".repeat(33))
        ),
        Err(CredentialError::HashLengthMismatch {
            expected: 32,
            actual: 33
        })
    ));
    assert!(matches!(
        verify_password("x", &format!("{HASH_ALGORITHM}$1000${salt_hex}$0")),
        Err(CredentialError::MalformedHash { .. })
    ));
    assert!(verify_password("x", &raw[..raw.len() - 10]).is_err());

    // Well-formed hash with an all-zero digest is a mismatch, not an error.
    assert!(
        !verify_password("x", &format!("{HASH_ALGORITHM}$1${salt_hex}${digest_hex}"))
            .expect("well-formed wrong hash")
    );

    // Errors do not echo malformed hash material.
    let malformed = format!("{HASH_ALGORITHM}$bogus$SECRETSALT$SECRETDIGEST");
    let error = verify_password("x", &malformed).expect_err("malformed iteration count");
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("SECRETSALT"));
    assert!(!rendered.contains("SECRETDIGEST"));
}

#[test]
fn iterations_bounds_and_needs_rehash() {
    assert!(Pbkdf2Params::new(0).is_err());
    assert!(Pbkdf2Params::new(MAX_ITERATIONS + 1).is_err());
    assert!(Pbkdf2Params::new(1).is_ok());
    assert_eq!(Pbkdf2Params::default().iterations(), DEFAULT_ITERATIONS);
    assert_eq!(
        Pbkdf2Params::new(MAX_ITERATIONS).unwrap().iterations(),
        MAX_ITERATIONS
    );

    assert!(matches!(
        pbkdf2_hmac_sha256(b"p", b"s", 0, 32),
        Err(CredentialError::InvalidIterations(0))
    ));
    assert!(matches!(
        pbkdf2_hmac_sha256(b"p", b"s", MAX_ITERATIONS + 1, 32),
        Err(CredentialError::InvalidIterations(_))
    ));
    assert!(matches!(
        pbkdf2_hmac_sha256(b"p", b"s", 1, 0),
        Err(CredentialError::InvalidKeyLength(0))
    ));

    let low = hash_password_with_params("password", low_params()).expect("low hash");
    assert!(needs_rehash(low.as_str()).expect("needs rehash low"));
    assert!(needs_rehash_credential(&low).expect("needs rehash credential low"));
    assert!(matches!(
        needs_rehash("bad-hash"),
        Err(CredentialError::UnsupportedAlgorithm)
    ));
}

#[test]
fn constant_time_eq_compares_all_bytes() {
    assert!(constant_time_eq(b"", b""));
    assert!(constant_time_eq(b"same-bytes", b"same-bytes"));
    assert!(!constant_time_eq(b"same-bytes", b"same-bytez"));
    assert!(!constant_time_eq(b"first", b"second"));
    assert!(!constant_time_eq(b"prefix", b"prefix-extra"));
    assert!(!constant_time_eq(b"prefix-extra", b"prefix"));
}

#[test]
fn registry_set_verify_reset_workflow_keeps_only_hashes() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("registry.sqlite");
    let registry = SupervisorRegistry::open(&db_path).expect("open registry");
    registry
        .create_session(
            &base_input(dir.path(), "sess-1", "meeting-one"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create session");

    let params = low_params();
    let password = "operator-supplied-Secret-42";
    let hash = set_session_password_with_params(
        &registry,
        "sess-1",
        password,
        params,
        ts("2026-12-22T10:01:00Z"),
    )
    .expect("set password");
    assert!(hash.as_str().starts_with("pbkdf2-sha256$1000$"));
    assert!(!hash.as_str().contains(password));

    let stored = registry
        .get_credential_hash("sess-1")
        .expect("get hash")
        .expect("hash exists");
    assert_eq!(stored, hash);
    let conn = db::open_read_only(&db_path).expect("read-only db");
    let raw_stored: String = conn
        .query_row(
            "SELECT hash FROM session_credentials WHERE session_id = 'sess-1'",
            [],
            |row| row.get(0),
        )
        .expect("query stored hash");
    assert_eq!(raw_stored, hash.as_str());
    assert_ne!(raw_stored, password);

    assert!(verify_session_password(&registry, "sess-1", password).expect("verify id"));
    assert!(!verify_session_password(&registry, "sess-1", "wrong").expect("reject wrong id"));
    assert!(verify_slug_password(&registry, "meeting-one", password).expect("verify slug"));
    assert!(!verify_slug_password(&registry, "meeting-one", "wrong").expect("reject wrong slug"));

    let first_password = password.to_owned();
    let first_hash = hash.as_str().to_owned();
    let reset_at = ts("2026-12-22T10:02:00Z");
    let otp = reset_session_credential_with_params(&registry, "sess-1", params, reset_at)
        .expect("reset credential");
    let reset_password = otp.expose_secret().to_owned();
    assert_eq!(reset_password.len(), ONE_TIME_PASSWORD_LEN);
    let reset_hash = registry
        .get_credential_hash("sess-1")
        .expect("get reset hash")
        .expect("reset hash exists");
    assert_ne!(reset_hash.as_str(), first_hash);
    assert!(!reset_hash.as_str().contains(&reset_password));
    assert!(format!("{otp:?}").contains("<redacted>"));
    assert!(!format!("{otp:?}").contains(&reset_password));

    assert!(
        !verify_session_password(&registry, "sess-1", &first_password)
            .expect("old password rejected")
    );
    assert!(
        verify_session_password(&registry, "sess-1", &reset_password)
            .expect("new password accepted")
    );
    assert!(
        verify_slug_password(&registry, "meeting-one", &reset_password)
            .expect("new password accepted by slug")
    );
    assert!(
        !verify_slug_password(&registry, "meeting-one", &first_password)
            .expect("old password rejected by slug")
    );

    // Registry events, session records and database files never contain the
    // plaintext passwords or the stored hash.
    let events = registry.list_events_after(0, 1_000).expect("list events");
    let events_json = serde_json::to_string(&events).expect("serialize events");
    let session = registry
        .get_session("sess-1")
        .expect("get session")
        .expect("session exists");
    let session_json = serde_json::to_string(&session).expect("serialize session");
    let session_debug = format!("{session:?}");
    for secret in [
        first_password.as_str(),
        reset_password.as_str(),
        first_hash.as_str(),
        reset_hash.as_str(),
    ] {
        assert!(!events_json.contains(secret));
        assert!(!session_json.contains(secret));
        assert!(!session_debug.contains(secret));
    }
    for suffix in ["", "-wal"] {
        let path = format!("{}{suffix}", db_path.display());
        if let Ok(bytes) = fs::read(&path) {
            assert_no_bytes(&bytes, &first_password);
            assert_no_bytes(&bytes, &reset_password);
        }
    }

    // Default reset helper uses production parameters and returns a one-time
    // password whose hash verifies.
    let default_otp = reset_session_credential(&registry, "sess-1", ts("2026-12-22T10:03:00Z"))
        .expect("default reset");
    let default_stored = registry
        .get_credential_hash("sess-1")
        .expect("get default hash")
        .expect("default hash exists");
    assert!(default_stored
        .as_str()
        .starts_with(&format!("{HASH_ALGORITHM}${DEFAULT_ITERATIONS}$")));
    assert!(!needs_rehash_credential(&default_stored).expect("default needs no rehash"));
    assert!(
        verify_session_password(&registry, "sess-1", default_otp.expose_secret())
            .expect("verify default reset")
    );
    assert!(
        verify_slug_password(&registry, "meeting-one", default_otp.expose_secret())
            .expect("verify default reset by slug")
    );
}

#[test]
fn registry_missing_and_trashed_sessions_do_not_authenticate() {
    let dir = tempdir().expect("tempdir");
    let registry = SupervisorRegistry::open(dir.path().join("registry.sqlite")).expect("open");
    let params = low_params();

    assert!(!verify_session_password(&registry, "missing", "anything").expect("missing id"));
    assert!(!verify_slug_password(&registry, "missing", "anything").expect("missing slug"));
    assert!(matches!(
        set_session_password_with_params(
            &registry,
            "missing",
            "anything",
            params,
            ts("2026-12-22T10:00:00Z")
        ),
        Err(CredentialError::Registry(RegistryError::NotFound(_)))
    ));
    assert!(matches!(
        reset_session_credential_with_params(
            &registry,
            "missing",
            params,
            ts("2026-12-22T10:00:00Z")
        ),
        Err(CredentialError::Registry(RegistryError::NotFound(_)))
    ));

    let created_hash =
        hash_password_with_params("created-secret", params).expect("created password hash");
    registry
        .create_session(
            &base_input(dir.path(), "sess-created", "created-slug")
                .with_credential_hash(created_hash),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create with credential");
    assert!(
        verify_session_password(&registry, "sess-created", "created-secret")
            .expect("verify created")
    );
    assert!(
        verify_slug_password(&registry, "created-slug", "created-secret")
            .expect("verify created slug")
    );

    registry
        .create_session(
            &base_input(dir.path(), "sess-no-cred", "no-cred-slug"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create without credential");
    assert!(
        !verify_session_password(&registry, "sess-no-cred", "anything").expect("no credential id")
    );
    assert!(
        !verify_slug_password(&registry, "no-cred-slug", "anything").expect("no credential slug")
    );

    registry
        .create_session(
            &base_input(dir.path(), "sess-trash", "trash-slug"),
            ts("2026-12-22T10:00:00Z"),
        )
        .expect("create trash session");
    set_session_password_with_params(
        &registry,
        "sess-trash",
        "trash-password",
        params,
        ts("2026-12-22T10:01:00Z"),
    )
    .expect("set trash password");
    assert!(
        verify_session_password(&registry, "sess-trash", "trash-password")
            .expect("verify before trash")
    );
    registry
        .trash_session(
            "sess-trash",
            &dir.path().join("trash").join("sess-trash"),
            ts("2026-12-22T10:02:00Z"),
        )
        .expect("trash session");
    assert!(registry
        .get_credential_hash("sess-trash")
        .expect("hash lookup still returns row")
        .is_some());
    assert!(
        !verify_session_password(&registry, "sess-trash", "trash-password")
            .expect("trashed id rejected")
    );
    assert!(
        !verify_slug_password(&registry, "trash-slug", "trash-password")
            .expect("trashed slug rejected")
    );
    assert!(matches!(
        set_session_password_with_params(
            &registry,
            "sess-trash",
            "new-password",
            params,
            ts("2026-12-22T10:03:00Z")
        ),
        Err(CredentialError::Registry(
            RegistryError::SessionTrashed { .. }
        ))
    ));
    assert!(matches!(
        reset_session_credential_with_params(
            &registry,
            "sess-trash",
            params,
            ts("2026-12-22T10:03:00Z")
        ),
        Err(CredentialError::Registry(
            RegistryError::SessionTrashed { .. }
        ))
    ));
}
