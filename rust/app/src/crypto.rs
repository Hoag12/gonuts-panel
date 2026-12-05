//! Token, password-hash, credential, and identifier primitives.
//!
//! Every function here is a port of `panel/internal/auth` or the signing half
//! of `panel/internal/swarm`; the encoded forms must stay byte-compatible with
//! the Go panel so existing sessions, credentials, and `swarm.key` files keep
//! working after the cutover.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::Error;

/// Shortest accepted local password, in bytes (`auth.MinPasswordLength`).
pub const MIN_PASSWORD_LENGTH: usize = 4;

/// PBKDF2 rounds used when the caller passes zero (`auth.DefaultPasswordIterations`).
pub const DEFAULT_PASSWORD_ITERATIONS: i64 = 600_000;

/// Upper bound on PBKDF2 rounds (`auth.MaxPasswordIterations`). A configured
/// hash above this is malformed and fails closed instead of burning CPU.
pub const MAX_PASSWORD_ITERATIONS: i64 = 2_000_000;

/// Scheme marker of the encoded local password hash.
pub const PASSWORD_SCHEME: &str = "pbkdf2-sha256";

/// Salt length in the encoded password hash.
pub const PASSWORD_SALT_SIZE: usize = 16;

/// Derived-key length in the encoded password hash.
pub const PASSWORD_KEY_SIZE: usize = 32;

/// Domain separator for the public ranking account-id salt (`config.rankingSalt`).
pub const RANKING_SALT_DOMAIN: &str = "gonuts-panel|ranking-account-id|v1";

/// Prefix of a stateless community credential (`swarm.credentialPrefix`).
pub const SWARM_CREDENTIAL_PREFIX: &str = "gnc1_";

/// Prefix of a stateless community contributor id (`swarm.Hub.Enroll`).
pub const CONTRIBUTOR_ID_PREFIX: &str = "c_";

/// Length of the unpadded pairing code, before the display dash.
pub const PAIRING_CODE_LENGTH: usize = 8;

/// Pairing-code alphabet: 32 unambiguous characters, so masking a random byte
/// is unbiased (`store.codeAlphabet`).
pub const PAIRING_CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Installs the process-wide Rustls provider used by OAuth and PostgreSQL.
///
/// The panel selects ring to reuse the GNU build toolchain already required;
/// rustls's newer default advertises post-quantum algorithms. This is the one
/// global initialization both TLS clients share.
#[allow(deprecated)]
pub fn install_tls_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Fills `buffer` from the operating system CSPRNG.
fn fill_random(buffer: &mut [u8]) -> Result<(), Error> {
    getrandom::fill(buffer).map_err(|error| Error::crypto(format!("read random: {error}")))
}

/// Returns `count` cryptographically random bytes.
fn random_bytes(count: usize) -> Result<Vec<u8>, Error> {
    let mut buffer = vec![0u8; count];
    fill_random(&mut buffer)?;
    Ok(buffer)
}

/// Lowercase hex SHA-256, the store's token and pairing-code hash
/// (`auth.HashToken`, `store.HashToken`).
pub fn hash_token(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    hex
}

/// Returns `size` random bytes as unpadded base64url (`auth.RandomToken`).
pub fn random_token(size: usize) -> Result<String, Error> {
    if size == 0 {
        return Err(Error::crypto("token size must be positive"));
    }
    Ok(URL_SAFE_NO_PAD.encode(random_bytes(size)?))
}

/// Compares two secrets without leaking their contents through timing
/// (`auth.Equal`).
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// Derives a PBKDF2-HMAC-SHA256 hash of `password` in the panel's encoded form
/// `pbkdf2-sha256$<iterations>$<base64 salt>$<base64 key>`.
///
/// Zero iterations selects [`DEFAULT_PASSWORD_ITERATIONS`]; anything outside
/// `1..=MAX_PASSWORD_ITERATIONS` is rejected, as is a password shorter than
/// [`MIN_PASSWORD_LENGTH`] bytes (`auth.HashPassword`).
pub fn pbkdf2_hash(password: &str, iterations: i64) -> Result<String, Error> {
    if password.len() < MIN_PASSWORD_LENGTH {
        return Err(Error::crypto(format!(
            "password must be at least {MIN_PASSWORD_LENGTH} characters"
        )));
    }
    let iterations = if iterations == 0 {
        DEFAULT_PASSWORD_ITERATIONS
    } else {
        iterations
    };
    if !(1..=MAX_PASSWORD_ITERATIONS).contains(&iterations) {
        return Err(Error::crypto(format!(
            "iterations must be between 1 and {MAX_PASSWORD_ITERATIONS}"
        )));
    }
    let salt = random_bytes(PASSWORD_SALT_SIZE)?;
    let mut key = [0u8; PASSWORD_KEY_SIZE];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations as u32, &mut key);
    Ok(format!(
        "{PASSWORD_SCHEME}${iterations}${}${}",
        STANDARD_NO_PAD.encode(&salt),
        STANDARD_NO_PAD.encode(key)
    ))
}

/// Reports whether `password` matches the encoded hash.
///
/// Any malformed encoding, unknown scheme, wrong salt/key size, or
/// out-of-range iteration count returns `false` rather than an error so a bad
/// configuration cannot accidentally authenticate (`auth.VerifyPassword`).
pub fn verify_password_hash(encoded: &str, password: &str) -> bool {
    let Some((iterations, salt, want)) = parse_password_hash(encoded) else {
        return false;
    };
    let mut got = [0u8; PASSWORD_KEY_SIZE];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut got);
    got.ct_eq(&want).into()
}

/// Reports whether `encoded` is a well-formed hash without deriving a key, so
/// startup can reject a typo instead of failing every sign-in
/// (`auth.ValidPasswordHash`).
pub fn valid_password_hash(encoded: &str) -> bool {
    parse_password_hash(encoded).is_some()
}

/// Decodes and validates an encoded hash without running PBKDF2.
fn parse_password_hash(
    encoded: &str,
) -> Option<(u32, [u8; PASSWORD_SALT_SIZE], [u8; PASSWORD_KEY_SIZE])> {
    let parts: Vec<&str> = encoded.split('$').collect();
    if parts.len() != 4 || parts[0] != PASSWORD_SCHEME {
        return None;
    }
    // Rust's i64 parse fails closed on non-numeric or oversized counts before
    // any derivation work, exactly like the Go strconv.Atoi guard.
    let iterations: i64 = parts[1].parse().ok()?;
    if !(1..=MAX_PASSWORD_ITERATIONS).contains(&iterations) {
        return None;
    }
    let salt: [u8; PASSWORD_SALT_SIZE] = STANDARD_NO_PAD.decode(parts[2]).ok()?.try_into().ok()?;
    let key: [u8; PASSWORD_KEY_SIZE] = STANDARD_NO_PAD.decode(parts[3]).ok()?.try_into().ok()?;
    Some((iterations as u32, salt, key))
}

/// Computes HMAC-SHA256 under `secret` over `message`.
fn hmac_sha256(secret: &[u8], message: &[u8]) -> Result<[u8; 32], Error> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret)
        .map_err(|_| Error::crypto("invalid HMAC key"))?;
    mac.update(message);
    let digest = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

/// Derives the public, stable ranking account-id salt from the swarm secret
/// (`config.rankingSalt`). An empty secret yields an empty salt, exactly as the
/// Go helper does.
pub fn ranking_salt(secret: &[u8]) -> Result<String, Error> {
    if secret.is_empty() {
        return Ok(String::new());
    }
    let digest = hmac_sha256(secret, RANKING_SALT_DOMAIN.as_bytes())?;
    Ok(URL_SAFE_NO_PAD.encode(digest))
}

/// Encodes a signed integer exactly like Go's `strconv.FormatInt(value, 36)`.
fn base36_encode(value: i64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let negative = value < 0;
    let mut magnitude = value.unsigned_abs();
    let mut digits = Vec::with_capacity(13);
    if magnitude == 0 {
        digits.push(b'0');
    }
    while magnitude > 0 {
        digits.push(DIGITS[(magnitude % 36) as usize]);
        magnitude /= 36;
    }
    if negative {
        digits.push(b'-');
    }
    digits.reverse();
    String::from_utf8_lossy(&digits).into_owned()
}

/// Parses base36 the way Go's `strconv.ParseInt(text, 36, 64)` does: an
/// optional sign, at least one digit, and either letter case accepted.
fn parse_base36(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let (negative, digits) = match bytes.first()? {
        b'+' => (false, &bytes[1..]),
        b'-' => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i128 = 0;
    for byte in digits {
        let digit = match byte {
            b'0'..=b'9' => (byte - b'0') as i128,
            b'a'..=b'z' => (byte - b'a' + 10) as i128,
            b'A'..=b'Z' => (byte - b'A' + 10) as i128,
            _ => return None,
        };
        value = value.checked_mul(36)?.checked_add(digit)?;
        if negative {
            if -value < i64::MIN as i128 {
                return None;
            }
        } else if value > i64::MAX as i128 {
            return None;
        }
    }
    let signed = if negative { -value } else { value };
    i64::try_from(signed).ok()
}

/// HMAC over the community-credential domain for one installation.
fn credential_signature(secret: &[u8], installation_id: i64) -> Result<String, Error> {
    let digest = hmac_sha256(
        secret,
        format!("community-credential|{installation_id}").as_bytes(),
    )?;
    Ok(URL_SAFE_NO_PAD.encode(&digest[..24]))
}

/// Issues the stateless `gnc1_<base36 id>-<signature>` community credential
/// (`swarm.Hub.issue`).
pub fn swarm_credential(secret: &[u8], installation_id: i64) -> Result<String, Error> {
    let id = format!("{:0>10}", base36_encode(installation_id));
    let signature = credential_signature(secret, installation_id)?;
    Ok(format!("{SWARM_CREDENTIAL_PREFIX}{id}-{signature}"))
}

/// Resolves a community credential to its installation id, or `None` when the
/// shape or signature is wrong (`swarm.Hub.authenticate`).
pub fn authenticate_swarm_credential(secret: &[u8], token: &str) -> Option<i64> {
    let rest = token.strip_prefix(SWARM_CREDENTIAL_PREFIX)?;
    // Ten base36 characters, one dash, then 32 signature characters.
    if rest.len() != 43 || rest.as_bytes()[10] != b'-' {
        return None;
    }
    let installation_id = parse_base36(&rest[..10])?;
    if installation_id <= 0 {
        return None;
    }
    let signature = credential_signature(secret, installation_id).ok()?;
    if bool::from(rest.as_bytes()[11..].ct_eq(signature.as_bytes())) {
        Some(installation_id)
    } else {
        None
    }
}

/// Derives the stateless contributor id `c_<12 base64url characters>`
/// (`swarm.Hub.Enroll`).
pub fn contributor_id(secret: &[u8], installation_id: i64) -> Result<String, Error> {
    let digest = hmac_sha256(
        secret,
        format!("community-contributor|{installation_id}").as_bytes(),
    )?;
    Ok(format!(
        "{CONTRIBUTOR_ID_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(&digest[..9])
    ))
}

/// Draws one pairing code: [`PAIRING_CODE_LENGTH`] characters from
/// [`PAIRING_CODE_ALPHABET`], uniformly (`store.randomCode`).
pub fn random_pairing_code() -> Result<String, Error> {
    let raw = random_bytes(PAIRING_CODE_LENGTH)?;
    Ok(raw
        .iter()
        .map(|byte| PAIRING_CODE_ALPHABET[(byte & 31) as usize] as char)
        .collect())
}

/// Formats a pairing code for display as `ABCD-EFGH` (`store.CreateCode`).
/// Values of any other length pass through unchanged so a malformed input is
/// never mangled into something a user might trust.
pub fn format_pairing_code(code: &str) -> String {
    if code.len() == PAIRING_CODE_LENGTH {
        format!("{}-{}", &code[..4], &code[4..])
    } else {
        code.to_owned()
    }
}

/// Canonicalises a human-typed pairing code: upper case, drop separators, and
/// fold the common 0/O and 1/I/L confusions (`store.NormalizeCode`).
pub fn normalize_pairing_code(input: &str) -> Option<String> {
    let mut out = String::with_capacity(PAIRING_CODE_LENGTH);
    for character in input.trim().to_uppercase().chars() {
        match character {
            '-' | ' ' | '\t' | '\n' | '\r' => continue,
            '0' => out.push('O'),
            '1' | 'I' => out.push('L'),
            other => out.push(other),
        }
    }
    if out.len() != PAIRING_CODE_LENGTH {
        return None;
    }
    let valid = out
        .bytes()
        .all(|byte| byte.is_ascii_uppercase() || (b'2'..=b'9').contains(&byte));
    valid.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 32-byte secret used by the frozen-contract fixtures below.
    const TEST_SECRET: &[u8] = b"test-swarm-secret-0123456789abcd";

    /// Cheap count that verification still accepts, so tests exercise the real
    /// code path without paying for 600k rounds on every case.
    const CHEAP_ITERATIONS: i64 = 1000;

    fn parts(encoded: &str) -> Vec<&str> {
        encoded.split('$').collect()
    }

    fn flip_first(value: &str) -> String {
        let mut bytes = value.as_bytes().to_vec();
        bytes[0] = if bytes[0] == b'A' { b'B' } else { b'A' };
        String::from_utf8(bytes).expect("ascii")
    }

    #[test]
    fn pbkdf2_round_trip() {
        let encoded = pbkdf2_hash("correct horse", CHEAP_ITERATIONS).expect("hash");
        let fields = parts(&encoded);
        assert_eq!(fields.len(), 4);
        assert_eq!(fields[0], PASSWORD_SCHEME);
        assert_eq!(fields[1], "1000");
        let salt = STANDARD_NO_PAD.decode(fields[2]).expect("salt base64");
        assert_eq!(salt.len(), PASSWORD_SALT_SIZE);
        let key = STANDARD_NO_PAD.decode(fields[3]).expect("key base64");
        assert_eq!(key.len(), PASSWORD_KEY_SIZE);
        assert!(!encoded.contains("correct horse"));
        assert!(verify_password_hash(&encoded, "correct horse"));
        assert!(!verify_password_hash(&encoded, "correct horsf"));
        assert!(!verify_password_hash(&encoded, ""));

        // A second hash of the same password must use a fresh salt.
        let other = pbkdf2_hash("correct horse", CHEAP_ITERATIONS).expect("hash");
        assert_ne!(other, encoded);
        assert!(verify_password_hash(&other, "correct horse"));
    }

    #[test]
    fn pbkdf2_uses_default_iterations_and_rejects_bad_bounds() {
        let encoded = pbkdf2_hash("hunter2", 0).expect("hash");
        assert!(encoded.starts_with("pbkdf2-sha256$600000$"));
        assert!(verify_password_hash(&encoded, "hunter2"));

        for password in ["", "a", "abc"] {
            assert!(pbkdf2_hash(password, CHEAP_ITERATIONS).is_err());
        }
        assert!(pbkdf2_hash("abcd", -1).is_err());
        assert!(pbkdf2_hash("abcd", MAX_PASSWORD_ITERATIONS + 1).is_err());
        assert!(pbkdf2_hash("abcd", MIN_PASSWORD_LENGTH as i64).is_ok());
    }

    #[test]
    fn verify_password_hash_rejects_tampered_fields() {
        let encoded = pbkdf2_hash("correct horse", CHEAP_ITERATIONS).expect("hash");
        let fields = parts(&encoded);
        let tampered_salt = format!(
            "{}${}${}${}",
            fields[0],
            fields[1],
            flip_first(fields[2]),
            fields[3]
        );
        assert!(!verify_password_hash(&tampered_salt, "correct horse"));
        let tampered_key = format!(
            "{}${}${}${}",
            fields[0],
            fields[1],
            fields[2],
            flip_first(fields[3])
        );
        assert!(!verify_password_hash(&tampered_key, "correct horse"));
    }

    /// Encodings that both `verify_password_hash` and `valid_password_hash`
    /// must reject, built from a real hash so only the field under test is bad.
    fn malformed_password_hashes(encoded: &str) -> Vec<(&'static str, String)> {
        let fields = parts(encoded);
        let scheme = fields[0];
        let iterations = fields[1];
        let salt = fields[2];
        let key = fields[3];
        let short = STANDARD_NO_PAD.encode(b"short");
        vec![
            ("empty", String::new()),
            ("plaintext", "correct horse".to_owned()),
            ("too few fields", format!("{scheme}${iterations}${salt}")),
            ("too many fields", format!("{encoded}$extra")),
            (
                "unknown scheme",
                format!("pbkdf2-sha1${iterations}${salt}${key}"),
            ),
            (
                "uppercase scheme",
                format!("PBKDF2-SHA256${iterations}${salt}${key}"),
            ),
            ("non-numeric iters", format!("{scheme}$abc${salt}${key}")),
            ("zero iters", format!("{scheme}$0${salt}${key}")),
            ("negative iters", format!("{scheme}$-5${salt}${key}")),
            (
                "oversized iters",
                format!("{scheme}${}${salt}${key}", "9".repeat(30)),
            ),
            ("over cap iters", format!("{scheme}$2000001${salt}${key}")),
            ("empty salt", format!("{scheme}${iterations}$${key}")),
            ("short salt", format!("{scheme}${iterations}${short}${key}")),
            ("short key", format!("{scheme}${iterations}${salt}${short}")),
            (
                "padded salt",
                format!("{scheme}${iterations}${salt}==${key}"),
            ),
            (
                "invalid base64 salt",
                format!("{scheme}${iterations}$!!!!${key}"),
            ),
            (
                "invalid base64 key",
                format!("{scheme}${iterations}${salt}$!!!!"),
            ),
        ]
    }

    #[test]
    fn malformed_hashes_fail_closed() {
        let encoded = pbkdf2_hash("correct horse", CHEAP_ITERATIONS).expect("hash");
        assert!(valid_password_hash(&encoded));
        for (name, malformed) in malformed_password_hashes(&encoded) {
            assert!(
                !verify_password_hash(&malformed, "correct horse"),
                "{name}: malformed hash accepted"
            );
            assert!(
                !valid_password_hash(&malformed),
                "{name}: malformed hash reported valid"
            );
        }
    }

    #[test]
    fn pbkdf2_matches_recorded_go_vectors() {
        // tests/fixtures/pbkdf2-vectors.txt is produced by the Go panel's
        // crypto/pbkdf2, so a crate or encoding change cannot pass silently.
        let fixture = include_str!("../tests/fixtures/pbkdf2-vectors.txt");
        let mut checked = 0;
        for line in fixture.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split('\t');
            let password = fields.next().expect("password field");
            let iterations: i64 = fields
                .next()
                .expect("iterations field")
                .parse()
                .expect("iters");
            let encoded = fields.next().expect("encoded field");
            assert_eq!(fields.next(), None, "unexpected extra field in {line}");
            assert!(
                valid_password_hash(encoded),
                "fixture hash rejected: {encoded}"
            );
            assert!(
                verify_password_hash(encoded, password),
                "fixture hash does not verify: {encoded}"
            );
            assert!(
                !verify_password_hash(encoded, &format!("{password}x")),
                "wrong password accepted: {encoded}"
            );
            assert_eq!(parts(encoded)[1], iterations.to_string());
            checked += 1;
        }
        assert!(checked >= 3, "expected at least three fixture vectors");
    }

    #[test]
    fn hash_token_is_hex_sha256() {
        assert_eq!(hash_token("x"), hash_token("x"));
        assert_ne!(hash_token("x"), hash_token("y"));
        assert_eq!(hash_token("x").len(), 64);
        assert!(hash_token("x").bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            hash_token("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn random_tokens_are_unique_base64url() {
        let first = random_token(32).expect("token");
        let second = random_token(32).expect("token");
        assert_eq!(first.len(), 43);
        assert_ne!(first, second);
        assert!(!first.contains(['+', '/', '=']));
        assert!(random_token(0).is_err());
    }

    #[test]
    fn constant_time_eq_compares_content() {
        assert!(constant_time_eq("secret", "secret"));
        assert!(!constant_time_eq("secret", "secreu"));
        assert!(!constant_time_eq("secret", "secre"));
    }

    #[test]
    fn ranking_salt_matches_the_go_contract() {
        let salt = ranking_salt(TEST_SECRET).expect("salt");
        // Frozen output of the Go HMAC domain; changing it invalidates every
        // persisted ranking account id.
        assert_eq!(salt, "mo1s5F5AOG1662icqlDra7iCcVo2QlCC_97Yseoh2EY");
        assert_eq!(salt.len(), 43);
        assert!(!salt.contains(['+', '/', '=']));
        assert_eq!(ranking_salt(TEST_SECRET).expect("salt"), salt);
        assert_eq!(ranking_salt(b"").expect("empty"), "");
        assert_ne!(ranking_salt(b"another-secret").expect("salt"), salt);
    }

    #[test]
    fn swarm_credentials_match_the_go_contract() {
        // Frozen `gnc1_` credential for installation 42: base36 id padded to ten
        // characters, a dash, then 24 HMAC bytes as unpadded base64url.
        let token = swarm_credential(TEST_SECRET, 42).expect("credential");
        assert_eq!(token, "gnc1_0000000016-8rTzzhkUYEr_RH66Sug1XgODZl74Rk3Z");
        assert_eq!(token.len(), 48);
        assert_eq!(&token[SWARM_CREDENTIAL_PREFIX.len()..][..10], "0000000016");
        assert_eq!(token.as_bytes()[15], b'-');
        assert_eq!(authenticate_swarm_credential(TEST_SECRET, &token), Some(42));

        // Wrong secret, tampered signature, wrong shape, and non-positive ids
        // must all fail closed.
        assert_eq!(authenticate_swarm_credential(b"other-secret", &token), None);
        let mut tampered = token.clone();
        tampered.replace_range(47..48, "x");
        assert_eq!(authenticate_swarm_credential(TEST_SECRET, &tampered), None);
        assert_eq!(authenticate_swarm_credential(TEST_SECRET, "gnc1_"), None);
        assert_eq!(
            authenticate_swarm_credential(
                TEST_SECRET,
                "gnc1_0000000000-8rTzzhkUYEr_RH66Sug1XgODZl74Rk3Z"
            ),
            None
        );
        assert_eq!(
            authenticate_swarm_credential(TEST_SECRET, "8rTzzhkUYEr_RH66Sug1XgODZl74Rk3Z"),
            None
        );
    }

    #[test]
    fn contributor_id_matches_the_go_contract() {
        let contributor = contributor_id(TEST_SECRET, 42).expect("contributor");
        // Frozen output of the contributor HMAC domain: "c_" plus nine bytes.
        assert_eq!(contributor, "c_oElTScfsWT2h");
        assert_eq!(contributor.len(), 14);
        assert!(!contributor.contains(['+', '/', '=']));
        assert_ne!(
            contributor,
            contributor_id(TEST_SECRET, 43).expect("contributor")
        );
        // The credential and contributor domains are independent: neither value
        // contains a piece of the other's HMAC.
        let credential = swarm_credential(TEST_SECRET, 42).expect("credential");
        assert!(!credential.contains(&contributor[2..]));
        assert!(!contributor.contains(&credential[16..20]));
    }

    #[test]
    fn pairing_codes_use_the_store_alphabet_and_format() {
        let code = random_pairing_code().expect("code");
        assert_eq!(code.len(), PAIRING_CODE_LENGTH);
        assert!(
            code.bytes()
                .all(|byte| PAIRING_CODE_ALPHABET.contains(&byte)),
            "unexpected character in {code}"
        );
        // The alphabet has no ambiguous 0/1/I/O characters.
        for ambiguous in ['0', '1', 'I', 'O'] {
            assert!(!PAIRING_CODE_ALPHABET.contains(&(ambiguous as u8)));
        }

        let formatted = format_pairing_code(&code);
        assert_eq!(formatted.len(), PAIRING_CODE_LENGTH + 1);
        assert_eq!(formatted.as_bytes()[4], b'-');
        assert_eq!(format_pairing_code("short"), "short");

        assert_ne!(random_pairing_code().expect("code"), "");
    }

    #[test]
    fn normalize_pairing_code_folds_typos() {
        assert_eq!(
            normalize_pairing_code("abcd-efgh").as_deref(),
            Some("ABCDEFGH")
        );
        assert_eq!(
            normalize_pairing_code("  abcd efgh  ").as_deref(),
            Some("ABCDEFGH")
        );
        // 0 -> O and 1/I -> L, then '-' and spaces are dropped.
        assert_eq!(
            normalize_pairing_code("a0cd-1efh").as_deref(),
            Some("AOCDLEFH")
        );
        assert_eq!(normalize_pairing_code("ABC"), None);
        assert_eq!(normalize_pairing_code("ABCDEFGHJ"), None);
        assert_eq!(normalize_pairing_code("ABCD$FGH"), None);
        assert_eq!(
            normalize_pairing_code("ABCD-EFGO").as_deref(),
            Some("ABCDEFGO")
        );
    }
}
