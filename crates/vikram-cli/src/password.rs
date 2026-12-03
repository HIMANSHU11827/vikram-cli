//! Web login passwords: PBKDF2-HMAC-SHA256 verifiers and a hidden prompt.
//!
//! The store keeps only `salt`, `hash` and the iteration count. The password itself is never
//! written anywhere, and a verifier is compared in constant time.

use std::io::{self, IsTerminal, Write};

/// NIST SP 800-132 recommends a work factor; this is the OWASP 2023 figure for PBKDF2-HMAC-SHA256.
pub const ITERATIONS: u32 = 210_000;
pub const MIN_LENGTH: usize = 8;

/// A salt and hash to persist, in the form the store keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verifier {
    pub salt: String,
    pub hash: String,
    pub iterations: u32,
}

pub fn hash_password(password: &str) -> Result<Verifier, String> {
    hash_with(password, ITERATIONS)
}

/// Lower iteration counts exist for tests; every real account uses [`ITERATIONS`].
pub fn hash_with(password: &str, iterations: u32) -> Result<Verifier, String> {
    if password.chars().count() < MIN_LENGTH {
        return Err(format!("password must be at least {MIN_LENGTH} characters"));
    }
    let salt_bytes = random_bytes(16);
    let hash = pbkdf2(password.as_bytes(), &salt_bytes, iterations.max(1));
    Ok(Verifier {
        salt: to_hex(&salt_bytes),
        hash: to_hex(&hash),
        iterations: iterations.max(1),
    })
}

pub fn verify(password: &str, salt: &str, hash: &str, iterations: u32) -> bool {
    let Ok(salt) = from_hex(salt) else {
        return false;
    };
    let Ok(expected) = from_hex(hash) else {
        return false;
    };
    let actual = pbkdf2(password.as_bytes(), &salt, iterations.max(1));
    use subtle::ConstantTimeEq;
    actual.as_slice().ct_eq(expected.as_slice()).into()
}

fn pbkdf2(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    // One block: the derived key is exactly one SHA-256 output. `U1 = HMAC(P, S || 1)`, then
    // `U_n = HMAC(P, U_{n-1})` and the result is the xor of every U.
    let mut seed = Vec::with_capacity(salt.len() + 4);
    seed.extend_from_slice(salt);
    seed.extend_from_slice(&1u32.to_be_bytes());
    let mut block = hmac(password, &seed);
    let mut derived = block;
    for _ in 1..iterations.max(1) {
        block = hmac(password, &block);
        for (out, byte) in derived.iter_mut().zip(block.iter()) {
            *out ^= byte;
        }
    }
    derived
}

fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts keys of every length");
    mac.update(data);
    let tag = mac.finalize();
    let bytes = tag.into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

fn random_bytes(count: usize) -> Vec<u8> {
    use rand::RngCore;
    let mut buffer = vec![0u8; count];
    rand::rng().fill_bytes(&mut buffer);
    buffer
}

pub fn to_hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn from_hex(text: &str) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) {
        return Err("hex value has an odd length".to_owned());
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks(2) {
        let pair = std::str::from_utf8(pair).map_err(|_| "hex value is not utf-8".to_owned())?;
        out.push(u8::from_str_radix(pair, 16).map_err(|_| "hex value is malformed".to_owned())?);
    }
    Ok(out)
}

/// Read a password without echoing it. The terminal is restored even on cancellation or error.
pub fn prompt(label: &str) -> Result<String, String> {
    if !io::stdin().is_terminal() {
        return Err("stdin is not a terminal; use --password-stdin".to_owned());
    }
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
    use crossterm::terminal;

    print!("{label}");
    io::stdout().flush().map_err(|error| error.to_string())?;
    terminal::enable_raw_mode().map_err(|error| format!("cannot hide input: {error}"))?;
    let guard = RawMode;
    let mut password = String::new();
    loop {
        let event = match read() {
            Ok(event) => event,
            Err(error) => {
                drop(guard);
                println!();
                return Err(format!("cannot read the password: {error}"));
            }
        };
        let Event::Key(key) = event else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Enter => break,
            KeyCode::Backspace => {
                password.pop();
            }
            KeyCode::Esc => {
                drop(guard);
                println!();
                return Err("cancelled".to_owned());
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                drop(guard);
                println!();
                return Err("cancelled".to_owned());
            }
            KeyCode::Char(character) => password.push(character),
            _ => {}
        }
    }
    drop(guard);
    println!();
    Ok(password)
}

struct RawMode;

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// One line from stdin, without the newline. Used by `--password-stdin` and automation.
pub fn read_stdin_line() -> Result<String, String> {
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|error| format!("cannot read the password: {error}"))?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

#[cfg(test)]
mod password_tests {
    use super::*;

    #[test]
    fn a_password_round_trips_and_a_wrong_one_does_not() {
        let verifier = hash_with("correct horse battery", 1_000).expect("hash");
        assert!(verify(
            "correct horse battery",
            &verifier.salt,
            &verifier.hash,
            verifier.iterations
        ));
        assert!(!verify(
            "correct horse battery!",
            &verifier.salt,
            &verifier.hash,
            verifier.iterations
        ));
        assert!(!verify(
            "correct horse battery",
            &verifier.salt,
            &"00".repeat(32),
            verifier.iterations
        ));
    }

    #[test]
    fn salting_is_random_and_hex_is_strict() {
        let first = hash_with("same password", 100).expect("hash");
        let second = hash_with("same password", 100).expect("hash");
        assert_ne!(first.salt, second.salt);
        assert_ne!(first.hash, second.hash);
        assert_eq!(from_hex(&first.hash).expect("decode").len(), 32);
        assert!(from_hex("abc").is_err());
        assert!(from_hex("zz").is_err());
    }

    #[test]
    fn short_passwords_are_refused() {
        assert!(hash_with("short", 100).is_err());
        assert!(hash_with("long enough", 100).is_ok());
    }

    #[test]
    fn a_low_iteration_verifier_is_still_one_way_and_cheap_to_check() {
        let started = std::time::Instant::now();
        let verifier = hash_with("test password", 2_000).expect("hash");
        assert!(verify(
            "test password",
            &verifier.salt,
            &verifier.hash,
            verifier.iterations
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }
}
