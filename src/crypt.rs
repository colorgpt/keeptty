//! History at rest is encrypted (M6): journals, checkpoints, keyframes, history segments,
//! their text index, `meta.json` and `state.json`. Agent panes print prompts, code and
//! sometimes tokens; tmux-resurrect, Zellij, cmux and herdr keep that as plain text.
//!
//! - Cipher: ChaCha20-Poly1305 (ring), a random 96-bit nonce per sealed piece.
//! - Key: 32 random bytes made on first use, kept in the macOS login Keychain (service
//!   "keeptty", account "history-key"). With `KEEPTTY_HOME` pointing at a folder of your own
//!   (tests, custom setups), with `KEEPTTY_KEY_STORE=file`, or without a login Keychain (Linux),
//!   it's a 0600 file `history.key` in keeptty's folder instead. So it is when undo in Claude
//!   Code (`undo_hook.rs`) was here first: it runs with every message, and macOS asks for
//!   permission again after each update of a program that isn't signed.
//! - A sealed file is `PMXE` `1` `nonce(12)` `ciphertext+tag`. The journal is append-only,
//!   so each record is sealed on its own and wrapped in a record of kind 9.
//! - Files written before encryption (or with `history.encrypt = false`) stay readable.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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

static NO_NEW_ITEM: AtomicBool = AtomicBool::new(false);

/// For `keeptty undo` and its hooks: if there is no key yet, make a file, not a Keychain item.
pub fn no_new_item() {
    NO_NEW_ITEM.store(true, Ordering::Relaxed);
}

/// What decides where the key is.
struct Facts {
    /// keeptty's folder isn't the usual one.
    own_home: bool,
    /// `KEEPTTY_KEY_STORE=file`.
    forced: bool,
    /// This Mac has a login Keychain.
    keychain: bool,
    /// There is a key file.
    file: bool,
    no_new_item: bool,
}

/// Should the key be a file? `item` asks the Keychain whether it has one: every program has to
/// come to the same answer, or it can't read what the others wrote.
fn in_file(f: &Facts, item: impl FnOnce() -> bool) -> bool {
    f.own_home || f.forced || !f.keychain || ((f.file || f.no_new_item) && !item())
}

/// `None` = the Keychain; `Some(path)` = the key file.
fn store() -> Option<PathBuf> {
    static S: OnceLock<Option<PathBuf>> = OnceLock::new();
    S.get_or_init(|| {
        let home = crate::paths::get().home;
        let path = home.join("history.key");
        let usual = crate::paths::default_home();
        let same = |a: &Path, b: &Path| a == b || fs::canonicalize(a).is_ok_and(|a| fs::canonicalize(b).is_ok_and(|b| a == b));
        let f = Facts {
            // Every pane has `KEEPTTY_HOME`, also when it's the usual folder.
            own_home: !same(&home, &usual),
            forced: std::env::var("KEEPTTY_KEY_STORE").as_deref() == Ok("file"),
            keychain: cfg!(target_os = "macos") && Path::new(&crate::shell::home()).join("Library/Keychains/login.keychain-db").exists(),
            file: path.exists(),
            no_new_item: NO_NEW_ITEM.load(Ordering::Relaxed),
        };
        in_file(&f, || has_item("keeptty", "history-key")).then_some(path)
    })
    .clone()
}

/// Whether the Keychain has an item. It reads no secret, so macOS never asks you about it.
#[cfg(target_os = "macos")]
fn has_item(service: &str, account: &str) -> bool {
    use security_framework::item::{ItemClass, ItemSearchOptions};
    ItemSearchOptions::new().class(ItemClass::generic_password()).service(service).account(account).load_attributes(true).search().is_ok_and(|r| !r.is_empty())
}

#[cfg(not(target_os = "macos"))]
fn has_item(_: &str, _: &str) -> bool {
    false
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
            if !path.exists() {
                make_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            }
            let s = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            unhex(&s).filter(|k| k.len() == 32).ok_or_else(|| format!("{} is damaged", path.display()))
        }
        None => keychain(),
    }
}

/// Makes the key file. Several programs may do it at the same moment: the first one's key stays,
/// and it's there whole or not at all.
fn make_file(path: &Path) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".key-{}", uuid::Uuid::new_v4().simple()));
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let r = f.write_all(hex(&fresh()).as_bytes()).and_then(|_| f.sync_all()).and_then(|_| match fs::hard_link(&tmp, path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    });
    let _ = fs::remove_file(&tmp);
    r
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
    fn everyone_finds_the_same_key() {
        let f = |own_home, file, no_new_item| Facts { own_home, forced: false, keychain: true, file, no_new_item };
        let yes = || true;
        let no = || false;
        // The server, and anything typed in one of its panes: the Keychain.
        assert!(!in_file(&f(false, false, false), no) && !in_file(&f(false, false, true), yes));
        // Undo in Claude Code came first: a file, and the server started later uses it too.
        assert!(in_file(&f(false, false, true), no) && in_file(&f(false, true, false), no));
        // A stray file next to the Keychain's key: the Keychain's.
        assert!(!in_file(&f(false, true, true), yes));
        // Tests and folders of your own: a file, and the Keychain isn't even asked.
        assert!(in_file(&f(true, false, false), || unreachable!()));
    }

    /// Puts a made-up item in the login Keychain and takes it out again, so only by hand:
    /// `cargo test a_keychain_item -- --ignored`.
    #[test]
    #[ignore]
    #[cfg(target_os = "macos")]
    fn a_keychain_item_is_found_without_reading_it() {
        use security_framework::passwords::{delete_generic_password, set_generic_password};
        let name = format!("keeptty-test-{}", uuid::Uuid::new_v4());
        assert!(!has_item(&name, "a"));
        set_generic_password(&name, "a", b"made up").unwrap();
        let (found, other) = (has_item(&name, "a"), has_item(&name, "b"));
        delete_generic_password(&name, "a").unwrap();
        assert!(found && !other && !has_item(&name, "a"));
    }

    #[test]
    fn a_key_file_made_twice_at_once_is_one_key() {
        let dir = std::env::temp_dir().join(format!("keeptty-key-{}", uuid::Uuid::new_v4()));
        let path = dir.join("history.key");
        let got: Vec<String> = std::thread::scope(|s| {
            let t: Vec<_> = (0..16)
                .map(|_| {
                    s.spawn(|| {
                        make_file(&path).unwrap();
                        fs::read_to_string(&path).unwrap()
                    })
                })
                .collect();
            t.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(got.iter().all(|g| g.len() == 64 && *g == got[0]));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "nothing left behind");
        let _ = fs::remove_dir_all(&dir);
    }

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
