//! Wire format between the `keeptty` client and the daemon: a Unix socket carrying frames of
//! `[kind: u8][len: u32 big-endian][payload]`.
//!
//! - kind 1: a JSON control message (`{"op": "attach" | "cmd" | "hook" | "resize" | ...}`)
//! - kind 2: raw keyboard/mouse input, client to daemon
//! - kind 3: raw terminal output, daemon to client
//!
//! The first JSON message carries `version`, so an old client and a new daemon can refuse
//! each other cleanly instead of garbling the screen.

use std::io::{self, Read, Write};

pub const VERSION: u64 = 1;
pub const JSON: u8 = 1;
pub const INPUT: u8 = 2;
pub const OUTPUT: u8 = 3;
const MAX_FRAME: usize = 64 << 20;

pub fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(data.len() + 5);
    v.push(kind);
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(data);
    v
}

pub fn json(v: &serde_json::Value) -> Vec<u8> {
    frame(JSON, v.to_string().as_bytes())
}

pub fn write_frame<W: Write>(w: &mut W, kind: u8, data: &[u8]) -> io::Result<()> {
    w.write_all(&frame(kind, data))?;
    w.flush()
}

/// Reads one frame. `Ok(None)` means the other side closed the socket cleanly.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut hdr = [0u8; 5];
    let mut got = 0;
    while got < 5 {
        let n = r.read(&mut hdr[got..])?;
        if n == 0 {
            return if got == 0 { Ok(None) } else { Err(io::ErrorKind::UnexpectedEof.into()) };
        }
        got += n;
    }
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut data = vec![0u8; len];
    r.read_exact(&mut data)?;
    Ok(Some((hdr[0], data)))
}
