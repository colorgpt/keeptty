//! Keyless: agents in keeptty panes only ever hold stand-in keys. See ../KEYLESS.md.
//!
//! This file holds what the relay (relay.rs), the daemon and the CLI share: the config
//! (key names, the hosts each key is tied to, the allow list; never a real key), the key
//! store (the macOS login Keychain; a 0600 file for tests and Linux), stand-in keys,
//! host rules and the masker that hides real keys in responses and pane output.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Every stand-in key carries this marker after its provider prefix.
pub const MARK: &str = "keyless-";
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const SERVICE: &str = "keeptty-keyless";

/// Hosts the agents themselves need, so Claude Code's and Codex's own sign-ins keep working.
/// Their traffic passes through untouched (a plain tunnel) unless a key is tied to the host.
pub const AGENTS: &[&str] = &[
    "anthropic.com", "*.anthropic.com", "claude.ai", "*.claude.ai", "claude.com", "*.claude.com",
    "openai.com", "*.openai.com", "chatgpt.com", "*.chatgpt.com", "oaistatic.com", "*.oaistatic.com",
    "*.googleapis.com", "accounts.google.com", "sentry.io", "*.sentry.io", "statsig.com", "*.statsig.com",
];
/// Code hosting and package registries.
pub const CODE: &[&str] = &[
    "github.com", "*.github.com", "*.githubusercontent.com", "ghcr.io", "gitlab.com", "*.gitlab.com",
    "bitbucket.org", "registry.npmjs.org", "*.npmjs.org", "registry.yarnpkg.com", "*.yarnpkg.com", "jsr.io",
    "pypi.org", "*.pypi.org", "files.pythonhosted.org", "crates.io", "*.crates.io", "rubygems.org",
    "*.rubygems.org", "proxy.golang.org", "sum.golang.org", "go.dev", "repo.maven.apache.org",
    "repo1.maven.org", "deno.land", "*.deno.land", "formulae.brew.sh", "*.docker.io", "*.docker.com",
];

pub fn default_allow() -> Vec<String> {
    vec!["@agents".into(), "@code".into()]
}

/// A key's name, the hosts it may go to, and the environment variables panes see it as.
/// Never holds the real key.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KeyMeta {
    pub name: String,
    pub hosts: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    pub stand_in: String,
    #[serde(default)]
    pub added_ms: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    /// New panes are keyless unless started with --no-keyless.
    #[serde(default)]
    pub on: bool,
    /// Hosts every keyless pane may reach: patterns, `@agents`, `@code` or `*`.
    #[serde(default = "default_allow")]
    pub allow: Vec<String>,
    #[serde(default)]
    pub keys: Vec<KeyMeta>,
}

impl Default for Config {
    fn default() -> Self {
        Config { on: false, allow: default_allow(), keys: vec![] }
    }
}

/// One keyless pane's rules. `token` is its password for the relay.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PaneRule {
    /// Keys this pane gets; None = every key.
    #[serde(default)]
    pub keys: Option<Vec<String>>,
    /// Hosts allowed for this pane on top of the global list.
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub token: String,
}

impl PaneRule {
    pub fn has_key(&self, name: &str) -> bool {
        self.keys.as_ref().is_none_or(|l| l.iter().any(|k| k == name))
    }
}

pub fn dir(home: &Path) -> PathBuf {
    home.join("keyless")
}

pub fn config_path(home: &Path) -> PathBuf {
    dir(home).join("config.json")
}

pub fn load_config(home: &Path) -> Config {
    fs::read(config_path(home)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save_config(home: &Path, c: &Config) -> Result<()> {
    let d = dir(home);
    fs::create_dir_all(&d)?;
    fs::set_permissions(&d, fs::Permissions::from_mode(0o700))?;
    let tmp = d.join("config.json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(c)? + "\n")?;
    fs::rename(&tmp, config_path(home))?;
    Ok(())
}

// ---------- the key store ----------

/// A real key and the hosts it may go to. They are stored together, so the binding can't
/// be changed by editing config.json (which any program can write): changing it means
/// writing the key store, which on a Mac is the Keychain.
#[derive(Serialize, Deserialize, Clone)]
pub struct Secret {
    pub key: String,
    pub hosts: Vec<String>,
}

/// Test mode (`KEEPTTY_KEYLESS_TEST=1`): keys come from a separate test file, never the real
/// store, and only then may tests point hosts at a local fake API and trust its test CA.
/// A program that restarts keeptty with those settings gets no real key.
pub fn test_mode() -> bool {
    std::env::var("KEEPTTY_KEYLESS_TEST").as_deref() == Ok("1")
}

/// Where real keys live: the macOS login Keychain, or (Linux, `KEEPTTY_KEYLESS_STORE=file`)
/// a 0600 file in keeptty's folder.
pub enum Store {
    Keychain,
    File(PathBuf),
}

impl Store {
    pub fn get(home: &Path) -> Store {
        if test_mode() {
            return Store::File(dir(home).join("test-secrets.json"));
        }
        let file = std::env::var("KEEPTTY_KEYLESS_STORE").as_deref() == Ok("file") || !cfg!(target_os = "macos");
        if file {
            Store::File(dir(home).join("secrets.json"))
        } else {
            Store::Keychain
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Store::Keychain => "macOS login Keychain (service \"keeptty-keyless\")".into(),
            Store::File(p) if test_mode() => format!("TEST file {} (KEEPTTY_KEYLESS_TEST)", p.display()),
            Store::File(p) => format!("file {} (0600)", p.display()),
        }
    }

    fn read_file(p: &Path) -> HashMap<String, Secret> {
        fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn write_file(p: &Path, m: &HashMap<String, Secret>) -> Result<()> {
        if let Some(d) = p.parent() {
            fs::create_dir_all(d)?;
        }
        let tmp = p.with_extension("tmp");
        let _ = fs::remove_file(&tmp);
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(&serde_json::to_vec(m)?)?;
        drop(f);
        fs::rename(&tmp, p)?;
        Ok(())
    }

    pub fn set(&self, name: &str, s: &Secret) -> Result<()> {
        match self {
            Store::File(p) => {
                let mut m = Self::read_file(p);
                m.insert(name.into(), s.clone());
                Self::write_file(p, &m)
            }
            Store::Keychain => {
                let mut v = serde_json::to_string(s)?;
                let r = keychain::set(name, &v);
                unsafe { v.as_bytes_mut().fill(b'0') };
                r
            }
        }
    }

    pub fn read(&self, name: &str) -> Option<Secret> {
        match self {
            Store::File(p) => Self::read_file(p).remove(name),
            Store::Keychain => keychain::get(name).and_then(|v| serde_json::from_str(&v).ok()),
        }
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        match self {
            Store::File(p) => {
                let mut m = Self::read_file(p);
                m.remove(name);
                Self::write_file(p, &m)
            }
            Store::Keychain => keychain::delete(name),
        }
    }
}

#[cfg(target_os = "macos")]
mod keychain {
    use super::SERVICE;
    use security_framework::passwords;

    pub fn set(name: &str, value: &str) -> anyhow::Result<()> {
        passwords::set_generic_password(SERVICE, name, value.as_bytes()).map_err(|e| anyhow::anyhow!("Keychain: {e}"))
    }
    pub fn get(name: &str) -> Option<String> {
        passwords::get_generic_password(SERVICE, name).ok().and_then(|b| String::from_utf8(b).ok())
    }
    pub fn delete(name: &str) -> anyhow::Result<()> {
        match passwords::delete_generic_password(SERVICE, name) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == -25300 => Ok(()), // errSecItemNotFound
            Err(e) => Err(anyhow::anyhow!("Keychain: {e}")),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod keychain {
    pub fn set(_: &str, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("no Keychain on this system")
    }
    pub fn get(_: &str) -> Option<String> {
        None
    }
    pub fn delete(_: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

// ---------- stand-ins and tokens ----------

/// Known key prefixes. A stand-in keeps its real key's prefix so tools that check the
/// format ("sk-ant-…", "ghp_…") still accept it.
const PREFIXES: &[&str] = &[
    "sk-ant-api03-", "sk-ant-admin01-", "sk-ant-", "sk-proj-", "sk-svcacct-", "sk-admin-", "sk-or-v1-",
    "sk_live_", "sk_test_", "rk_live_", "rk_test_", "github_pat_", "ghp_", "gho_", "ghu_", "ghs_",
    "glpat-", "hf_", "xoxb-", "xoxp-", "gsk_", "pplx-", "r8_", "npm_", "dop_v1_", "AIza", "sk-",
];

pub fn random(n: usize) -> String {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(n);
    let mut buf = [0u8; 64];
    while out.len() < n {
        getrandom::getrandom(&mut buf).expect("random");
        for b in buf {
            if b < 248 && out.len() < n {
                out.push(ABC[(b % 62) as usize] as char);
            }
        }
    }
    out
}

pub fn stand_in_for(real: &str) -> String {
    let pre = PREFIXES.iter().find(|p| real.starts_with(**p)).copied().unwrap_or("sk-");
    format!("{pre}{MARK}{}", random(32))
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A host a key may be tied to: a name or `*.name`, never `*` or a whole top-level domain.
pub fn valid_key_host(h: &str) -> bool {
    let (name, port) = split_pattern(h);
    if port == Some(0) || name.is_empty() || name == "*" {
        return false;
    }
    let bare = name.strip_prefix("*.").unwrap_or(name);
    if bare.contains('*') || !bare.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.') {
        return false;
    }
    // `*.com` would send a key to every .com host.
    !(name.starts_with("*.") && !bare.contains('.'))
}

pub fn env_name_for(key: &str) -> String {
    format!("{}_API_KEY", key.to_ascii_uppercase().replace('-', "_"))
}

// ---------- host rules ----------

fn split_pattern(p: &str) -> (&str, Option<u16>) {
    match p.rsplit_once(':') {
        Some((h, port)) if !h.contains(':') => match port.parse() {
            Ok(n) => (h, Some(n)),
            Err(_) => (p, None),
        },
        _ => (p, None),
    }
}

fn name_matches(pat: &str, host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let pat = pat.to_ascii_lowercase();
    if pat == "*" {
        return true;
    }
    match pat.strip_prefix("*.") {
        Some(suffix) => host.len() > suffix.len() + 1 && host.ends_with(suffix) && host.as_bytes()[host.len() - suffix.len() - 1] == b'.',
        None => host == pat,
    }
}

/// Allow-list match: a pattern without a port allows every port.
pub fn allow_matches(pat: &str, host: &str, port: u16) -> bool {
    let (name, p) = split_pattern(pat);
    p.is_none_or(|p| p == port) && name_matches(name, host)
}

/// Key-host match: a pattern without a port means 443 only. Keys only travel over HTTPS.
pub fn key_host_matches(pat: &str, host: &str, port: u16) -> bool {
    let (name, p) = split_pattern(pat);
    p.unwrap_or(443) == port && name_matches(name, host)
}

/// `@agents` and `@code` become their host lists.
pub fn expand(list: &[String]) -> Vec<String> {
    let mut out = vec![];
    for x in list {
        match x.as_str() {
            "@agents" => out.extend(AGENTS.iter().map(|s| s.to_string())),
            "@code" => out.extend(CODE.iter().map(|s| s.to_string())),
            _ => out.push(x.clone()),
        }
    }
    out
}

// ---------- masking real keys ----------

/// A real key and what replaces it: the same length, so byte counts never change.
#[derive(Clone)]
pub struct MaskKey {
    pub real: Vec<u8>,
    pub mask: Vec<u8>,
}

impl MaskKey {
    pub fn new(name: &str, real: &str) -> MaskKey {
        let n = real.len();
        let label = format!("[keyless:{name}]");
        let mut mask = if label.len() <= n { label.into_bytes() } else { vec![] };
        mask.resize(n, b'*');
        MaskKey { real: real.as_bytes().to_vec(), mask }
    }
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = from;
    while i + needle.len() <= hay.len() {
        match hay[i..hay.len() - needle.len() + 1].iter().position(|&b| b == first) {
            None => return None,
            Some(j) => {
                i += j;
                if &hay[i..i + needle.len()] == needle {
                    return Some(i);
                }
                i += 1;
            }
        }
    }
    None
}

/// Replaces every real key in `buf` in place. Returns how many were masked.
pub fn mask_in_place(buf: &mut [u8], keys: &[MaskKey]) -> usize {
    let mut n = 0;
    for k in keys {
        let mut at = 0;
        while let Some(i) = find(buf, &k.real, at) {
            buf[i..i + k.real.len()].copy_from_slice(&k.mask);
            at = i + k.real.len();
            n += 1;
        }
    }
    n
}

/// Masks a stream that arrives in pieces: a key split across two pieces is still caught,
/// because a tail that could be the start of a key waits for the next piece.
#[derive(Default)]
pub struct Masker {
    pub hold: Vec<u8>,
    pub masked: usize,
}

impl Masker {
    /// `min_hold`: shortest tail worth holding back (1 for HTTP bodies; more for terminals,
    /// where holding back a lone "s" would delay the screen).
    pub fn push(&mut self, data: &[u8], keys: &[MaskKey], min_hold: usize) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.hold);
        buf.extend_from_slice(data);
        if keys.is_empty() {
            return buf;
        }
        self.masked += mask_in_place(&mut buf, keys);
        let longest = keys.iter().map(|k| k.real.len()).max().unwrap_or(0);
        let mut keep = 0;
        for len in (min_hold.max(1)..longest.min(buf.len() + 1)).rev() {
            let tail = &buf[buf.len() - len..];
            if keys.iter().any(|k| k.real.len() > len && k.real.starts_with(tail)) {
                keep = len;
                break;
            }
        }
        self.hold = buf.split_off(buf.len() - keep);
        buf
    }

    pub fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.hold)
    }
}

/// Puts real keys in place of stand-ins in one header value or URL. Only keys tied to the
/// host the request goes to are swapped (`ok`); stand-ins of other keys stay as they are
/// and are reported in `kept`. Returns None when nothing changed.
pub fn swap(s: &str, keys: &[(KeyMeta, String)], ok: &[String], used: &mut Vec<String>, kept: &mut Vec<String>) -> Option<String> {
    if !s.contains(MARK) {
        return None;
    }
    let mut out = s.to_string();
    let mut changed = false;
    for (k, real) in keys {
        if !out.contains(&k.stand_in) {
            continue;
        }
        if ok.contains(&k.name) {
            out = out.replace(&k.stand_in, real);
            changed = true;
            if !used.contains(&k.name) {
                used.push(k.name.clone());
            }
        } else if !kept.contains(&k.name) {
            kept.push(k.name.clone());
        }
    }
    changed.then_some(out)
}

/// Same for `Authorization: Basic base64(user:password)` (git over HTTPS, some APIs).
pub fn swap_basic(v: &str, keys: &[(KeyMeta, String)], ok: &[String], used: &mut Vec<String>, kept: &mut Vec<String>) -> Option<String> {
    use base64::Engine;
    let b64 = v.strip_prefix("Basic ").or_else(|| v.strip_prefix("basic "))?.trim();
    let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let plain = String::from_utf8(raw).ok()?;
    let new = swap(&plain, keys, ok, used, kept)?;
    Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(new)))
}

/// Reads a key from the terminal without echo, or from stdin when it is not a terminal.
pub fn read_secret(prompt: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Read};
    let stdin = std::io::stdin();
    let s = if stdin.is_terminal() {
        eprint!("{prompt}");
        let fd = 0;
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        let saved = unsafe { libc::tcgetattr(fd, &mut t) } == 0;
        let old = t;
        if saved {
            t.c_lflag &= !libc::ECHO;
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) };
        }
        let mut line = String::new();
        let r = stdin.lock().read_line(&mut line);
        if saved {
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
        }
        eprintln!();
        r.context("reading the key")?;
        line
    } else {
        let mut s = String::new();
        stdin.lock().read_to_string(&mut s)?;
        s
    };
    let s = s.trim().to_string();
    if s.len() < 8 || s.chars().any(char::is_whitespace) || s.contains(MARK) {
        bail!("that doesn't look like an API key (at least 8 characters, no spaces, not a stand-in)");
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_patterns() {
        assert!(key_host_matches("api.openai.com", "API.openai.com", 443));
        assert!(!key_host_matches("api.openai.com", "api.openai.com", 8443));
        assert!(!key_host_matches("api.openai.com", "api.openai.com.evil.io", 443));
        assert!(key_host_matches("*.openai.azure.com", "me.openai.azure.com", 443));
        assert!(!key_host_matches("*.openai.azure.com", "openai.azure.com", 443));
        assert!(!key_host_matches("*.openai.azure.com", "evilopenai.azure.com", 443));
        assert!(key_host_matches("localhost:8443", "localhost", 8443));
        assert!(allow_matches("github.com", "github.com", 22));
        assert!(allow_matches("*", "anything.io", 80));
        assert!(!allow_matches("github.com:443", "github.com", 80));
        assert!(valid_key_host("api.openai.com") && valid_key_host("*.openai.azure.com"));
        assert!(!valid_key_host("*") && !valid_key_host("*.com") && !valid_key_host("a*b.com") && !valid_key_host(""));
        assert!(expand(&default_allow()).iter().any(|h| h == "*.anthropic.com"));
    }

    #[test]
    fn stand_ins_keep_the_prefix() {
        let s = stand_in_for("sk-proj-AbCdEf0123456789");
        assert!(s.starts_with("sk-proj-keyless-") && s.len() == "sk-proj-keyless-".len() + 32, "{s}");
        assert!(stand_in_for("sk-ant-api03-xyz").starts_with("sk-ant-api03-keyless-"));
        assert!(stand_in_for("ghp_xyz").starts_with("ghp_keyless-"));
        assert!(stand_in_for("weird").starts_with("sk-keyless-"));
        assert_ne!(stand_in_for("x"), stand_in_for("x"));
    }

    #[test]
    fn swaps_only_keys_tied_to_the_host() {
        let a = KeyMeta { name: "a".into(), hosts: vec!["a.io".into()], env: vec![], stand_in: "sk-keyless-AAA".into(), added_ms: 0 };
        let b = KeyMeta { name: "b".into(), hosts: vec!["b.io".into()], env: vec![], stand_in: "sk-keyless-BBB".into(), added_ms: 0 };
        let keys = vec![(a, "REAL-A".to_string()), (b, "REAL-B".to_string())];
        let (mut used, mut kept) = (vec![], vec![]);
        let out = swap("Bearer sk-keyless-AAA and sk-keyless-BBB", &keys, &["a".into()], &mut used, &mut kept);
        assert_eq!(out.as_deref(), Some("Bearer REAL-A and sk-keyless-BBB"));
        assert_eq!((used, kept), (vec!["a".to_string()], vec!["b".to_string()]));
        assert_eq!(swap("no stand-in here", &keys, &["a".into()], &mut vec![], &mut vec![]), None);
        use base64::Engine;
        let basic = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("x-access-token:sk-keyless-AAA"));
        let got = swap_basic(&basic, &keys, &["a".into()], &mut vec![], &mut vec![]).unwrap();
        let dec = base64::engine::general_purpose::STANDARD.decode(got.strip_prefix("Basic ").unwrap()).unwrap();
        assert_eq!(dec, b"x-access-token:REAL-A");
    }

    #[test]
    fn masker_catches_keys_split_across_pieces() {
        let keys = vec![MaskKey::new("openai", "sk-proj-REALREALREALREALREAL")];
        assert_eq!(keys[0].mask.len(), keys[0].real.len());
        assert!(keys[0].mask.starts_with(b"[keyless:openai]"));
        let text = b"before sk-proj-REALREALREALREALREAL middle sk-proj-REALREALREALREALREAL end".to_vec();
        for cut in 0..text.len() {
            for cut2 in cut..text.len() {
                let mut m = Masker::default();
                let mut out = m.push(&text[..cut], &keys, 1);
                out.extend(m.push(&text[cut..cut2], &keys, 1));
                out.extend(m.push(&text[cut2..], &keys, 1));
                out.extend(m.flush());
                assert_eq!(out.len(), text.len());
                assert!(find(&out, b"REAL", 0).is_none(), "cut {cut} {cut2}: {}", String::from_utf8_lossy(&out));
                assert_eq!(m.masked, 2);
            }
        }
        // Plain text passes through untouched, and a terminal never waits on a short tail.
        let mut m = Masker::default();
        assert_eq!(m.push(b"ls -la; echo s", &keys, 4), b"ls -la; echo s");
        assert_eq!(m.push(b"tail sk-p", &keys, 4), b"tail ");
        assert_eq!(m.flush(), b"sk-p");
    }
}
