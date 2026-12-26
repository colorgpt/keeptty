//! History at rest is encrypted (M6): journals, checkpoints, keyframes, history segments,
//! their text index, `meta.json` and `state.json`. Agent panes print prompts, code and
//! sometimes tokens; tmux-resurrect, Zellij, cmux and herdr keep that as plain text.
//!
//! - Cipher: ChaCha20-Poly1305 (ring), a random 96-bit nonce per sealed piece.
//! - Key: 32 random bytes made on first use, kept in the macOS login Keychain (service
//!   "keeptty", account "history-key"). When `KEEPTTY_HOME` is set (tests, custom setups), with
//!   `KEEPTTY_KEY_STORE=file`, or without a login Keychain (Linux), it's a 0600 file
//!   `history.key` in keeptty's folder instead.
//! - A sealed file is `PMXE` `1` `nonce(12)` `ciphertext+tag`. The journal is append-only,
//!   so each record is sealed on its own and wrapped in a record of kind 9.
//! - Files written before encryption (or with `history.encrypt = false`) stay readable.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};

pub const MAGIC: &[u8; 5] = b"PMXE1";
/// A journal record whose data is a sealed record.
pub const REC_SEALED: u8 = 9;

/// Encrypt new files? `history.encrypt` in config.toml; `KEEPTTY_ENCRYPT=0` turns it off.
pub fn enabled() -> bool {
    std::env::var("KEEPTTY_ENCRYPT").as_deref() != Ok("0") && crate::config::get().history.encrypt
}

/// Where the key lives, for `keeptty status` and the docs.
pub fn key_place() -> String {
    match store() {
        Some(p) => format!("file {} (0600)", p.display()),
        None => "macOS login Keychain (service \"keeptty\", account \"history-key\")".into(),
    }
}

/// `None` = the Keychain; `Some(path)` = the key file.
fn store() -> Option<PathBuf> {
    let home = crate::paths::get().home;
    let custom = std::env::var_os("KEEPTTY_HOME").is_some_and(|h| !h.is_empty());
    let file = std::env::var("KEEPTTY_KEY_STORE").as_deref() == Ok("file");
    let keychain = cfg!(target_os = "macos")
        && Path::new(&crate::shell::home()).join("Library/Keychains/login.keychain-db").exists();
    if custom || file || !keychain {
        Some(home.join("history.key"))
    } else {
        None
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    (s.len() % 2 == 0).then_some(())?;
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

fn load_or_make() -> Result<Vec<u8>, String> {
    match store() {
        Some(path) => {
            if let Ok(s) = fs::read_to_string(&path) {
                return unhex(&s).filter(|k| k.len() == 32).ok_or_else(|| format!("{} is damaged", path.display()));
            }
            let k = fresh();
            if let Some(d) = path.parent() {
                fs::create_dir_all(d).map_err(|e| e.to_string())?;
            }
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            f.write_all(hex(&k).as_bytes()).map_err(|e| e.to_string())?;
            Ok(k)
        }
        None => keychain(),
    }
}

fn fresh() -> Vec<u8> {
    let mut k = vec![0u8; 32];
    getrandom::getrandom(&mut k).expect("random");
    k
}

#[cfg(target_os = "macos")]
fn keychain() -> Result<Vec<u8>, String> {
    use security_framework::passwords::{get_generic_password, set_generic_password};
    match get_generic_password("keeptty", "history-key") {
        Ok(v) => unhex(&String::from_utf8_lossy(&v)).filter(|k| k.len() == 32).ok_or_else(|| "the Keychain's keeptty history key is damaged".into()),
        Err(e) if e.code() == -25300 => {
            let k = fresh();
            set_generic_password("keeptty", "history-key", hex(&k).as_bytes()).map_err(|e| format!("Keychain: {e}"))?;
            Ok(k)
        }
        Err(e) => Err(format!("Keychain: {e}")),
    }
}

#[cfg(not(target_os = "macos"))]
fn keychain() -> Result<Vec<u8>, String> {
    Err("no Keychain on this system".into())
}

fn key() -> Option<&'static LessSafeKey> {
    static K: OnceLock<Option<LessSafeKey>> = OnceLock::new();
    K.get_or_init(|| match load_or_make() {
        Ok(k) => Some(LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &k).expect("key"))),
        Err(e) => {
            eprintln!("[{}] history key: {e}; history is written unencrypted until it's fixed", crate::persist::now_ms());
            None
        }
    })
    .as_ref()
}

/// False when files should be encrypted but there's no key to do it with. Undo keeps copies of
/// your files, secrets included, so it stops rather than write them as they are.
pub fn usable() -> bool {
    !enabled() || key().is_some()
}

/// Encrypts `plain` (or returns it as is when encryption is off or there's no key).
pub fn seal(plain: &[u8]) -> Vec<u8> {
    if !enabled() {
        return plain.to_vec();
    }
    let Some(k) = key() else { return plain.to_vec() };
    let mut nonce = [0u8; 12];
    getrandom::getrandom(&mut nonce).expect("random");
    let mut buf = plain.to_vec();
    if k.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(MAGIC), &mut buf).is_err() {
        return plain.to_vec();
    }
    let mut out = Vec::with_capacity(buf.len() + 17);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&buf);
    out
}

/// Decrypts a sealed piece; anything that isn't sealed comes back unchanged. `None` when it
/// is sealed but can't be opened (another key, or damaged).
pub fn open(data: Vec<u8>) -> Option<Vec<u8>> {
    if !data.starts_with(MAGIC) {
        return Some(data);
    }
    if data.len() < MAGIC.len() + 12 + 16 {
        return None;
    }
    let k = key()?;
    let nonce: [u8; 12] = data[MAGIC.len()..MAGIC.len() + 12].try_into().ok()?;
    let mut buf = data[MAGIC.len() + 12..].to_vec();
    let n = k.open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(MAGIC), &mut buf).ok()?.len();
    buf.truncate(n);
    Some(buf)
}

/// Reads a file and decrypts it.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let d = fs::read(path)?;
    open(d).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{} can't be decrypted (another history key?)", path.display())))
}

/// Encrypts and writes a file atomically.
pub fn write_atomic(path: &Path, plain: &[u8]) -> io::Result<()> {
    crate::persist::write_atomic(path, &seal(plain))
}

/// A journal record, sealed (when encryption is on).
pub fn seal_record(rec: Vec<u8>) -> Vec<u8> {
    if !enabled() || key().is_none() {
        return rec;
    }
    crate::persist::record(REC_SEALED, 0, &seal(&rec))
}

/// A journal's bytes with every sealed record opened, so readers see plain records. A record
/// cut short by a crash ends it.
pub fn open_records(buf: &[u8]) -> Vec<u8> {
    if !buf.windows(MAGIC.len()).any(|w| w == MAGIC) {
        return buf.to_vec();
    }
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i + 13 <= buf.len() {
        let kind = buf[i];
        let len = u32::from_be_bytes([buf[i + 9], buf[i + 10], buf[i + 11], buf[i + 12]]) as usize;
        let end = i + 13 + len;
        if end > buf.len() {
            break;
        }
        if kind == REC_SEALED {
            if let Some(inner) = open(buf[i + 13..end].to_vec()) {
                out.extend_from_slice(&inner);
            }
        } else {
            out.extend_from_slice(&buf[i..end]);
        }
        i = end;
    }
    out
}

/// `keeptty __decrypt FILE`: prints a file of keeptty's decrypted (tests and debugging).
pub fn cli(args: &[String]) -> anyhow::Result<i32> {
    use std::io::Write;
    let Some(f) = args.get(1) else {
        eprintln!("usage: keeptty __decrypt FILE");
        return Ok(1);
    };
    let raw = fs::read(f)?;
    let plain = if f.ends_with(".jnl") || f.ends_with(".key") { open_records(&raw) } else { open(raw).ok_or_else(|| anyhow::anyhow!("{f} can't be decrypted"))? };
    let out = if f.ends_with(".zst") { zstd::decode_all(&plain[..])? } else { plain };
    std::io::stdout().write_all(&out)?;
    Ok(0)
}

/// Tests use a throwaway key file, never the login Keychain.
#[cfg(test)]
pub fn test_key() -> PathBuf {
    static ONCE: OnceLock<PathBuf> = OnceLock::new();
    ONCE.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("keeptty-crypt-{}", std::process::id()));
        std::env::set_var("KEEPTTY_KEY_STORE", "file");
        std::env::set_var("KEEPTTY_HOME", &dir);
        std::env::set_var("KEEPTTY_CONFIG", dir.join("none.toml"));
        assert!(key().is_some());
        dir
    })
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_and_records() {
        let dir = test_key();
        let s = seal(b"hello secret");
        assert!(s.starts_with(MAGIC));
        assert!(!s.windows(6).any(|w| w == b"secret"));
        assert_eq!(open(s.clone()).unwrap(), b"hello secret");
        let mut bad = s.clone();
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert!(open(bad).is_none(), "tampering is caught");
        assert_eq!(open(b"plain".to_vec()).unwrap(), b"plain");
        let r1 = crate::persist::record(1, 5, b"abc");
        let r2 = crate::persist::record(2, 6, b"\0\x10\0\x05");
        let mut j = seal_record(r1.clone());
        j.extend(seal_record(r2.clone()));
        j.extend_from_slice(&seal_record(crate::persist::record(1, 7, b"cut"))[..20]);
        let mut want = r1;
        want.extend(r2);
        assert_eq!(open_records(&j), want, "sealed records open; a torn tail is dropped");
        let _ = fs::remove_dir_all(&dir);
    }
}
