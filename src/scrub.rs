//! Secrets are masked before pane output reaches the 30-day history (M6). The live screen
//! and the crash journal (encrypted, about a minute long) keep them; the archive, its text
//! index and `keeptty search` don't.
//!
//! What counts as a secret: well-known API key and token formats (Anthropic, OpenAI, GitHub,
//! GitLab, Slack, AWS access keys, Google API keys, Stripe, Hugging Face, npm), JSON Web
//! Tokens, and the body of PEM private keys. Each is overwritten in place with
//! `[secret]***…` of the same length, so record lengths and byte offsets never change.
//! Keys saved in Keyless are masked earlier, as they're printed.

/// (prefix, minimum characters after it, allowed characters after it)
const TOKENS: &[(&str, usize, Chars)] = &[
    ("sk-ant-", 32, Chars::Token),
    ("sk-proj-", 32, Chars::Token),
    ("sk-svcacct-", 32, Chars::Token),
    ("sk-", 40, Chars::Token),
    ("ghp_", 30, Chars::Alnum),
    ("gho_", 30, Chars::Alnum),
    ("ghu_", 30, Chars::Alnum),
    ("ghs_", 30, Chars::Alnum),
    ("ghr_", 30, Chars::Alnum),
    ("github_pat_", 40, Chars::Token),
    ("glpat-", 20, Chars::Token),
    ("xoxb-", 20, Chars::Token),
    ("xoxp-", 20, Chars::Token),
    ("xoxa-", 20, Chars::Token),
    ("xoxs-", 20, Chars::Token),
    ("AKIA", 16, Chars::Upper),
    ("ASIA", 16, Chars::Upper),
    ("AIza", 35, Chars::Token),
    ("sk_live_", 20, Chars::Alnum),
    ("rk_live_", 20, Chars::Alnum),
    ("hf_", 30, Chars::Alnum),
    ("npm_", 36, Chars::Alnum),
];

#[derive(Clone, Copy)]
enum Chars {
    Token,
    Alnum,
    Upper,
}

fn ok(c: u8, k: Chars) -> bool {
    match k {
        Chars::Token => c.is_ascii_alphanumeric() || c == b'-' || c == b'_',
        Chars::Alnum => c.is_ascii_alphanumeric(),
        Chars::Upper => c.is_ascii_uppercase() || c.is_ascii_digit(),
    }
}

fn mask(buf: &mut [u8]) {
    let label = b"[secret]";
    for (i, b) in buf.iter_mut().enumerate() {
        *b = if i < label.len() { label[i] } else { b'*' };
    }
}

/// Masks secrets in `buf` in place; returns how many were masked. Stand-ins
/// (`sk-...-keyless-...`) are not secrets and are left alone.
pub fn scrub(buf: &mut [u8]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < buf.len() {
        let c = buf[i];
        // A token must start at a word boundary.
        let boundary = i == 0 || !ok(buf[i - 1], Chars::Token);
        if boundary && matches!(c, b's' | b'g' | b'x' | b'A' | b'r' | b'h' | b'n') {
            if let Some(len) = token_at(&buf[i..]) {
                mask(&mut buf[i..i + len]);
                n += 1;
                i += len;
                continue;
            }
        }
        if boundary && c == b'e' && buf[i..].starts_with(b"eyJ") {
            if let Some(len) = jwt_at(&buf[i..]) {
                mask(&mut buf[i..i + len]);
                n += 1;
                i += len;
                continue;
            }
        }
        if c == b'-' && buf[i..].starts_with(b"-----BEGIN ") {
            if let Some((start, end)) = pem_body(&buf[i..]) {
                mask(&mut buf[i + start..i + end]);
                n += 1;
                i += end;
                continue;
            }
        }
        i += 1;
    }
    n
}

fn token_at(b: &[u8]) -> Option<usize> {
    for &(prefix, min, kind) in TOKENS {
        if !b.starts_with(prefix.as_bytes()) {
            continue;
        }
        let rest = &b[prefix.len()..];
        let len = rest.iter().take_while(|&&c| ok(c, kind)).count();
        if len < min {
            continue;
        }
        let body = &rest[..len];
        if body.windows(8).any(|w| w == b"keyless-") {
            return None;
        }
        // A real key mixes letters and digits; "sk-" followed by a long-word isn't one.
        let digits = body.iter().filter(|c| c.is_ascii_digit()).count();
        let letters = body.iter().filter(|c| c.is_ascii_alphabetic()).count();
        if digits == 0 || letters == 0 {
            continue;
        }
        return Some(prefix.len() + len);
    }
    None
}

fn jwt_at(b: &[u8]) -> Option<usize> {
    let b64 = |c: &u8| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_';
    let mut i = 0;
    for part in 0..3 {
        let len = b[i..].iter().take_while(|c| b64(c)).count();
        if len < 10 {
            return None;
        }
        i += len;
        if part < 2 {
            if b.get(i) != Some(&b'.') {
                return None;
            }
            i += 1;
        }
    }
    Some(i)
}

/// The body between `-----BEGIN ... PRIVATE KEY-----` and `-----END`, if this is one.
fn pem_body(b: &[u8]) -> Option<(usize, usize)> {
    let head_end = b.get(11..b.len().min(120))?.windows(5).position(|w| w == b"-----")? + 11;
    let head = &b[11..head_end];
    if !head.ends_with(b"PRIVATE KEY") {
        return None;
    }
    let start = head_end + 5;
    let end_rel = b[start..].windows(8).position(|w| w == b"-----END").unwrap_or(b.len() - start);
    (end_rel > 0).then_some((start, start + end_rel))
}

/// Masks secrets in the output records of a journal generation (plain records). Output is
/// joined first, so a token split across two chunks is still caught.
pub fn scrub_records(data: &mut [u8]) -> usize {
    let mut spans = Vec::new();
    let mut joined = Vec::new();
    let mut i = 0;
    while i + 13 <= data.len() {
        let kind = data[i];
        let len = u32::from_be_bytes([data[i + 9], data[i + 10], data[i + 11], data[i + 12]]) as usize;
        let start = i + 13;
        if start + len > data.len() {
            break;
        }
        if kind == crate::persist::REC_OUTPUT {
            spans.push((start, len));
            joined.extend_from_slice(&data[start..start + len]);
        }
        i = start + len;
    }
    let n = scrub(&mut joined);
    if n > 0 {
        let mut at = 0;
        for (start, len) in spans {
            data[start..start + len].copy_from_slice(&joined[at..at + len]);
            at += len;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_known_formats_only() {
        // FAKE tokens, assembled at run time so secret scanners don't flag this file.
        let mut s = format!(
            "key={}{} export GH={}{} aws {}{} ok",
            "sk-ant-", "api03-AbC123dEf456GhI789jKl012MnO345pQr678sTu", "ghp", "_1234567890abcdefghijABCDEFGHIJ0123", "AKIA", "IOSFODNN7EXAMPLE"
        )
        .into_bytes();
        let n = scrub(&mut s);
        let t = String::from_utf8(s).unwrap();
        assert_eq!(n, 3, "{t}");
        assert!(!t.contains("AbC123") && !t.contains("ghp_1234") && !t.contains("AKIAIOSF"), "{t}");
        assert!(t.contains("[secret]") && t.starts_with("key=") && t.ends_with(" ok"));
        let mut keep = b"sk-learn is a library; sk-proj-keyless-AbC123dEf456GhI789jKl012MnO345pQ; task-abcdefghijklmnopqrstuvwxyzabcdefghijklmnop".to_vec();
        let before = keep.clone();
        assert_eq!(scrub(&mut keep), 0);
        assert_eq!(keep, before, "words and stand-ins are kept");
        let mut jwt = b"Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U done".to_vec();
        assert_eq!(scrub(&mut jwt), 1);
        assert!(String::from_utf8_lossy(&jwt).ends_with(" done"));
        let mut pem = format!("-----BEGIN OPENSSH {k}-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH {k}-----", k = "PRIVATE KEY").into_bytes();
        assert_eq!(scrub(&mut pem), 1);
        assert!(!String::from_utf8_lossy(&pem).contains("b3Blbn"));
    }

    #[test]
    fn split_across_records() {
        let tok = format!("{}{}", "ghp", "_1234567890abcdefghijABCDEFGHIJ0123");
        let tok = tok.as_bytes();
        let mut d = crate::persist::record(1, 1, &tok[..10]);
        d.extend(crate::persist::record(2, 2, b"\0\x50\0\x18"));
        d.extend(crate::persist::record(1, 3, &tok[10..]));
        let len = d.len();
        assert_eq!(scrub_records(&mut d), 1);
        assert_eq!(d.len(), len);
        assert!(!d.windows(8).any(|w| w == b"34567890"));
    }
}
