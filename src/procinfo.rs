//! What's running in each pane: the foreground process group of the pty, process command
//! lines (one `ps` call for all panes) and working folders (`proc_pidinfo` on macOS,
//! `/proc/<pid>/cwd` on Linux; no `lsof`).

use std::collections::HashMap;
use std::process::Command;

pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub args: String,
}

pub fn snapshot() -> HashMap<u32, Proc> {
    let mut map = HashMap::new();
    let Ok(out) = Command::new("ps").args([if cfg!(target_os = "macos") { "-axww" } else { "-eww" }, "-o", "pid=,ppid=,pgid=,args="]).output() else {
        return map;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(pid), Some(ppid), Some(pgid)) = (it.next(), it.next(), it.next()) else { continue };
        let (Ok(pid), Ok(ppid), Ok(pgid)) = (pid.parse(), ppid.parse(), pgid.parse()) else { continue };
        let args = it.collect::<Vec<_>>().join(" ");
        map.insert(pid, Proc { pid, ppid, pgid, args });
    }
    map
}

/// One process: its parent, when it started (to tell it from a later one with the same number)
/// and its name. Without `ps`, so it takes no time.
pub struct One {
    pub ppid: u32,
    pub start: u64,
    pub name: String,
}

#[cfg(target_os = "macos")]
pub fn one(pid: u32) -> Option<One> {
    let mut i: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let r = unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0, &mut i as *mut _ as *mut libc::c_void, size) };
    if r != size {
        return None;
    }
    let name: Vec<u8> = i.pbi_comm.iter().map(|&c| c as u8).take_while(|&b| b != 0).collect();
    Some(One { ppid: i.pbi_ppid, start: i.pbi_start_tvsec * 1_000_000 + i.pbi_start_tvusec, name: String::from_utf8_lossy(&name).into_owned() })
}

#[cfg(not(target_os = "macos"))]
pub fn one(pid: u32) -> Option<One> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // "pid (name) state ppid ..."; the name may hold anything, a bracket too.
    let (a, b) = (s.find('(')?, s.rfind(')')?);
    let f: Vec<&str> = s[b + 1..].split_whitespace().collect();
    Some(One { ppid: f.get(1)?.parse().ok()?, start: f.get(19)?.parse().ok()?, name: s[a + 1..b].to_string() })
}

/// The foreground process group of a pty (the shell's own group when nothing else runs).
pub fn fg_pgrp(master_fd: i32) -> Option<u32> {
    let g = unsafe { libc::tcgetpgrp(master_fd) };
    (g > 0).then_some(g as u32)
}

#[cfg(not(target_os = "macos"))]
pub fn cwd_of(pid: u32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok().map(|p| p.to_string_lossy().into_owned())
}

#[cfg(target_os = "macos")]
pub fn cwd_of(pid: u32) -> Option<String> {
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
    let r = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        )
    };
    if r != size {
        return None;
    }
    let raw = &info.pvi_cdir.vip_path;
    let bytes: Vec<u8> = raw.iter().flat_map(|chunk| chunk.iter()).map(|&c| c as u8).take_while(|&b| b != 0).collect();
    (!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// Every process below `pid` (children, grandchildren, ...).
pub fn descendants<'a>(snap: &'a HashMap<u32, Proc>, pid: u32) -> Vec<&'a Proc> {
    let mut out = Vec::new();
    let mut stack = vec![pid];
    while let Some(p) = stack.pop() {
        for pr in snap.values() {
            if pr.ppid == p && pr.pid != pid {
                out.push(pr);
                stack.push(pr.pid);
            }
        }
        if out.len() > 500 {
            break;
        }
    }
    out
}

pub fn program_name(args: &str) -> String {
    let first = args.split_whitespace().next().unwrap_or("");
    let b = first.rsplit('/').next().unwrap_or(first);
    b.trim_start_matches('-').to_string()
}
