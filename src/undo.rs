//! Undo for agents: a copy of the project's files before and after every agent turn, so a
//! turn can be reviewed and put back, whatever changed the files (an edit tool, `rm`, `mv`,
//! a script). It watches the folder, not the agent, so it works the same for every agent.
//!
//! - The store is `undo/<project>/` in keeptty's folder: encrypted (see `crypt.rs`),
//!   content-addressed (a file that didn't change is stored once), never inside the project.
//!   The project's own `.git` is never read for files or written to.
//! - A snapshot is a tree of folders, like git's: `Ent` rows, each pointing at a saved file or
//!   another tree. Object names are salted hashes, so they don't reveal what a file holds.
//! - Git-ignored files (`.env.local`) are saved too. Folders a tool can rebuild
//!   (`node_modules`, `target`, caches) and very big files are not; both are reported.
//! - Undo never deletes or overwrites a file unless its present content is saved, skips files
//!   that changed again after the turn, and is itself a step that `redo` puts back.
//!
//! Every operation takes the project's lock, so the daemon and `keeptty undo` can't collide.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::crypt;
use crate::persist::now_ms;

pub type Hash = [u8; 32];

const FILE: u8 = 1;
const LINK: u8 = 2;
const DIR: u8 = 3;
/// Too big to save (or unreadable): only its size and time are known.
const BIG: u8 = 4;
/// A folder that isn't saved (`node_modules`, `.git`, caches).
const SKIP: u8 = 5;

/// Files over this are never saved.
const FILE_CAP: u64 = 20 << 20;
/// More files than this and undo is off for the folder.
const MAX_FILES: usize = 300_000;
const TMP: &str = ".keeptty-undo-";
/// What changed over a longer time than this without a step isn't recorded as one.
const GAP_MS: u64 = 7 * 86_400_000;

/// Folders that a command can rebuild, and version control's own files.
const SKIP_DIRS: [&str; 27] = [
    ".git", ".hg", ".svn", ".jj", "node_modules", "bower_components", ".next", ".nuxt", ".svelte-kit", ".turbo", ".parcel-cache",
    ".cache", ".venv", "venv", "__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".tox", ".gradle", ".terraform",
    ".expo", ".direnv", "Pods", "DerivedData", ".dart_tool", ".angular",
];

/// Of those, the ones worth telling you about when they disappear.
const MISSED: [&[u8]; 10] = [b".git", b".hg", b".svn", b".jj", b"node_modules", b"bower_components", b".venv", b"venv", b"Pods", b".direnv"];

/// One row of a folder: a file, link or folder and where its content is.
#[derive(Clone, Debug, PartialEq)]
pub struct Ent {
    pub name: Vec<u8>,
    pub kind: u8,
    pub mode: u16,
    pub size: u64,
    pub hash: Hash,
}

/// One path that differs between two snapshots.
#[derive(Clone, Debug)]
pub struct Change {
    pub path: Vec<u8>,
    pub before: Option<Ent>,
    pub after: Option<Ent>,
}

/// What keeptty knows about a project's store.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Meta {
    pub root: String,
    salt: String,
    next: u64,
    /// Bytes of saved objects.
    pub size: u64,
    pub last_ms: u64,
    /// Files bigger than this aren't saved in this project.
    pub limit: u64,
    pub files: u64,
    pub left_out: u64,
    swept_ms: u64,
    /// The project as the last step left it, and when. What differs from it later, while no
    /// agent is in a turn, changed in between.
    seen: String,
    seen_ms: u64,
    /// Commands agents left running in the background.
    running: Vec<Running>,
}

/// A command an agent started in the background: it may change files after the turn.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
struct Running {
    ms: u64,
    agent: String,
    pane: u32,
    session: Option<String>,
    cmd: String,
}

/// The kind of a step that holds what changed while no agent was in a turn: your own edits,
/// or a command an agent left running. Undo never picks one by itself.
pub const BETWEEN: &str = "between";

/// One step: an agent's turn (`turn`), a point you saved (`save`), an `undo` or a `redo`, or
/// what changed between turns (`BETWEEN`).
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Turn {
    pub n: u64,
    pub kind: String,
    pub uid: String,
    pub pane: u32,
    pub agent: String,
    pub session: Option<String>,
    pub prompt: String,
    pub start: u64,
    /// `None` while the turn is running (or if keeptty died during it).
    pub end: Option<u64>,
    before: String,
    after: Option<String>,
    head: Option<String>,
    head_after: Option<String>,
    /// Files the agent's own edit tools wrote (absolute paths).
    pub touched: Vec<String>,
    /// How long the "before" copy took, when the agent may have started meanwhile.
    pub late_ms: u64,
    /// The steps an undo or redo reversed.
    pub of: Vec<u64>,
    /// Lines added and removed, per file.
    pub stats: BTreeMap<String, (u32, u32)>,
    /// Nobody said when it ended (the agent was killed): it took in what came right after.
    pub cut: bool,
}

/// Which agent: its pane, or the start of its conversation's id when it isn't in one of
/// keeptty's (Claude Code with keeptty's add-on, see `undo_hook.rs`).
pub fn tag(pane: u32, session: Option<&str>) -> String {
    match session {
        _ if pane > 0 => format!("%{pane}"),
        Some(s) => s.chars().take(4).collect(),
        None => "?".into(),
    }
}

impl Turn {
    /// "in %3", or "(1f2e)" outside keeptty.
    fn place(&self) -> String {
        let t = tag(self.pane, self.session.as_deref());
        if self.pane > 0 { format!("in {t}") } else { format!("({t})") }
    }

    /// "%3", or "claude 1f2e".
    fn other(&self) -> String {
        let t = tag(self.pane, self.session.as_deref());
        if self.pane > 0 { t } else { format!("{} {t}", self.agent) }
    }
}

/// What an undo or redo did, for agents that worked on these files before (`news`).
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct News {
    pub ms: u64,
    pub kind: String,
    pub prompt: String,
    pub back: Vec<String>,
    pub gone: Vec<String>,
}

/// Who asked for a new turn.
#[derive(Clone, Debug, Default)]
pub struct Who {
    pub uid: String,
    pub pane: u32,
    pub agent: String,
    pub session: Option<String>,
    pub prompt: String,
    /// A new request from you. Otherwise the agent just went on working, and its last turn
    /// is continued when nothing else changed in between.
    pub fresh: bool,
    /// keeptty guesses this agent's turns from its output, so "finished" may only have been
    /// a quiet moment in a slow command.
    pub guess: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The file is still as the turn left it: undo can put it back.
    Ready,
    /// It's already as it was before the turn.
    Undone,
    /// It changed again after the turn, so undoing would lose that.
    Later,
    /// No copy of it was saved.
    Unsaved,
}

/// One file of a turn, ready to show.
#[derive(Clone, Debug, Serialize)]
pub struct FileView {
    pub path: String,
    #[serde(skip)]
    pub raw: Vec<u8>,
    /// `A`dded, `D`eleted, `M`odified, or `P`ermissions only.
    pub change: char,
    pub status: Status,
    /// Selected when you don't choose files yourself.
    pub pick: bool,
    pub note: String,
    pub lines: Option<(u32, u32)>,
    #[serde(skip)]
    want: Option<Ent>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TurnView {
    pub n: u64,
    pub kind: String,
    pub pane: u32,
    pub agent: String,
    pub session: Option<String>,
    pub prompt: String,
    pub start: u64,
    pub end: Option<u64>,
    pub of: Vec<u64>,
    pub files: Vec<FileView>,
    /// Things to know before undoing it.
    pub notes: Vec<String>,
}

impl TurnView {
    /// "undone", "part undone" or "".
    pub fn state(&self) -> &'static str {
        let undone = self.files.iter().filter(|f| f.status == Status::Undone).count();
        match undone {
            0 => "",
            n if n == self.files.iter().filter(|f| f.status != Status::Unsaved).count() => "undone",
            _ => "part undone",
        }
    }

    pub fn lines(&self) -> (u32, u32) {
        self.files.iter().filter_map(|f| f.lines).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    }

    /// "4 files", "4 files, 2 deleted".
    pub fn summary(&self) -> String {
        let n = self.files.len();
        let gone = self.files.iter().filter(|f| f.change == 'D').count();
        let mut s = format!("{n} file{}", if n == 1 { "" } else { "s" });
        if gone > 0 {
            s.push_str(&format!(", {gone} deleted"));
        }
        s
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct View {
    pub root: String,
    pub turns: Vec<TurnView>,
    pub files: u64,
    pub left_out: u64,
    pub limit: u64,
    pub size: u64,
}

/// What an undo or redo did.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    /// The new step's number (0: nothing was changed).
    pub n: u64,
    pub of: Vec<u64>,
    pub put_back: Vec<String>,
    pub removed: Vec<String>,
    /// Path and reason, for files undo chose not to touch.
    pub left: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
}

/// Which files to undo.
#[derive(Clone, Debug, Default)]
pub struct Pick {
    /// `None`: the ones that are safe to put back.
    pub paths: Option<HashSet<Vec<u8>>>,
    /// Include files that changed again later, and other agents' files.
    pub all: bool,
}

#[derive(Clone)]
struct Cached {
    kind: u8,
    mode: u16,
    size: u64,
    mtime: i64,
    ctime: i64,
    ino: u64,
    hash: Hash,
}

struct Leaf {
    path: Vec<u8>,
    c: Cached,
    /// Its content is saved under `c.hash`.
    known: bool,
    /// Its size and times can be trusted to notice the next change.
    cache: bool,
    gone: bool,
}

#[derive(Default)]
struct Node {
    name: Vec<u8>,
    dirs: Vec<Node>,
    leaves: Vec<usize>,
    skips: Vec<Vec<u8>>,
}

struct Walk<'a> {
    dev: u64,
    git: bool,
    own: PathBuf,
    skip: &'a [String],
    index: &'a HashMap<Vec<u8>, Cached>,
    leaves: Vec<Leaf>,
    over: bool,
}

pub struct Store {
    dir: PathBuf,
    pub root: PathBuf,
    pub meta: Meta,
    salt: Vec<u8>,
    index: HashMap<Vec<u8>, Cached>,
    /// The tree the index describes.
    last: Option<Hash>,
    trees: HashMap<Hash, Arc<Vec<Ent>>>,
    _lock: File,
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Hash> {
    let v: Option<Vec<u8>> = (s.len() == 64).then(|| (0..64).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect())?;
    v?.try_into().ok()
}

fn sha(parts: &[&[u8]]) -> Hash {
    let mut c = ring::digest::Context::new(&ring::digest::SHA256);
    for p in parts {
        c.update(p);
    }
    c.finish().as_ref().try_into().unwrap()
}

fn show(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

fn join(pre: &[u8], name: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(pre.len() + name.len() + 1);
    v.extend_from_slice(pre);
    if !pre.is_empty() {
        v.push(b'/');
    }
    v.extend_from_slice(name);
    v
}

fn parent(p: &[u8]) -> &[u8] {
    p.iter().rposition(|&b| b == b'/').map_or(&[], |i| &p[..i])
}

fn same(a: &Option<Ent>, b: &Option<Ent>) -> bool {
    match (a, b) {
        (None, None) => true,
        // A file that went over the size limit between two copies: its size is all we have.
        (Some(a), Some(b)) if (a.kind == BIG) != (b.kind == BIG) => a.kind.max(b.kind) == BIG && a.kind.min(b.kind) == FILE && a.size == b.size,
        (Some(a), Some(b)) => a.kind == b.kind && a.hash == b.hash && a.mode == b.mode,
        _ => false,
    }
}

fn saved(e: &Option<Ent>) -> bool {
    !e.as_ref().is_some_and(|e| matches!(e.kind, BIG | SKIP))
}

/// Databases and logs are usually open in a running program, so an edit to one is only
/// undone when you ask for it.
fn in_use(path: &[u8]) -> bool {
    let p = show(path).to_lowercase();
    [".db", ".sqlite", ".sqlite3", "-wal", "-shm", "-journal", ".log"].iter().any(|x| p.ends_with(x))
}

// ---------- which folder ----------

/// The project an agent works in: the git repository around `cwd`, else `cwd` itself. An
/// error (in words) for folders that are too broad to copy, such as your home folder.
pub fn root_of(cwd: &Path) -> Result<PathBuf, String> {
    let home = fs::canonicalize(crate::shell::home()).unwrap_or_default();
    // A project that was deleted still has its copies: use the path as given.
    let cwd = fs::canonicalize(cwd).or_else(|e| if cwd.is_absolute() && e.kind() == io::ErrorKind::NotFound { Ok(cwd.to_path_buf()) } else { Err(e) });
    let cwd = cwd.map_err(|e| e.to_string())?;
    let mut root = cwd.clone();
    for d in cwd.ancestors() {
        if too_wide(d, &home, true) {
            break;
        }
        if d.join(".git").exists() {
            root = d.to_path_buf();
            break;
        }
    }
    if too_wide(&root, &home, root.join(".git").exists()) {
        return Err(format!("undo doesn't cover {} (too broad to copy); start the agent in a project folder", crate::server::tilde(&root.to_string_lossy())));
    }
    if root.to_str().is_none() {
        return Err("undo needs a folder name in UTF-8".into());
    }
    Ok(root)
}

fn too_wide(d: &Path, home: &Path, git: bool) -> bool {
    const SYSTEM: [&str; 6] = ["/private/tmp", "/private/var", "/private/etc", "/usr/local", "/opt/homebrew", "/var/tmp"];
    const PERSONAL: [&str; 7] = ["Desktop", "Documents", "Downloads", "Library", "Movies", "Music", "Pictures"];
    (!home.as_os_str().is_empty() && home.starts_with(d))
        || d.components().count() <= 2
        || SYSTEM.iter().any(|s| d == Path::new(s))
        || (!git && d.parent() == Some(home) && d.file_name().and_then(OsStr::to_str).is_some_and(|n| PERSONAL.contains(&n)))
}

fn project_dir(home: &Path, root: &Path) -> PathBuf {
    home.join("undo").join(&hex(&sha(&[root.as_os_str().as_bytes()]))[..20])
}

/// Is there anything saved for this project?
pub fn exists(home: &Path, root: &Path) -> bool {
    project_dir(home, root).join("project").exists()
}

fn mkdir(p: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(p)
}

fn lock(dir: &Path) -> io::Result<File> {
    let f = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(dir.join("lock"))?;
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(f);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn save_sealed(path: &Path, plain: &[u8]) -> io::Result<()> {
    crypt::write_atomic(path, plain)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

impl Store {
    /// Opens (or creates) the project's store and waits for its lock.
    pub fn open(home: &Path, root: &Path) -> Result<Store> {
        if !crypt::usable() {
            bail!("undo is off: the encryption key can't be read, and copies of your files are never written unencrypted by accident");
        }
        let dir = project_dir(home, root);
        mkdir(&dir.join("objects"))?;
        mkdir(&dir.join("turns"))?;
        let lock = lock(&dir)?;
        let meta: Option<Meta> = crypt::read(&dir.join("project")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let meta = match meta {
            Some(m) => m,
            None => {
                let mut salt = [0u8; 32];
                getrandom::getrandom(&mut salt).map_err(|e| anyhow!("random: {e}"))?;
                // After steps that are there already, should this file alone be lost.
                let last = fs::read_dir(dir.join("turns"))?.flatten().filter_map(|e| e.file_name().to_str()?.parse::<u64>().ok()).max();
                Meta { root: root.to_string_lossy().into(), salt: hex(&salt), next: last.unwrap_or(0) + 1, limit: FILE_CAP, swept_ms: now_ms(), ..Default::default() }
            }
        };
        let mut s = Store {
            salt: meta.salt.as_bytes().to_vec(),
            dir,
            root: root.to_path_buf(),
            meta,
            index: HashMap::new(),
            last: None,
            trees: HashMap::new(),
            _lock: lock,
        };
        s.read_index();
        Ok(s)
    }

    fn save_meta(&mut self) -> Result<()> {
        self.meta.last_ms = now_ms();
        save_sealed(&self.dir.join("project"), &serde_json::to_vec(&self.meta)?)?;
        Ok(())
    }

    // ---------- objects ----------

    fn object(&self, h: &Hash) -> PathBuf {
        let x = hex(h);
        self.dir.join("objects").join(&x[..2]).join(&x[2..])
    }

    /// Saves content under its hash; returns the bytes written (0: it was there already).
    fn put(&self, h: &Hash, data: &[u8], sync: bool) -> io::Result<u64> {
        let path = self.object(h);
        if fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
            return Ok(0);
        }
        let sealed = crypt::seal(&zstd::encode_all(data, 1)?);
        let dir = path.parent().unwrap();
        mkdir(dir)?;
        static N: AtomicUsize = AtomicUsize::new(0);
        let tmp = dir.join(format!("tmp-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        let r = f.write_all(&sealed).and_then(|_| {
            if sync {
                unsafe { libc::fsync(f.as_raw_fd()) };
            }
            fs::rename(&tmp, &path)
        });
        if r.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        r.map(|_| sealed.len() as u64)
    }

    /// A saved object, checked against its hash.
    fn get(&self, h: &Hash) -> Result<Vec<u8>> {
        let sealed = fs::read(self.object(h)).context("the saved copy is missing")?;
        let z = crypt::open(sealed).ok_or_else(|| anyhow!("the saved copy can't be decrypted"))?;
        let data = zstd::decode_all(&z[..]).context("the saved copy is damaged")?;
        if sha(&[&self.salt, &data]) != *h {
            bail!("the saved copy is damaged");
        }
        Ok(data)
    }

    fn put_tree(&mut self, ents: Vec<Ent>, sync: bool) -> io::Result<Hash> {
        let mut b = Vec::with_capacity(ents.len() * 64);
        for e in &ents {
            b.push(e.kind);
            b.extend_from_slice(&e.mode.to_be_bytes());
            b.extend_from_slice(&e.size.to_be_bytes());
            b.extend_from_slice(&e.hash);
            b.extend_from_slice(&(e.name.len() as u16).to_be_bytes());
            b.extend_from_slice(&e.name);
        }
        let h = sha(&[&self.salt, &b]);
        if !self.trees.contains_key(&h) {
            self.meta.size += self.put(&h, &b, sync)?;
            self.trees.insert(h, Arc::new(ents));
        }
        Ok(h)
    }

    fn tree(&mut self, h: &Hash) -> Result<Arc<Vec<Ent>>> {
        if let Some(t) = self.trees.get(h) {
            return Ok(t.clone());
        }
        let b = self.get(h)?;
        let mut out = Vec::new();
        let mut i = 0;
        while i + 45 <= b.len() {
            let n = u16::from_be_bytes([b[i + 43], b[i + 44]]) as usize;
            let name = b.get(i + 45..i + 45 + n).ok_or_else(|| anyhow!("a saved folder is damaged"))?.to_vec();
            out.push(Ent {
                kind: b[i],
                mode: u16::from_be_bytes([b[i + 1], b[i + 2]]),
                size: u64::from_be_bytes(b[i + 3..i + 11].try_into().unwrap()),
                hash: b[i + 11..i + 43].try_into().unwrap(),
                name,
            });
            i += 45 + n;
        }
        let t = Arc::new(out);
        self.trees.insert(*h, t.clone());
        Ok(t)
    }

    // ---------- the index: what every file looked like at the last copy ----------

    fn read_index(&mut self) {
        let Ok(z) = crypt::read(&self.dir.join("index")) else { return };
        let Ok(b) = zstd::decode_all(&z[..]) else { return };
        if b.len() < 32 {
            return;
        }
        let mut m = HashMap::new();
        let mut i = 32;
        while i + 69 <= b.len() {
            let i64_at = |o: usize| i64::from_be_bytes(b[i + o..i + o + 8].try_into().unwrap());
            let n = u16::from_be_bytes([b[i + 67], b[i + 68]]) as usize;
            let Some(path) = b.get(i + 69..i + 69 + n) else { return };
            let c = Cached {
                kind: b[i],
                mode: u16::from_be_bytes([b[i + 1], b[i + 2]]),
                size: i64_at(3) as u64,
                mtime: i64_at(11),
                ctime: i64_at(19),
                ino: i64_at(27) as u64,
                hash: b[i + 35..i + 67].try_into().unwrap(),
            };
            m.insert(path.to_vec(), c);
            i += 69 + n;
        }
        self.index = m;
        self.last = b[..32].try_into().ok();
    }

    fn write_index(&self) -> Result<()> {
        let Some(last) = self.last else { return Ok(()) };
        let mut b = last.to_vec();
        for (p, c) in &self.index {
            b.push(c.kind);
            b.extend_from_slice(&c.mode.to_be_bytes());
            b.extend_from_slice(&c.size.to_be_bytes());
            b.extend_from_slice(&c.mtime.to_be_bytes());
            b.extend_from_slice(&c.ctime.to_be_bytes());
            b.extend_from_slice(&c.ino.to_be_bytes());
            b.extend_from_slice(&c.hash);
            b.extend_from_slice(&(p.len() as u16).to_be_bytes());
            b.extend_from_slice(p);
        }
        save_sealed(&self.dir.join("index"), &zstd::encode_all(&b[..], 1)?)?;
        Ok(())
    }

    // ---------- taking a copy ----------

    /// Copies whatever changed since the last time and returns the project's tree.
    pub fn scan(&mut self) -> Result<Hash> {
        let cfg = crate::config::get();
        let dev = fs::metadata(&self.root).map(|m| m.dev()).unwrap_or(0);
        let own = self.dir.parent().and_then(Path::parent).and_then(|p| fs::canonicalize(p).ok()).unwrap_or_default();
        let mut w = Walk { dev, git: self.root.join(".git").exists(), own, skip: &cfg.undo.skip, index: &self.index, leaves: Vec::new(), over: false };
        // A project folder that is gone counts as empty, so deleting all of it can be undone.
        let node = match walk(&mut w, &self.root, b"", b"") {
            Walked::Dir(n) => n,
            _ if self.root.exists() => bail!("{} can't be read", self.root.display()),
            _ => Node::default(),
        };
        if w.over {
            // Name the folder to blame, so it can go into undo.skip.
            let mut per: HashMap<&[u8], usize> = HashMap::new();
            for l in &w.leaves {
                *per.entry(l.path.split(|&b| b == b'/').next().unwrap_or(&[])).or_default() += 1;
            }
            let most = per.into_iter().max_by_key(|x| x.1).map(|x| show(x.0)).unwrap_or_default();
            bail!("undo is off here: more than {MAX_FILES} files, most of them in {most} (if you don't need that folder copied, add it to undo.skip in your settings)");
        }
        let mut leaves = w.leaves;

        // Leave out the biggest files first when the project is over its budget.
        let budget = (cfg.undo.max_mb << 20) / 2;
        self.meta.limit = self.meta.limit.min(FILE_CAP);
        let sizes = |leaves: &[Leaf], limit: u64| -> u64 { leaves.iter().map(|l| l.c.size).filter(|&s| s <= limit).sum() };
        if sizes(&leaves, self.meta.limit) > budget + budget / 4 {
            let mut all: Vec<u64> = leaves.iter().map(|l| l.c.size).collect();
            all.sort_unstable();
            let mut sum = 0;
            let fits = all.iter().take_while(|&&s| { sum += s; sum <= budget }).last().copied().unwrap_or(0);
            self.meta.limit = fits.min(self.meta.limit);
        }
        let mut left_out = 0;
        for l in leaves.iter_mut() {
            if l.c.kind == BIG || (l.c.kind == FILE && l.c.size > self.meta.limit) {
                unsaved(l);
                left_out += 1;
            }
        }

        // Read, hash and save the new ones, a few at a time.
        let todo: Vec<usize> = (0..leaves.len()).filter(|&i| !leaves[i].known).collect();
        let changed = !todo.is_empty() || leaves.iter().filter(|l| l.cache).count() != self.index.len();
        let sync = todo.len() < 200;
        let threads = if todo.len() < 32 { 1 } else { std::thread::available_parallelism().map_or(2, |n| n.get() / 2).clamp(1, 4) };
        let next = AtomicUsize::new(0);
        let results: Vec<(usize, Result<Option<(Cached, bool, u64)>, io::Error>)> = {
            let (leaves, todo, this) = (&leaves, &todo, &*self);
            let work = || {
                let mut out = Vec::new();
                while let Some(&i) = todo.get(next.fetch_add(1, Ordering::Relaxed)) {
                    out.push((i, this.save_file(&leaves[i], sync)));
                }
                out
            };
            if threads == 1 {
                work()
            } else {
                std::thread::scope(|s| {
                    let hs: Vec<_> = (0..threads).map(|_| s.spawn(work)).collect();
                    hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
                })
            }
        };
        for (i, r) in results {
            match r {
                Ok(Some((c, cache, bytes))) => {
                    leaves[i].c = c;
                    leaves[i].cache = cache;
                    self.meta.size += bytes;
                }
                Ok(None) => leaves[i].gone = true,
                // No space, or no permission to read it.
                Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => return Err(e.into()),
                Err(_) => {
                    unsaved(&mut leaves[i]);
                    left_out += 1;
                }
            }
        }

        let h = self.build(&node, &leaves, sync)?;
        self.meta.files = leaves.iter().filter(|l| !l.gone).count() as u64;
        self.meta.left_out = left_out;
        if changed || self.last != Some(h) {
            self.index = leaves.into_iter().filter(|l| !l.gone && l.cache).map(|l| (l.path, l.c)).collect();
            self.last = Some(h);
            self.write_index()?;
        }
        Ok(h)
    }

    fn build(&mut self, n: &Node, leaves: &[Leaf], sync: bool) -> Result<Hash> {
        let mut ents = Vec::with_capacity(n.dirs.len() + n.leaves.len() + n.skips.len());
        for d in &n.dirs {
            let hash = self.build(d, leaves, sync)?;
            ents.push(Ent { name: d.name.clone(), kind: DIR, mode: 0, size: 0, hash });
        }
        for &i in &n.leaves {
            let l = &leaves[i];
            if !l.gone {
                let name = l.path[parent(&l.path).len()..].iter().skip_while(|&&b| b == b'/').copied().collect();
                ents.push(Ent { name, kind: l.c.kind, mode: l.c.mode, size: l.c.size, hash: l.c.hash });
            }
        }
        for s in &n.skips {
            ents.push(Ent { name: s.clone(), kind: SKIP, mode: 0, size: 0, hash: [0; 32] });
        }
        ents.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(self.put_tree(ents, sync)?)
    }

    // ---------- comparing ----------

    /// Every path that differs between two trees.
    pub fn diff(&mut self, a: &Hash, b: &Hash) -> Result<Vec<Change>> {
        let mut out = Vec::new();
        self.diff_into(a, b, b"", &mut out)?;
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    fn diff_into(&mut self, a: &Hash, b: &Hash, pre: &[u8], out: &mut Vec<Change>) -> Result<()> {
        if a == b {
            return Ok(());
        }
        let (ta, tb) = (self.tree(a)?, self.tree(b)?);
        let (mut i, mut j) = (0, 0);
        while i < ta.len() || j < tb.len() {
            let ord = match (ta.get(i), tb.get(j)) {
                (Some(x), Some(y)) => x.name.cmp(&y.name),
                (Some(_), None) => std::cmp::Ordering::Less,
                _ => std::cmp::Ordering::Greater,
            };
            let x = (ord != std::cmp::Ordering::Greater).then(|| ta[i].clone());
            let y = (ord != std::cmp::Ordering::Less).then(|| tb[j].clone());
            i += x.is_some() as usize;
            j += y.is_some() as usize;
            let path = join(pre, &x.as_ref().or(y.as_ref()).unwrap().name);
            let dir = |e: &Option<Ent>| e.as_ref().is_some_and(|e| e.kind == DIR);
            match (dir(&x), dir(&y)) {
                (true, true) => self.diff_into(&x.unwrap().hash, &y.unwrap().hash, &path, out)?,
                (false, false) => {
                    // A `node_modules` that appears isn't a change to undo.
                    let appeared = x.is_none() && y.as_ref().is_some_and(|e| e.kind == SKIP);
                    if !same(&x, &y) && !appeared {
                        out.push(Change { path, before: x, after: y });
                    }
                }
                _ => {
                    self.flat(x, &path, true, out)?;
                    self.flat(y, &path, false, out)?;
                }
            }
        }
        Ok(())
    }

    /// Everything under an entry that exists on one side only.
    fn flat(&mut self, e: Option<Ent>, path: &[u8], before: bool, out: &mut Vec<Change>) -> Result<()> {
        let Some(e) = e else { return Ok(()) };
        if e.kind == DIR {
            let t = self.tree(&e.hash)?;
            if !t.is_empty() {
                for c in t.iter() {
                    self.flat(Some(c.clone()), &join(path, &c.name), before, out)?;
                }
                return Ok(());
            }
        }
        if !before && e.kind == SKIP {
            return Ok(());
        }
        let (b, a) = if before { (Some(e), None) } else { (None, Some(e)) };
        out.push(Change { path: path.to_vec(), before: b, after: a });
        Ok(())
    }

    /// The entry at a path. A folder with something in it doesn't count as an entry.
    fn at(&mut self, tree: &Hash, path: &[u8]) -> Result<Option<Ent>> {
        let mut h = *tree;
        let mut parts = path.split(|&b| b == b'/').peekable();
        while let Some(p) = parts.next() {
            let t = self.tree(&h)?;
            let Ok(i) = t.binary_search_by(|e| e.name.as_slice().cmp(p)) else { return Ok(None) };
            let e = &t[i];
            if parts.peek().is_none() {
                if e.kind == DIR && !self.tree(&e.hash)?.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(e.clone()));
            }
            if e.kind != DIR {
                return Ok(None);
            }
            h = e.hash;
        }
        Ok(None)
    }

    fn has_dir(&mut self, tree: &Hash, path: &[u8]) -> bool {
        let mut h = *tree;
        for p in path.split(|&b| b == b'/') {
            let Ok(t) = self.tree(&h) else { return true };
            match t.binary_search_by(|e| e.name.as_slice().cmp(p)) {
                Ok(i) if t[i].kind == DIR => h = t[i].hash,
                _ => return false,
            }
        }
        true
    }

    // ---------- turns ----------

    fn turn_path(&self, n: u64) -> PathBuf {
        self.dir.join("turns").join(format!("{n:08}"))
    }

    fn save_turn(&self, t: &Turn) -> Result<()> {
        save_sealed(&self.turn_path(t.n), &serde_json::to_vec(t)?)?;
        Ok(())
    }

    /// Every saved step, oldest first.
    pub fn turns(&self) -> Vec<Turn> {
        let mut v: Vec<Turn> = fs::read_dir(self.dir.join("turns"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_none())
            .filter_map(|e| serde_json::from_slice(&crypt::read(&e.path()).ok()?).ok())
            .collect();
        v.sort_by_key(|t| t.n);
        v
    }

    fn new_turn(&mut self, kind: &str, before: Hash) -> Turn {
        let n = self.meta.next;
        self.meta.next += 1;
        Turn { n, kind: kind.into(), start: now_ms(), before: hex(&before), head: git_head(&self.root), ..Default::default() }
    }

    /// Finishes a step; drops it when nothing changed (unless it may go on: `keep`). Returns
    /// how many files did.
    fn finish(&mut self, t: &mut Turn, after: Hash, keep: bool) -> Result<usize> {
        t.end = Some(now_ms());
        self.meta.seen = hex(&after);
        self.meta.seen_ms = now_ms();
        t.after = Some(hex(&after));
        t.head_after = git_head(&self.root);
        let before = unhex(&t.before).ok_or_else(|| anyhow!("step {} is damaged", t.n))?;
        let changes = self.diff(&before, &after)?;
        t.stats.clear();
        if changes.is_empty() {
            if keep {
                self.save_turn(t)?;
            } else {
                let _ = fs::remove_file(self.turn_path(t.n));
            }
            return Ok(0);
        }
        // (A branch you switched may be thousands of files, and your next prompt waits for this.)
        for c in changes.iter().take(if t.kind == BETWEEN { 50 } else { 300 }) {
            if let Some(s) = self.lines(c) {
                t.stats.insert(show(&c.path), s);
            }
        }
        self.save_turn(t)?;
        Ok(changes.len())
    }

    /// Copies the project. What changed since the last step, with no agent in a turn, becomes
    /// a step of its own; when that is the newest step already, it grows.
    fn look(&mut self) -> Result<Hash> {
        let now = self.scan()?;
        self.between(now)?;
        Ok(now)
    }

    fn between(&mut self, now: Hash) -> Result<()> {
        let turns = self.turns();
        if turns.iter().any(|t| t.kind == "turn" && t.end.is_none()) {
            return Ok(());
        }
        let seen = unhex(&self.meta.seen).filter(|_| self.meta.seen_ms + GAP_MS > now_ms());
        let Some(seen) = seen else {
            self.meta.seen = hex(&now);
            self.meta.seen_ms = now_ms();
            return Ok(());
        };
        if seen == now {
            return Ok(());
        }
        let last = turns.last();
        let mut t = match last.filter(|t| t.kind == BETWEEN && t.after.as_ref() == Some(&self.meta.seen)) {
            Some(t) => t.clone(),
            None => {
                let mut t = self.new_turn(BETWEEN, seen);
                t.start = self.meta.seen_ms;
                t.head = last.and_then(|l| l.head_after.clone()).or(t.head);
                t.agent = "you".into();
                t
            }
        };
        self.meta.running.retain(|r| r.ms + 86_400_000 > now_ms());
        if let Some(r) = self.meta.running.last() {
            t.agent = r.agent.clone();
            t.pane = r.pane;
            t.session = r.session.clone();
            t.prompt = r.cmd.clone();
        }
        self.finish(&mut t, now, false)?;
        self.save_meta()
    }

    /// Before an agent starts: a first copy, so the one at your next prompt is quick.
    pub fn prime(&mut self) -> Result<()> {
        self.look()?;
        self.save_meta()
    }

    /// An agent starts working. Returns the step's number.
    pub fn begin(&mut self, who: &Who, asked_ms: u64) -> Result<u64> {
        let turns = self.turns();
        let open = turns.iter().rev().find(|t| t.uid == who.uid && t.end.is_none() && t.kind == "turn").cloned();
        if let Some(t) = open.as_ref().filter(|_| !who.fresh) {
            return Ok(t.n);
        }
        let now = self.scan()?;
        let last = turns.iter().rev().find(|t| t.uid == who.uid && t.kind == "turn").cloned();
        if let Some(mut t) = open {
            self.finish(&mut t, now, false)?;
        } else if let Some(t) = last.as_ref().filter(|t| who.fresh && t.after.as_ref() == Some(&t.before)) {
            let _ = fs::remove_file(self.turn_path(t.n));
        }
        if !who.fresh {
            // It went on by itself: continue its last turn. Of an agent that reports its
            // turns, only when nothing changed since (you may have worked here meanwhile).
            // Of one that doesn't, always: a slow command was simply quiet for a while.
            let goes_on = |t: &Turn| match who.guess {
                true => !turns.iter().any(|x| x.n > t.n && matches!(x.kind.as_str(), "undo" | "redo")),
                false => t.after.as_deref() == Some(&hex(&now)) && turns.last().is_some_and(|l| l.n == t.n),
            };
            if let Some(mut t) = last.filter(goes_on) {
                for b in turns.iter().filter(|b| b.n > t.n && b.kind == BETWEEN) {
                    let _ = fs::remove_file(self.turn_path(b.n));
                }
                t.end = None;
                t.after = None;
                self.save_turn(&t)?;
                self.save_meta()?;
                return Ok(t.n);
            }
        }
        self.between(now)?;
        let mut t = self.new_turn("turn", now);
        t.uid = who.uid.clone();
        t.pane = who.pane;
        t.agent = who.agent.clone();
        t.session = who.session.clone();
        t.prompt = who.prompt.chars().take(400).collect();
        let took = now_ms().saturating_sub(asked_ms);
        t.late_ms = if took > HOLD_MS { took } else { 0 };
        t.start = asked_ms.min(t.start);
        self.save_turn(&t)?;
        self.save_meta()?;
        Ok(t.n)
    }

    /// The agent finished its turn. Returns the step and how many files changed, if any did.
    pub fn end(&mut self, uid: &str, touched: &[String], guess: bool) -> Result<Option<TurnView>> {
        self.end_with(uid, touched, &[], guess)
    }

    /// `end`, with the commands the agent left running.
    pub fn end_with(&mut self, uid: &str, touched: &[String], left: &[String], guess: bool) -> Result<Option<TurnView>> {
        self.end_step(uid, None, touched, left, guess, false)
    }

    /// Ends turns whose agent is gone. They would take in everything that happens from here on,
    /// and make each file look like it might be theirs.
    pub fn end_dead(&mut self, alive: impl Fn(&Turn) -> bool) -> Result<()> {
        let dead: Vec<(String, u64)> = self.turns().into_iter().filter(|t| t.kind == "turn" && t.end.is_none() && !alive(t)).map(|t| (t.uid, t.n)).collect();
        for (uid, n) in dead {
            self.end_step(&uid, Some(n), &[], &[], false, true)?;
        }
        Ok(())
    }

    /// `end_with`, for step `n` only; `cut` when it's a guess that it ended before now.
    pub fn end_step(&mut self, uid: &str, n: Option<u64>, touched: &[String], left: &[String], guess: bool, cut: bool) -> Result<Option<TurnView>> {
        let turns = self.turns();
        let Some(mut t) = turns.into_iter().rev().find(|t| t.uid == uid && t.end.is_none() && t.kind == "turn" && n.is_none_or(|n| n == t.n)) else { return Ok(None) };
        t.cut = cut;
        let now = self.scan()?;
        for p in touched {
            let p = real_path(Path::new(p)).to_string_lossy().into_owned();
            if !t.touched.contains(&p) {
                t.touched.push(p);
            }
        }
        for cmd in left {
            self.meta.running.push(Running { ms: now_ms(), agent: t.agent.clone(), pane: t.pane, session: t.session.clone(), cmd: cmd.chars().take(200).collect() });
        }
        let extra = self.meta.running.len().saturating_sub(10);
        self.meta.running.drain(..extra);
        let n = self.finish(&mut t, now, guess)?;
        self.save_meta()?;
        if n == 0 {
            return Ok(None);
        }
        let all = self.turns();
        Ok(Some(self.view_turn(&t, &all, &now)?))
    }

    /// A point you can go back to. The step holds everything that changes from here on, until
    /// your next one.
    pub fn save(&mut self, label: &str) -> Result<u64> {
        let now = self.look()?;
        for mut t in self.turns().into_iter().filter(|t| t.kind == "save" && t.end.is_none()) {
            self.finish(&mut t, now, false)?;
        }
        let mut t = self.new_turn("save", now);
        t.agent = "you".into();
        t.prompt = label.into();
        self.save_turn(&t)?;
        self.save_meta()?;
        Ok(t.n)
    }

    // ---------- showing ----------

    /// The newest `limit` steps, newest first, compared with the files as they are now.
    pub fn view(&mut self, limit: usize) -> Result<View> {
        let now = self.look()?;
        let turns = self.turns();
        let mut out = Vec::new();
        for t in turns.iter().rev() {
            if out.len() >= limit {
                break;
            }
            let v = self.view_turn(t, &turns, &now)?;
            // An unfinished turn that changed nothing so far.
            if !v.files.is_empty() || t.kind == "save" {
                out.push(v);
            }
        }
        self.save_meta()?;
        let m = &self.meta;
        Ok(View { root: m.root.clone(), turns: out, files: m.files, left_out: m.left_out, limit: m.limit, size: m.size })
    }

    fn view_turn(&mut self, t: &Turn, all: &[Turn], now: &Hash) -> Result<TurnView> {
        let files = self.files(std::slice::from_ref(t), all, now)?;
        let mut notes = Vec::new();
        if t.kind == BETWEEN && t.prompt.is_empty() {
            notes.push("no agent was in a turn: these may be your own edits".into());
        } else if t.kind == BETWEEN {
            notes.push(format!("these may be your own edits, or the work of `{}`, which {} {} left running", t.prompt, t.agent, t.place()));
        }
        for o in overlapping(t, all) {
            let s = format!("{} {} worked here at the same time (step {})", o.agent, o.place(), o.n);
            if !notes.contains(&s) {
                notes.push(s);
            }
        }
        let head = if t.end.is_some() { t.head_after.clone() } else { git_head(&self.root) };
        if let (Some(a), Some(b)) = (&t.head, &head) {
            if a != b {
                notes.push(format!("git moved from {} to {} meanwhile; undo changes files only, not commits", &a[..a.len().min(7)], &b[..b.len().min(7)]));
            }
        }
        let outside: Vec<&String> = t.touched.iter().filter(|p| !Path::new(p).starts_with(&self.root)).collect();
        if let Some(p) = outside.first() {
            let more = if outside.len() > 1 { format!(" and {} more", outside.len() - 1) } else { String::new() };
            notes.push(format!("it also wrote {}{more}, outside this folder; undo doesn't cover that", crate::server::tilde(p)));
        }
        if t.cut {
            notes.push("it was cut off, so what you changed yourself right after may be in it too".into());
        }
        if t.late_ms > 0 {
            notes.push(format!("the copy before this turn took {} s, so changes in its first seconds may be missing", t.late_ms / 1000));
        }
        Ok(TurnView {
            n: t.n,
            kind: t.kind.clone(),
            pane: t.pane,
            agent: t.agent.clone(),
            session: t.session.clone(),
            prompt: t.prompt.clone(),
            start: t.start,
            end: t.end,
            of: t.of.clone(),
            files,
            notes,
        })
    }

    /// The net change of some steps (oldest first), file by file, and whether each can go back.
    fn files(&mut self, set: &[Turn], all: &[Turn], now: &Hash) -> Result<Vec<FileView>> {
        struct Net {
            before: Option<Ent>,
            after: Option<Ent>,
            /// Changed by something else between two of these steps.
            broken: bool,
        }
        let mut net: BTreeMap<Vec<u8>, Net> = BTreeMap::new();
        for t in set {
            let before = unhex(&t.before).ok_or_else(|| anyhow!("step {} is damaged", t.n))?;
            let after = match &t.after {
                Some(a) => unhex(a).ok_or_else(|| anyhow!("step {} is damaged", t.n))?,
                None => *now,
            };
            for c in self.diff(&before, &after)? {
                match net.get_mut(&c.path) {
                    Some(n) => {
                        n.broken |= !same(&n.after, &c.before);
                        n.after = c.after;
                    }
                    None => {
                        // An empty folder that wasn't there at the start: an earlier step made
                        // it by adding, then removing, something inside.
                        let mut b = c.before;
                        if t.n != set[0].n && b.as_ref().is_some_and(|b| b.kind == DIR) {
                            b = self.at(&unhex(&set[0].before).unwrap_or(before), &c.path)?.filter(|b| b.kind == DIR);
                        }
                        net.insert(c.path, Net { before: b, after: c.after, broken: false });
                    }
                }
            }
        }
        // Another agent working in the same folder at the same time: whose change is it?
        let t = &set[0];
        let mut others: Vec<(Turn, HashSet<Vec<u8>>)> = Vec::new();
        if set.len() == 1 {
            for o in overlapping(t, all) {
                let b = unhex(&o.before).unwrap_or(*now);
                let a = o.after.as_deref().and_then(unhex).unwrap_or(*now);
                let paths = self.diff(&b, &a)?.into_iter().map(|c| c.path).collect();
                others.push((o.clone(), paths));
            }
        }
        let mut out = Vec::new();
        for (path, n) in net {
            if same(&n.before, &n.after) {
                continue;
            }
            let cur = self.at(now, &path)?;
            let abs = self.root.join(OsStr::from_bytes(&path)).to_string_lossy().into_owned();
            let mine = t.touched.contains(&abs);
            let theirs = others.iter().find(|(o, _)| o.touched.contains(&abs)).map(|(o, _)| o.other());
            let maybe = others.iter().find(|(_, p)| p.contains(&path)).map(|(o, _)| o.other());
            let change = match (&n.before, &n.after) {
                (None, _) => 'A',
                (_, None) => 'D',
                (Some(a), Some(b)) if a.hash == b.hash && a.kind == b.kind => 'P',
                _ => 'M',
            };
            let kind = |e: &Option<Ent>| e.as_ref().map(|e| e.kind);
            let (status, mut note) = if kind(&n.before) == Some(SKIP) {
                let what = show(path.rsplit(|&b| b == b'/').next().unwrap_or(&path));
                let why = match what.as_str() {
                    ".git" => "git's own folder is gone, and undo keeps no copy of it",
                    w if MISSED.contains(&w.as_bytes()) => "not saved; reinstall or rebuild it",
                    _ => "a git repository of its own, not saved here",
                };
                (Status::Unsaved, why.to_string())
            } else if kind(&n.after) == Some(SKIP) || kind(&cur) == Some(SKIP) {
                (Status::Unsaved, "not saved, so undo leaves it".into())
            } else if same(&cur, &n.before) {
                (Status::Undone, String::new())
            } else if !saved(&n.before) || !saved(&cur) {
                (Status::Unsaved, format!("no copy was saved (over {}, or unreadable)", size(self.meta.limit)))
            } else if n.broken || !same(&cur, &n.after) {
                (Status::Later, "changed again after this".into())
            } else {
                (Status::Ready, String::new())
            };
            let mut pick = status == Status::Ready;
            if pick && change == 'M' && in_use(&path) {
                pick = false;
                note = "a database or log a program may have open".into();
            }
            if pick && !mine {
                if let Some(o) = theirs {
                    pick = false;
                    note = format!("changed by {o}, not by this agent");
                } else if let Some(o) = maybe {
                    pick = false;
                    note = format!("could be {o}'s work: both ran at the same time");
                }
            }
            let path_s = show(&path);
            let lines = set.iter().rev().find_map(|t| t.stats.get(&path_s)).copied().filter(|_| set.len() == 1);
            out.push(FileView { path: path_s, raw: path, change, status, pick, note, lines, want: n.before });
        }
        Ok(out)
    }

    /// Both versions of a file, for showing what a step did to it.
    fn versions(&mut self, c: &Change) -> Option<(Vec<u8>, Vec<u8>)> {
        let read = |e: &Option<Ent>| match e {
            None => Some(Vec::new()),
            Some(e) if e.kind == FILE && e.size <= 512 << 10 => self.get(&e.hash).ok(),
            Some(e) if e.kind == LINK => self.get(&e.hash).ok(),
            _ => None,
        };
        let (a, b) = (read(&c.before)?, read(&c.after)?);
        let text = |d: &[u8]| !d.iter().take(8000).any(|&b| b == 0);
        (text(&a) && text(&b)).then_some((a, b))
    }

    fn lines(&mut self, c: &Change) -> Option<(u32, u32)> {
        let (a, b) = self.versions(c)?;
        let (a, b) = (String::from_utf8_lossy(&a), String::from_utf8_lossy(&b));
        let d = line_diff(&a, &b);
        Some((d.iter().filter(|l| l.0 == '+').count() as u32, d.iter().filter(|l| l.0 == '-').count() as u32))
    }

    /// What a step changed, as text: (kind, line) with kind ' ', '+', '-', '@' (a file) or
    /// '~' (a note).
    pub fn show(&mut self, n: u64, only: Option<&HashSet<Vec<u8>>>) -> Result<Vec<(char, String)>> {
        let t = self.turns().into_iter().find(|t| t.n == n).ok_or_else(|| anyhow!("there is no step {n}"))?;
        let before = unhex(&t.before).ok_or_else(|| anyhow!("step {n} is damaged"))?;
        let after = match t.after.as_deref() {
            Some(a) => unhex(a).ok_or_else(|| anyhow!("step {n} is damaged"))?,
            None => self.scan()?,
        };
        let mut out = Vec::new();
        for c in self.diff(&before, &after)? {
            if only.is_some_and(|o| !o.contains(&c.path)) {
                continue;
            }
            let what = match (&c.before, &c.after) {
                (None, _) => "added",
                (_, None) => "deleted",
                (Some(a), Some(b)) if a.hash == b.hash => "permissions changed",
                _ => "changed",
            };
            out.push(('@', format!("{} ({what})", show(&c.path))));
            if let (Some(a), Some(b)) = (&c.before, &c.after) {
                if a.kind == FILE && b.kind == FILE && a.mode != b.mode {
                    out.push(('~', format!("mode {:o} → {:o}", a.mode, b.mode)));
                }
            }
            match self.versions(&c) {
                Some((a, b)) => {
                    let h = hunks(&line_diff(&String::from_utf8_lossy(&a), &String::from_utf8_lossy(&b)), 3);
                    if h.is_empty() && a != b {
                        out.push(('~', "only line endings changed".into()));
                    }
                    out.extend(h);
                }
                None => {
                    let sz = |e: &Option<Ent>| e.as_ref().map_or("nothing".into(), |e| if matches!(e.kind, SKIP | DIR) { "a folder".into() } else { size(e.size) });
                    out.push(('~', format!("not shown as text ({} → {})", sz(&c.before), sz(&c.after))));
                }
            }
        }
        Ok(out)
    }

    // ---------- undo and redo ----------

    /// The step `keeptty undo` means when you don't name one: the newest turn that isn't
    /// undone yet.
    pub fn newest(&mut self) -> Result<Option<u64>> {
        self.newest_of(&["turn", "save"], "undo", None)
    }

    /// The same, of one conversation's turns.
    pub fn newest_in(&mut self, session: &str) -> Result<Option<u64>> {
        self.newest_of(&["turn"], "undo", Some(session))
    }

    fn newest_of(&mut self, kinds: &[&str], by: &str, session: Option<&str>) -> Result<Option<u64>> {
        let now = self.look()?;
        let all = self.turns();
        // Steps already reversed once: whatever is left of them was left on purpose.
        let done: HashSet<u64> = all.iter().filter(|t| t.kind == by).flat_map(|t| t.of.clone()).collect();
        // Files something changed after the step being looked at. An undone step can look not
        // undone again: a later step deleted the same file. That one is meant then, not this.
        let mut later: HashSet<Vec<u8>> = HashSet::new();
        for t in all.iter().rev() {
            let wanted = kinds.contains(&t.kind.as_str()) && session.is_none_or(|s| t.session.as_deref() == Some(s));
            // Another conversation's turn is no candidate, but it may have changed a file later.
            let other = session.is_some() && t.kind == "turn";
            if !wanted && t.kind != BETWEEN && !other {
                continue;
            }
            let f = self.files(std::slice::from_ref(t), &all, &now)?;
            let undone = done.contains(&t.n);
            let left = f.iter().any(|f| matches!(f.status, Status::Ready | Status::Later));
            if wanted && (f.iter().any(|f| f.pick && !(undone && later.contains(&f.raw))) || (left && !undone)) {
                return Ok(Some(t.n));
            }
            later.extend(f.into_iter().map(|f| f.raw));
        }
        Ok(None)
    }

    /// The steps from `n` on. A point you saved already covers everything after it. What changed
    /// between turns isn't in it: that may be your own work.
    fn steps(all: &[Turn], n: u64, since: bool) -> Result<Vec<Turn>> {
        let Some(first) = all.iter().find(|t| t.n == n) else { bail!("there is no step {n} (see: keeptty undo list)") };
        let mut set = vec![first.clone()];
        if since && first.kind == "save" {
            set[0].after = None;
        } else if since {
            set.extend(all.iter().filter(|t| t.n > n && t.kind != "save" && t.kind != BETWEEN).cloned());
        }
        Ok(set)
    }

    /// Everything from step `n` on, as one change.
    pub fn since(&mut self, n: u64) -> Result<Vec<FileView>> {
        let now = self.look()?;
        let all = self.turns();
        let set = Self::steps(&all, n, true)?;
        self.files(&set, &all, &now)
    }

    /// Puts files back as they were before step `n` (with `since`: before `n` and every
    /// later step). The files as they are now are saved first, as a new step.
    pub fn undo(&mut self, n: u64, since: bool, pick: &Pick) -> Result<Report> {
        self.reverse(n, since, pick, "undo")
    }

    /// Puts back what the newest undo took away.
    pub fn redo(&mut self, pick: &Pick) -> Result<Option<Report>> {
        match self.newest_of(&["undo"], "redo", None)? {
            Some(n) => self.reverse(n, false, pick, "redo").map(Some),
            None => Ok(None),
        }
    }

    fn reverse(&mut self, n: u64, since: bool, pick: &Pick, kind: &str) -> Result<Report> {
        let now = self.look()?;
        let all = self.turns();
        let set = Self::steps(&all, n, since)?;
        let target = unhex(&set[0].before).ok_or_else(|| anyhow!("step {n} is damaged"))?;
        let mut rep = Report { of: set.iter().map(|t| t.n).collect(), ..Default::default() };
        let mut go: Vec<FileView> = Vec::new();
        for f in self.files(&set, &all, &now)? {
            let named = pick.paths.as_ref().map(|p| p.iter().any(|x| f.raw == *x || (f.raw.starts_with(x) && f.raw.get(x.len()) == Some(&b'/'))));
            if named == Some(false) || f.status == Status::Undone {
                continue;
            }
            let ok = match f.status {
                Status::Ready => f.pick || pick.all || named == Some(true),
                Status::Later => pick.all,
                _ => false,
            };
            if ok {
                go.push(f);
            } else {
                rep.left.push((f.path, f.note));
            }
        }
        if go.is_empty() {
            return Ok(rep);
        }
        // Every folder these steps touched, to leave no empty ones behind and miss none.
        let mut dirs: HashSet<Vec<u8>> = HashSet::new();
        if pick.paths.is_none() {
            for t in &set {
                let (b, a) = (unhex(&t.before).unwrap_or(now), t.after.as_deref().and_then(unhex).unwrap_or(now));
                for c in self.diff(&b, &a)? {
                    let mut d = parent(&c.path);
                    while !d.is_empty() && dirs.insert(d.to_vec()) {
                        d = parent(d);
                    }
                }
            }
        }
        // Every copy must be readable before anything is touched.
        for f in &go {
            if let Some(e) = f.want.as_ref().filter(|e| matches!(e.kind, FILE | LINK)) {
                self.get(&e.hash).with_context(|| format!("nothing was changed: {}", f.path))?;
            }
        }
        let mut t = self.new_turn(kind, now);
        t.of = rep.of.clone();
        t.agent = "you".into();
        self.save_turn(&t)?;
        self.save_meta()?;
        rep.n = t.n;

        // First what the step added, deepest first, then what it changed or deleted.
        for f in go.iter().rev().filter(|f| f.want.is_none()) {
            match self.remove(&f.raw) {
                Ok(()) => {
                    rep.removed.push(f.path.clone());
                    dirs.insert(parent(&f.raw).to_vec());
                }
                Err(e) => rep.failed.push((f.path.clone(), e.to_string())),
            }
        }
        // Folders the step made, if nothing is left in them.
        let mut dirs: Vec<Vec<u8>> = dirs.into_iter().collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.len()));
        for d in &dirs {
            let mut d = d.as_slice();
            while !d.is_empty() && !self.has_dir(&target, d) && fs::remove_dir(self.root.join(OsStr::from_bytes(d))).is_ok() {
                d = parent(d);
            }
        }
        for f in &go {
            if let Some(e) = &f.want {
                match self.restore(&f.raw, e) {
                    Ok(()) => rep.put_back.push(f.path.clone()),
                    Err(e) => rep.failed.push((f.path.clone(), format!("{e:#}"))),
                }
            }
        }
        for d in &dirs {
            if self.has_dir(&target, d) && self.inside(d).is_ok() {
                let _ = fs::create_dir_all(self.root.join(OsStr::from_bytes(d)));
            }
        }
        rep.removed.reverse();
        let after = self.scan()?;
        if self.finish(&mut t, after, false)? == 0 {
            rep.n = 0;
        } else {
            let prompt = set.iter().rev().map(|t| &t.prompt).find(|p| !p.is_empty()).cloned().unwrap_or_default();
            let mut news = news(&self.dir);
            news.push(News { ms: now_ms(), kind: kind.into(), prompt, back: rep.put_back.clone(), gone: rep.removed.clone() });
            let extra = news.len().saturating_sub(20);
            news.drain(..extra);
            let _ = save_sealed(&self.dir.join("news"), &serde_json::to_vec(&news)?);
        }
        self.save_meta()?;
        Ok(rep)
    }

    /// The file is still what the last copy saw, so nothing unsaved is lost.
    fn unchanged(&self, path: &[u8], abs: &Path) -> Result<()> {
        let Ok(m) = fs::symlink_metadata(abs) else { return Ok(()) };
        let known = self.index.get(path).map(|c| (c.size, c.mtime, c.ctime, c.ino) == stamp(&m));
        match known {
            Some(true) => Ok(()),
            Some(false) => bail!("it changed just now; try again"),
            // Too new to be in the index: compare the content.
            None if m.is_dir() => Ok(()),
            None => {
                let data = if m.is_symlink() { fs::read_link(abs)?.as_os_str().as_bytes().to_vec() } else { fs::read(abs)? };
                let h = sha(&[&self.salt, &data]);
                if fs::metadata(self.object(&h)).is_ok() {
                    Ok(())
                } else {
                    bail!("it changed just now; try again")
                }
            }
        }
    }

    /// No folder on the way to `path` may be a link: it could lead out of the project.
    fn inside(&self, path: &[u8]) -> Result<()> {
        let mut d = parent(path);
        while !d.is_empty() {
            if let Ok(m) = fs::symlink_metadata(self.root.join(OsStr::from_bytes(d))) {
                if !m.is_dir() {
                    bail!("{} is in the way", show(d));
                }
            }
            d = parent(d);
        }
        Ok(())
    }

    fn remove(&self, path: &[u8]) -> Result<()> {
        let abs = self.root.join(OsStr::from_bytes(path));
        self.inside(path)?;
        self.unchanged(path, &abs)?;
        match fs::symlink_metadata(&abs) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
            // An empty folder; something unsaved in it (a cache) keeps it.
            Ok(m) if m.is_dir() => {
                let _ = fs::remove_dir(&abs);
                Ok(())
            }
            Ok(_) => Ok(fs::remove_file(&abs)?),
        }
    }

    fn restore(&self, path: &[u8], e: &Ent) -> Result<()> {
        let abs = self.root.join(OsStr::from_bytes(path));
        self.inside(path)?;
        self.unchanged(path, &abs)?;
        if e.kind == DIR {
            // A file or link took the empty folder's place (its content is saved).
            if fs::symlink_metadata(&abs).is_ok_and(|m| !m.is_dir()) {
                fs::remove_file(&abs)?;
            }
            return Ok(fs::create_dir_all(&abs)?);
        }
        let data = self.get(&e.hash)?;
        let dir = abs.parent().unwrap_or(&self.root);
        fs::create_dir_all(dir)?;
        if fs::symlink_metadata(&abs).is_ok_and(|m| m.is_dir()) {
            fs::remove_dir(&abs).context("a folder with something in it is in the way")?;
        }
        let tmp = dir.join(format!("{TMP}{}", uuid::Uuid::new_v4().simple()));
        let r = (|| -> io::Result<()> {
            if e.kind == LINK {
                std::os::unix::fs::symlink(OsStr::from_bytes(&data), &tmp)?;
            } else {
                let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
                f.write_all(&data)?;
                f.set_permissions(fs::Permissions::from_mode(e.mode as u32))?;
            }
            fs::rename(&tmp, &abs)
        })();
        if r.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        Ok(r?)
    }

    // ---------- keeping the store small ----------

    /// Forgets steps older than `days`, then deletes copies nothing refers to.
    pub fn prune(&mut self, days: u64) -> Result<()> {
        let cutoff = now_ms().saturating_sub(days * 86_400_000);
        for t in self.turns() {
            if t.end.unwrap_or(t.start) < cutoff {
                let _ = fs::remove_file(self.turn_path(t.n));
            }
        }
        if self.meta.seen_ms < cutoff {
            self.meta.seen.clear();
        }
        self.sweep()
    }

    /// Forgets the older half of the steps. False when there is nothing left to forget.
    fn halve(&mut self) -> Result<bool> {
        let turns = self.turns();
        if turns.len() < 2 {
            return Ok(false);
        }
        for t in &turns[..turns.len().div_ceil(2)] {
            let _ = fs::remove_file(self.turn_path(t.n));
        }
        self.sweep()?;
        Ok(true)
    }

    /// Everything a tree refers to.
    fn mark(&mut self, root: Hash, keep: &mut HashSet<Hash>) -> Result<()> {
        let mut stack = vec![root];
        while let Some(h) = stack.pop() {
            if keep.contains(&h) {
                continue;
            }
            for e in self.tree(&h)?.iter() {
                match e.kind {
                    DIR => stack.push(e.hash),
                    FILE | LINK => {
                        keep.insert(e.hash);
                    }
                    _ => {}
                }
            }
            keep.insert(h);
        }
        Ok(())
    }

    fn sweep(&mut self) -> Result<()> {
        let mut keep: HashSet<Hash> = HashSet::new();
        if let Some(h) = self.last {
            if self.mark(h, &mut keep).is_err() {
                // Damaged: forget it, so the next copy saves every file again.
                self.last = None;
                self.index.clear();
                let _ = fs::remove_file(self.dir.join("index"));
            }
        }
        if unhex(&self.meta.seen).is_none_or(|h| self.mark(h, &mut keep).is_err()) {
            self.meta.seen.clear();
        }
        for t in self.turns() {
            for h in [Some(t.before.as_str()), t.after.as_deref()].into_iter().flatten() {
                if unhex(h).is_none_or(|h| self.mark(h, &mut keep).is_err()) {
                    let _ = fs::remove_file(self.turn_path(t.n));
                }
            }
        }
        let mut size = 0;
        for d in fs::read_dir(self.dir.join("objects"))?.flatten() {
            let pre = d.file_name().to_string_lossy().into_owned();
            for f in fs::read_dir(d.path())?.flatten() {
                let name = format!("{pre}{}", f.file_name().to_string_lossy());
                if unhex(&name).is_some_and(|h| keep.contains(&h)) {
                    size += f.metadata().map_or(0, |m| m.len());
                } else {
                    let _ = fs::remove_file(f.path());
                }
            }
        }
        self.trees.clear();
        self.meta.size = size;
        self.meta.swept_ms = now_ms();
        self.save_meta()
    }

    /// After a turn: tidy up twice a day.
    pub fn tidy(&mut self, days: u64) {
        if now_ms().saturating_sub(self.meta.swept_ms) > 12 * 3_600_000 {
            if let Err(e) = self.prune(days) {
                eprintln!("[{}] undo: tidying {}: {e:#}", now_ms(), self.meta.root);
            }
        }
    }

    /// Deletes every copy of this project's files.
    pub fn forget(self) -> io::Result<()> {
        fs::remove_dir_all(&self.dir)
    }
}

fn news(dir: &Path) -> Vec<News> {
    crypt::read(&dir.join("news")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// What was undone and redone in a project after `ms`, oldest first. It waits for no lock, and
/// needs no key when there is nothing.
pub fn news_since(home: &Path, root: &Path, ms: u64) -> Vec<News> {
    let dir = project_dir(home, root);
    let fresh = fs::metadata(dir.join("news")).is_ok_and(|m| stamp(&m).1 / 1_000_000 >= ms as i64);
    if !fresh {
        return Vec::new();
    }
    news(&dir).into_iter().filter(|n| n.ms > ms).collect()
}

/// How long an agent's first tool call may wait for the "before" copy.
pub const HOLD_MS: u64 = 4000;

/// All projects with saved copies.
pub fn projects(home: &Path) -> Vec<Meta> {
    let mut v: Vec<Meta> = fs::read_dir(home.join("undo"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| serde_json::from_slice(&crypt::read(&e.path().join("project")).ok()?).ok())
        .collect();
    v.sort_by_key(|m| std::cmp::Reverse(m.last_ms));
    v
}

/// Keeps all projects together under `max` bytes, oldest first, and drops the ones nobody
/// used for `days`. Never call it while holding a `Store`.
pub fn enforce(home: &Path, max: u64, days: u64) {
    let cutoff = now_ms().saturating_sub(days * 86_400_000);
    for m in projects(home).iter().filter(|m| m.last_ms < cutoff) {
        let _ = Store::open(home, Path::new(&m.root)).map(Store::forget);
    }
    for _ in 0..40 {
        let ps = projects(home);
        if ps.iter().map(|m| m.size).sum::<u64>() <= max {
            return;
        }
        let mut freed = false;
        for (i, m) in ps.iter().enumerate().rev() {
            let Ok(mut s) = Store::open(home, Path::new(&m.root)) else { continue };
            freed = s.halve().unwrap_or(false);
            if !freed && i > 0 {
                freed = s.forget().is_ok();
            }
            if freed {
                break;
            }
        }
        if !freed {
            return;
        }
    }
}

fn unsaved(l: &mut Leaf) {
    l.c.kind = BIG;
    l.c.mode = 0;
    l.c.hash = sha(&[&l.c.size.to_be_bytes(), &l.c.mtime.to_be_bytes()]);
    l.known = true;
    l.cache = false;
}

fn stamp(m: &fs::Metadata) -> (u64, i64, i64, u64) {
    let ns = |s: i64, n: i64| s.wrapping_mul(1_000_000_000).wrapping_add(n);
    (m.len(), ns(m.mtime(), m.mtime_nsec()), ns(m.ctime(), m.ctime_nsec()), m.ino())
}

/// A file in the cloud that isn't on this Mac: reading it would download it.
fn in_cloud(m: &fs::Metadata) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        m.st_flags() & 0x4000_0000 != 0
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = m;
        false
    }
}

enum Walked {
    Dir(Node),
    /// Not saved: a cache, or unreadable.
    Quiet,
    /// Not saved, and worth telling you about if it disappears.
    Missed,
}

/// Lists a folder.
fn walk(w: &mut Walk, abs: &Path, rel: &[u8], name: &[u8]) -> Walked {
    let Ok(rd) = fs::read_dir(abs) else { return Walked::Quiet };
    let list: Vec<fs::DirEntry> = rd.flatten().collect();
    let has = |n: &str| list.iter().any(|e| e.file_name() == n);
    if !rel.is_empty() {
        if has("CACHEDIR.TAG") || has("pyvenv.cfg") {
            return Walked::Quiet;
        }
        // Inside a repository, another agent's worktree or a full clone (packages that build
        // tools download, often huge) is a project of its own. A submodule belongs to this one.
        if w.git && has(".git") {
            let git = abs.join(".git");
            if git.is_dir() || fs::read_to_string(&git).is_ok_and(|s| s.contains("/worktrees/")) {
                return Walked::Missed;
            }
        }
    }
    let builds = has("Cargo.toml") || has("pom.xml");
    let mut node = Node { name: name.to_vec(), ..Default::default() };
    for e in &list {
        let fname = e.file_name();
        let n = fname.as_bytes();
        if n == b".DS_Store" || n.starts_with(TMP.as_bytes()) {
            continue;
        }
        let Ok(m) = e.metadata() else { continue };
        let path = join(rel, n);
        if m.is_dir() {
            let s = fname.to_str().unwrap_or("");
            let skip = SKIP_DIRS.contains(&s) || w.skip.iter().any(|x| x == s || x.as_bytes() == path) || (builds && s == "target") || m.dev() != w.dev;
            let child = match skip || e.path() == w.own {
                true if MISSED.contains(&n) => Walked::Missed,
                true => Walked::Quiet,
                false => walk(w, &e.path(), &path, n),
            };
            match child {
                Walked::Dir(c) => node.dirs.push(c),
                Walked::Missed => node.skips.push(n.to_vec()),
                Walked::Quiet => {}
            }
        } else if m.is_file() || m.is_symlink() {
            let (size, mtime, ctime, ino) = stamp(&m);
            let kind = if m.is_symlink() { LINK } else { FILE };
            let mode = if kind == LINK { 0 } else { (m.permissions().mode() & 0o777) as u16 };
            let mut c = Cached { kind, mode, size, mtime, ctime, ino, hash: [0; 32] };
            let old = w.index.get(&path).filter(|o| (o.kind, o.mode, o.size, o.mtime, o.ctime, o.ino) == (kind, mode, size, mtime, ctime, ino));
            let known = old.is_some();
            if let Some(o) = old {
                c.hash = o.hash;
            } else if kind == FILE && in_cloud(&m) {
                c.kind = BIG;
            }
            node.leaves.push(w.leaves.len());
            w.leaves.push(Leaf { path, c, known, cache: known, gone: false });
        }
        if w.leaves.len() > MAX_FILES {
            w.over = true;
        }
        if w.over {
            break;
        }
    }
    Walked::Dir(node)
}

impl Store {
    /// Reads one file and saves it. `None`: it went away meanwhile.
    fn save_file(&self, l: &Leaf, sync: bool) -> io::Result<Option<(Cached, bool, u64)>> {
        let abs = self.root.join(OsStr::from_bytes(&l.path));
        let gone = |e: &io::Error| matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidInput) || e.raw_os_error() == Some(libc::ELOOP);
        let mut c = l.c.clone();
        let mut data = Vec::new();
        let mut steady = false;
        for _ in 0..3 {
            if c.kind == LINK {
                match fs::read_link(&abs) {
                    Ok(t) => data = t.as_os_str().as_bytes().to_vec(),
                    Err(e) if gone(&e) => return Ok(None),
                    Err(e) => return Err(e),
                }
                steady = true;
                break;
            }
            let mut f = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&abs) {
                Ok(f) => f,
                Err(e) if gone(&e) => return Ok(None),
                Err(e) => return Err(e),
            };
            data.clear();
            (&mut f).take(FILE_CAP + 1).read_to_end(&mut data)?;
            let m = f.metadata()?;
            (c.size, c.mtime, c.ctime, c.ino) = stamp(&m);
            c.mode = (m.permissions().mode() & 0o777) as u16;
            // Being written right now: read it again.
            if c.size == data.len() as u64 && fs::symlink_metadata(&abs).is_ok_and(|n| stamp(&n) == stamp(&m)) {
                steady = true;
                break;
            }
        }
        if data.len() as u64 > FILE_CAP {
            return Err(io::Error::other("too big"));
        }
        c.size = if c.kind == LINK { c.size } else { data.len() as u64 };
        c.hash = sha(&[&self.salt, &data]);
        let bytes = self.put(&c.hash, &data, sync)?;
        // A file written a moment ago could change again within the same clock tick.
        let age = (now_ms() as i64).saturating_mul(1_000_000).saturating_sub(c.ctime);
        Ok(Some((c, steady && age > 100_000_000, bytes)))
    }
}

/// Other agents' turns that ran at the same time as this one.
fn overlapping<'a>(t: &Turn, all: &'a [Turn]) -> Vec<&'a Turn> {
    if t.kind != "turn" {
        return Vec::new();
    }
    let end = |t: &Turn| t.end.unwrap_or(u64::MAX);
    all.iter().filter(|o| o.kind == "turn" && o.uid != t.uid && o.start < end(t) && t.start < end(o)).collect()
}

/// `/tmp/x` and `/private/tmp/x` are the same file; the last part may be gone by now.
fn real_path(p: &Path) -> PathBuf {
    match (p.parent().and_then(|d| fs::canonicalize(d).ok()), p.file_name()) {
        (Some(d), Some(n)) => d.join(n),
        _ => p.to_path_buf(),
    }
}

/// The commit a repository is on, read from its files.
fn git_head(root: &Path) -> Option<String> {
    let mut git = root.join(".git");
    if git.is_file() {
        let s = fs::read_to_string(&git).ok()?;
        git = root.join(s.trim().strip_prefix("gitdir: ")?);
    }
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    let Some(name) = head.trim().strip_prefix("ref: ") else { return Some(head.trim().into()) };
    let common = fs::read_to_string(git.join("commondir")).map(|c| git.join(c.trim())).unwrap_or_else(|_| git.clone());
    if let Ok(h) = fs::read_to_string(common.join(name)) {
        return Some(h.trim().into());
    }
    let packed = fs::read_to_string(common.join("packed-refs")).ok()?;
    packed.lines().find_map(|l| l.strip_suffix(name)?.strip_suffix(' ').map(String::from))
}

pub fn size(b: u64) -> String {
    match b {
        0..=1023 => format!("{b} bytes"),
        1024..=1_048_575 => format!("{} KB", b >> 10),
        1_048_576..=1_073_741_823 => format!("{:.0} MB", b as f64 / 1_048_576.0),
        _ => format!("{:.1} GB", b as f64 / 1_073_741_824.0),
    }
}

// ---------- line diff ----------

/// Lines kept (' '), added ('+') and removed ('-'), with Myers' algorithm. Two versions with
/// almost nothing in common are shown as one removed and one added block.
pub fn line_diff(a: &str, b: &str) -> Vec<(char, String)> {
    let (a, b): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let post = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (ma, mb) = (&a[pre..a.len() - post], &b[pre..b.len() - post]);
    let mut out: Vec<(char, String)> = a[..pre].iter().map(|l| (' ', l.to_string())).collect();
    match myers(ma, mb) {
        Some(mid) => out.extend(mid),
        None => {
            out.extend(ma.iter().map(|l| ('-', l.to_string())));
            out.extend(mb.iter().map(|l| ('+', l.to_string())));
        }
    }
    out.extend(a[a.len() - post..].iter().map(|l| (' ', l.to_string())));
    out
}

fn myers(a: &[&str], b: &[&str]) -> Option<Vec<(char, String)>> {
    const MAX: usize = 1000;
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = (a.len() + b.len()).min(MAX);
    let off = max as isize + 1;
    let mut v = vec![0isize; 2 * max + 3];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'outer: for d in 0..=max as isize {
        trace.push(v.clone());
        for k in (-d..=d).step_by(2) {
            let down = k == -d || (k != d && v[(off + k - 1) as usize] < v[(off + k + 1) as usize]);
            let mut x = if down { v[(off + k + 1) as usize] } else { v[(off + k - 1) as usize] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[(off + k) as usize] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'outer;
            }
        }
    }
    let mut out = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (0..=found?).rev() {
        let v = &trace[d as usize];
        let k = x - y;
        let down = k == -d || (k != d && v[(off + k - 1) as usize] < v[(off + k + 1) as usize]);
        let pk = if down { k + 1 } else { k - 1 };
        let px = if d == 0 { 0 } else { v[(off + pk) as usize] };
        let py = if d == 0 { 0 } else { px - pk };
        while x > px && y > py && x > 0 && y > 0 && a[x as usize - 1] == b[y as usize - 1] {
            x -= 1;
            y -= 1;
            out.push((' ', a[x as usize].to_string()));
        }
        if d > 0 {
            if down {
                y -= 1;
                out.push(('+', b[y as usize].to_string()));
            } else {
                x -= 1;
                out.push(('-', a[x as usize].to_string()));
            }
        }
    }
    out.reverse();
    Some(out)
}

/// Only the changed parts, with `ctx` lines around them.
fn hunks(d: &[(char, String)], ctx: usize) -> Vec<(char, String)> {
    let mut near = vec![false; d.len()];
    for (i, l) in d.iter().enumerate() {
        if l.0 != ' ' {
            near[i.saturating_sub(ctx)..(i + ctx + 1).min(d.len())].fill(true);
        }
    }
    let mut out = Vec::new();
    let mut gap = false;
    for (l, n) in d.iter().zip(near) {
        if n {
            if gap && !out.is_empty() {
                out.push(('~', "…".to_string()));
            }
            gap = false;
            out.push(l.clone());
        } else {
            gap = true;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lab {
        home: PathBuf,
        root: PathBuf,
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.home.parent().unwrap());
        }
    }

    impl Lab {
        fn new(name: &str) -> Lab {
            crypt::test_key();
            let t = fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("keeptty-undo-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&t);
            let (home, root) = (t.join("keeptty"), t.join("proj"));
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&root).unwrap();
            Lab { home, root }
        }
        fn open(&self) -> Store {
            Store::open(&self.home, &self.root).unwrap()
        }
        fn write(&self, p: &str, s: &str) {
            let f = self.root.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, s).unwrap();
        }
        fn read(&self, p: &str) -> Option<String> {
            fs::read_to_string(self.root.join(p)).ok()
        }
        fn rm(&self, p: &str) {
            let f = self.root.join(p);
            if f.is_dir() { fs::remove_dir_all(f).unwrap() } else { fs::remove_file(f).unwrap() }
        }
        fn begin(&self, uid: &str, fresh: bool) -> u64 {
            let who = Who { uid: uid.into(), pane: uid.len() as u32, agent: "claude".into(), prompt: format!("ask {uid}"), fresh, ..Default::default() };
            self.open().begin(&who, now_ms()).unwrap()
        }
        fn end(&self, uid: &str, touched: &[&str]) -> Option<TurnView> {
            let t: Vec<String> = touched.iter().map(|p| self.root.join(p).to_string_lossy().into_owned()).collect();
            self.open().end(uid, &t, false).unwrap()
        }
        fn turn(&self, uid: &str, f: impl FnOnce(&Lab)) -> TurnView {
            self.begin(uid, true);
            f(self);
            self.end(uid, &[]).expect("something changed")
        }
        /// Everything in the project: path, mode or kind, content.
        fn all(&self) -> Vec<(String, u32, Vec<u8>)> {
            fn go(root: &Path, d: &Path, out: &mut Vec<(String, u32, Vec<u8>)>) {
                for e in fs::read_dir(d).into_iter().flatten().flatten() {
                    let (p, m) = (e.path(), e.metadata().unwrap());
                    let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                    if m.is_dir() {
                        out.push((rel, 1, vec![]));
                        go(root, &p, out);
                    } else if m.is_symlink() {
                        out.push((rel, 2, fs::read_link(&p).unwrap().as_os_str().as_bytes().to_vec()));
                    } else {
                        out.push((rel, m.permissions().mode() & 0o777, fs::read(&p).unwrap()));
                    }
                }
            }
            let mut out = vec![];
            go(&self.root, &self.root, &mut out);
            out.sort();
            out
        }
    }

    fn all() -> Pick {
        Pick { paths: None, all: true }
    }

    #[test]
    fn a_destructive_turn_is_undone_and_redone_exactly() {
        let l = Lab::new("basic");
        l.write("src/a.ts", "one\ntwo\nthree\n");
        l.write("src/deep/er/b.ts", "b\n");
        l.write(".env.local", "KEY=not-a-real-secret-value\n");
        l.write(".gitignore", ".env.local\n");
        l.write("run.sh", "#!/bin/sh\n");
        fs::set_permissions(l.root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("src/a.ts", l.root.join("link")).unwrap();
        fs::create_dir(l.root.join("empty")).unwrap();
        l.write("node_modules/x/index.js", "x");
        let a = l.all();
        let t = l.turn("p", |l| {
            for p in ["src/deep", ".env.local", "run.sh", "link", "empty"] {
                l.rm(p);
            }
            l.write("src/a.ts", "one\n2\nthree\nfour\n");
            l.write("new/dir/c.ts", "c");
        });
        let b = l.all();
        assert_ne!(a, b);
        let got: Vec<(char, &str)> = t.files.iter().map(|f| (f.change, f.path.as_str())).collect();
        assert_eq!(got, [('D', ".env.local"), ('D', "empty"), ('D', "link"), ('A', "new/dir/c.ts"), ('D', "run.sh"), ('M', "src/a.ts"), ('D', "src/deep/er/b.ts")]);
        assert_eq!(t.files[5].lines, Some((2, 1)));
        assert!(t.files.iter().all(|f| f.pick && f.status == Status::Ready));
        let n = l.open().newest().unwrap().unwrap();
        let r = l.open().undo(n, false, &Pick::default()).unwrap();
        assert!(r.failed.is_empty() && r.left.is_empty(), "{r:?}");
        assert_eq!(l.all(), a, "exactly as before: contents, exec bit, link, empty folder, no leftovers");
        assert_eq!(l.open().newest().unwrap(), None);
        assert_eq!(l.open().view(10).unwrap().turns.last().unwrap().state(), "undone");
        let r = l.open().redo(&Pick::default()).unwrap().unwrap();
        assert!(r.failed.is_empty(), "{r:?}");
        assert_eq!(l.all(), b);
        assert!(l.open().redo(&Pick::default()).unwrap().is_none(), "nothing more to redo");
        assert_eq!(l.open().newest().unwrap(), Some(n), "after a redo it can be undone again");
    }

    /// Random edits, deletions, renames, links and folder swaps; undo and redo must both be
    /// exact every time, also several steps back.
    #[test]
    fn random_changes_go_back_exactly() {
        std::thread::scope(|s| {
            for i in 1..=4u64 {
                s.spawn(move || random_changes(i));
            }
        });
    }

    fn random_changes(which: u64) {
        let l = Lab::new(&format!("fuzz{which}"));
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15 ^ which.wrapping_mul(0xD134_2543_DE82_EF95);
        let mut rnd = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        const P: [&str; 12] = ["a", "b.txt", "d/a", "d/e", "d/e/a", "d/e/f/g", "x", "x/a", "x/y/z", "Ünï", "sp ace/q", "d.x"];
        let mut states = vec![];
        let mut steps = vec![];
        for round in 0..60 {
            let before = l.all();
            l.begin("p", true);
            for _ in 0..1 + rnd(6) {
                let p = l.root.join(P[rnd(P.len())]);
                let kill = |p: &Path| if p.is_dir() && !p.is_symlink() { let _ = fs::remove_dir_all(p); } else { let _ = fs::remove_file(p); };
                match rnd(8) {
                    0 | 1 => kill(&p),
                    2 => {
                        let to = l.root.join(P[rnd(P.len())]);
                        if !to.starts_with(&p) && !p.starts_with(&to) {
                            kill(&to);
                            let _ = fs::rename(&p, &to);
                        }
                    }
                    3 => {
                        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(if p.is_dir() { 0o755 } else { [0o644, 0o755, 0o600][rnd(3)] }));
                    }
                    k => {
                        for d in p.strip_prefix(&l.root).unwrap().ancestors().skip(1) {
                            let d = l.root.join(d);
                            if d.is_file() || d.is_symlink() {
                                let _ = fs::remove_file(d);
                            }
                        }
                        let _ = fs::create_dir_all(p.parent().unwrap());
                        kill(&p);
                        match k {
                            4 => drop(fs::create_dir(&p)),
                            5 => drop(std::os::unix::fs::symlink("nowhere", &p)),
                            _ => drop(fs::write(&p, format!("{} {round}", rnd(3)).repeat(rnd(4)))),
                        }
                    }
                }
            }
            let after = l.all();
            let Some(t) = l.end("p", &[]) else {
                assert_eq!(before, after, "round {round}: a change was missed");
                continue;
            };
            let r = l.open().undo(t.n, false, &all()).unwrap();
            assert!(r.failed.is_empty(), "round {round}: {r:?}");
            assert_eq!(l.all(), before, "round {round}: undo");
            let r = l.open().redo(&all()).unwrap().unwrap();
            assert!(r.failed.is_empty(), "round {round}: {r:?}");
            assert_eq!(l.all(), after, "round {round}: redo");
            states.push(before);
            steps.push(t.n);
        }
        assert!(steps.len() > 40);
        for i in [steps.len() - 3, steps.len() * 3 / 4, steps.len() / 2, steps.len() / 4, 0] {
            l.open().undo(steps[i], true, &all()).unwrap();
            assert_eq!(l.all(), states[i], "back to before step {}", steps[i]);
        }
    }

    #[test]
    fn later_edits_are_kept() {
        let l = Lab::new("later");
        l.write("a", "1");
        l.write("b", "1");
        let t1 = l.turn("p", |l| {
            l.write("a", "2");
            l.write("b", "2");
        });
        // The same size a moment later: noticed by content, not only by size and time.
        l.write("a", "3");
        let r = l.open().undo(t1.n, false, &Pick::default()).unwrap();
        assert_eq!((l.read("a").as_deref(), l.read("b").as_deref()), (Some("3"), Some("1")), "your later edit stays");
        assert_eq!(r.left.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["a"]);
        assert_eq!(l.open().newest().unwrap(), None, "what was left on purpose isn't offered again");
        l.open().undo(t1.n, false, &all()).unwrap();
        assert_eq!(l.read("a").as_deref(), Some("1"));
        l.open().redo(&Pick::default()).unwrap();
        assert_eq!(l.read("a").as_deref(), Some("3"), "even a forced undo loses nothing");
    }

    #[test]
    fn several_turns_and_your_edits_between() {
        let l = Lab::new("since");
        l.write("a", "1");
        l.write("mine", "1");
        let t1 = l.turn("p", |l| l.write("a", "2"));
        l.write("mine", "edited by me");
        let t2 = l.turn("p", |l| {
            l.write("a", "3");
            l.write("new", "n");
        });
        // Turn 1 alone: `a` changed again in turn 2.
        assert_eq!(l.open().undo(t1.n, false, &Pick::default()).unwrap().n, 0);
        let r = l.open().undo(t1.n, true, &Pick::default()).unwrap();
        assert_eq!(r.of, [t1.n, t2.n]);
        assert_eq!(l.read("a").as_deref(), Some("1"));
        assert_eq!(l.read("new"), None);
        assert_eq!(l.read("mine").as_deref(), Some("edited by me"), "files no turn changed are never touched");
        // One file only.
        l.open().redo(&all()).unwrap();
        let only = Pick { paths: Some([b"new".to_vec()].into()), all: false };
        l.open().undo(t2.n, false, &only).unwrap();
        assert_eq!((l.read("a").as_deref(), l.read("new")), (Some("3"), None));
    }

    #[test]
    fn two_agents_in_one_folder() {
        let l = Lab::new("two");
        l.write("a", "1");
        l.begin("p1", true);
        l.begin("p22", true);
        l.write("a", "edited by one");
        l.write("b", "made by two");
        l.write("c", "made by a command");
        let two = l.end("p22", &["b"]).unwrap();
        l.write("late", "after the other finished");
        let one = l.end("p1", &["a"]).unwrap();
        let picks = |t: &TurnView| t.files.iter().filter(|f| f.pick).map(|f| f.path.clone()).collect::<Vec<_>>();
        assert_eq!(one.files.len(), 4);
        assert!(!one.notes.is_empty() && one.notes[0].contains("same time"), "{:?}", one.notes);
        assert_eq!(picks(&one), ["a", "late"], "only what is certainly this agent's");
        assert_eq!(picks(&two), ["b"]);
        l.open().undo(one.n, false, &Pick::default()).unwrap();
        assert_eq!((l.read("a").as_deref(), l.read("b").as_deref(), l.read("c").as_deref()), (Some("1"), Some("made by two"), Some("made by a command")));
    }

    #[test]
    fn unsaved_files_are_never_lost() {
        let l = Lab::new("big");
        l.write("small", "s");
        l.write("big", &"x".repeat(5000));
        l.write("node_modules/m/i.js", "m");
        {
            let mut s = l.open();
            s.meta.limit = 1000;
            s.prime().unwrap();
        }
        let t = l.turn("p", |l| {
            l.rm("node_modules");
            l.write("big", &"y".repeat(6000));
            l.write("small", &"z".repeat(7000));
            l.write("other-big", &"w".repeat(8000));
            l.write("d/ok", "ok");
        });
        assert!(t.files.iter().filter(|f| f.path != "d/ok").all(|f| f.status == Status::Unsaved && !f.pick), "{:?}", t.files);
        let r = l.open().undo(t.n, false, &all()).unwrap();
        assert_eq!(r.removed, ["d/ok"]);
        assert_eq!(l.read("big").unwrap().len(), 6000);
        assert_eq!(l.read("small").unwrap().len(), 7000, "no copy of the present content, so it stays");
        assert_eq!(l.read("other-big").unwrap().len(), 8000);
        assert!(r.left.iter().any(|x| x.0 == "node_modules" && x.1.contains("reinstall")), "{r:?}");
        assert_eq!(l.open().view(5).unwrap().left_out, 3);
    }

    #[test]
    fn a_link_never_leads_out_of_the_project() {
        let l = Lab::new("link");
        let out = l.home.parent().unwrap().join("outside");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("a"), "outside").unwrap();
        l.write("d/a", "inside");
        let t = l.turn("p", |l| {
            l.rm("d");
            std::os::unix::fs::symlink(&out, l.root.join("d")).unwrap();
        });
        // Keep the link on purpose: `d/a` must not be written through it.
        let r = l.open().undo(t.n, false, &Pick { paths: Some([b"d/a".to_vec()].into()), all: true }).unwrap();
        assert_eq!(fs::read_to_string(out.join("a")).unwrap(), "outside");
        // Named `d/a` only, so the link stays and the file is reported.
        assert_eq!(r.failed.len(), 1, "{r:?}");
        l.open().undo(t.n, false, &all()).unwrap();
        assert_eq!(l.read("d/a").as_deref(), Some("inside"));
        assert!(!l.root.join("d").is_symlink());
        assert_eq!(fs::read_to_string(out.join("a")).unwrap(), "outside");
    }

    #[test]
    fn the_whole_project_deleted() {
        let l = Lab::new("gone");
        l.write("a/b", "x");
        l.write("c", "y");
        let a = l.all();
        let t = l.turn("p", |l| fs::remove_dir_all(&l.root).unwrap());
        assert_eq!(t.files.len(), 2);
        l.open().undo(t.n, false, &Pick::default()).unwrap();
        assert_eq!(l.all(), a);
    }

    #[test]
    fn an_agent_that_goes_on_by_itself_continues_its_turn() {
        let l = Lab::new("cont");
        l.write("a", "1");
        let t1 = l.turn("p", |l| l.write("a", "2"));
        assert_eq!(l.begin("p", false), t1.n, "no new request: the same turn");
        assert_eq!(l.begin("p", false), t1.n, "already running");
        l.write("a", "3");
        l.end("p", &[]).unwrap();
        l.open().undo(t1.n, false, &Pick::default()).unwrap();
        assert_eq!(l.read("a").as_deref(), Some("1"));
        // Something changed in between: not the same turn.
        assert_ne!(l.begin("p", false), t1.n);
        assert!(l.end("p", &[]).is_none(), "a turn that changed nothing leaves no step");
        // Interrupted without an end: the next request closes it.
        let n = l.begin("p", true);
        l.write("a", "4");
        assert_ne!(l.begin("p", true), n);
        let v = l.open().view(10).unwrap();
        assert!(v.turns.iter().any(|t| t.n == n && t.end.is_some() && t.files.len() == 1));
    }

    #[test]
    fn what_changes_between_turns_is_a_step_of_its_own() {
        let l = Lab::new("between");
        for f in ["a", "cart/x", "cart/y", "mine"] {
            l.write(f, "1");
        }
        let t1 = l.turn("p", |l| l.write("a", "2"));
        // The next turn starts a command in the background and ends; the command goes on.
        let t2 = l.begin("p", true);
        assert!(l.open().end_with("p", &[], &["node late.mjs".into()], false).unwrap().is_none());
        l.rm("cart");
        l.write("late", "x");
        let start = l.all();
        let v = l.open().view(10).unwrap().turns;
        let (b, t) = (&v[0], &v[1]);
        assert_eq!((b.kind.as_str(), t.n), (BETWEEN, t1.n));
        assert_ne!(b.n, t2);
        assert_eq!(b.files.iter().map(|f| (f.change, f.path.as_str())).collect::<Vec<_>>(), [('D', "cart/x"), ('D', "cart/y"), ('A', "late")]);
        assert!(b.notes[0].contains("your own edits") && b.notes[0].contains("`node late.mjs`, which claude in %1 left running"), "{:?}", b.notes);
        // It grows while nothing else happens, and stays one step.
        l.write("mine", "2");
        let v = l.open().view(10).unwrap().turns;
        assert_eq!((v.len(), v[0].n, v[0].files.len()), (2, b.n, 4));
        // Never picked by itself: plain undo means the agent's turn, and so does "since".
        assert_eq!(l.open().newest().unwrap(), Some(t1.n));
        l.open().undo(t1.n, true, &Pick::default()).unwrap();
        assert_eq!((l.read("a").as_deref(), l.read("cart/x"), l.read("mine").as_deref()), (Some("1"), None, Some("2")));
        assert_eq!(l.open().newest().unwrap(), None);
        // Named, it goes back; and that can be redone.
        let only = Pick { paths: Some([b"cart".to_vec(), b"late".to_vec()].into()), all: false };
        let r = l.open().undo(b.n, false, &only).unwrap();
        assert_eq!((r.put_back.len(), r.removed.len()), (2, 1));
        assert_eq!((l.read("cart/x").as_deref(), l.read("late"), l.read("mine").as_deref()), (Some("1"), None, Some("2")));
        l.open().redo(&Pick::default()).unwrap();
        l.open().redo(&Pick::default()).unwrap();
        l.write("mine", "1");
        assert_eq!(l.all(), start);
    }

    #[test]
    fn an_undone_step_isnt_meant_when_something_else_did_the_same_later() {
        let l = Lab::new("again");
        l.write("a", "old");
        l.write("b", "1");
        let t1 = l.turn("p", |l| {
            l.rm("a");
            l.write("b", "2");
        });
        // Partly undone: plain undo still means the rest of it.
        let only = Pick { paths: Some([b"a".to_vec()].into()), all: false };
        l.open().undo(t1.n, false, &only).unwrap();
        assert_eq!(l.open().newest().unwrap(), Some(t1.n));
        l.open().undo(t1.n, false, &Pick::default()).unwrap();
        assert_eq!(l.open().newest().unwrap(), None);
        l.write("a", "newer, by me");
        l.open().view(1).unwrap();
        l.turn("q", |l| l.write("c", "x"));
        l.rm("a"); // by nobody's turn
        assert_ne!(l.open().newest().unwrap(), Some(t1.n));
        let t = l.open().newest().unwrap().unwrap();
        l.open().undo(t, false, &Pick::default()).unwrap();
        assert_eq!(l.open().newest().unwrap(), None, "the old version of `a` must not come back by itself");
        // Redone, it counts again.
        l.open().redo(&Pick::default()).unwrap();
        assert_eq!(l.open().newest().unwrap(), Some(t));
    }

    #[test]
    fn between_turns_only_when_no_agent_is_in_one() {
        let l = Lab::new("between2");
        l.write("a", "1");
        l.begin("p", true);
        l.write("a", "2");
        assert_eq!(l.open().view(10).unwrap().turns.len(), 1, "a running turn holds its own changes");
        l.begin("q", true);
        l.end("p", &[]).unwrap();
        l.write("a", "3");
        assert!(l.open().view(10).unwrap().turns.iter().all(|t| t.kind == "turn"), "q is still at work");
        l.end("q", &[]).unwrap();
        // Changed and changed back: nothing to show.
        l.write("a", "4");
        assert_eq!(l.open().view(10).unwrap().turns[0].kind, BETWEEN);
        l.write("a", "3");
        assert!(l.open().view(10).unwrap().turns.iter().all(|t| t.kind == "turn"));
        // The next turn holds only its own change, and tidying up keeps what is needed.
        l.write("a", "5");
        l.write("b", "mine");
        l.open().prune(7).unwrap();
        let t = l.turn("p", |l| l.write("a", "6"));
        assert_eq!(t.files.len(), 1);
        let v = l.open().view(10).unwrap().turns;
        assert_eq!((v[1].kind.as_str(), v[1].files.len()), (BETWEEN, 2));
        l.open().undo(t.n, false, &Pick::default()).unwrap();
        l.open().undo(v[1].n, false, &Pick::default()).unwrap();
        assert_eq!((l.read("a").as_deref(), l.read("b")), (Some("3"), None));
    }

    #[test]
    fn a_quiet_agent_that_reports_nothing() {
        let l = Lab::new("quiet");
        l.write("a", "1");
        let who = |fresh| Who { uid: "p".into(), agent: "codex".into(), fresh, guess: true, ..Default::default() };
        let n = l.open().begin(&who(true), now_ms()).unwrap();
        // Quiet for a while in the middle of a slow command: looks finished, nothing changed.
        assert!(l.open().end("p", &[], true).unwrap().is_none());
        l.rm("a");
        assert_eq!(l.open().begin(&who(false), now_ms()).unwrap(), n, "it goes on, from the copy before the command");
        assert_eq!(l.open().end("p", &[], true).unwrap().unwrap().files.len(), 1);
        l.open().undo(n, false, &Pick::default()).unwrap();
        assert_eq!(l.read("a").as_deref(), Some("1"));
        // Not across an undo, and a turn that never changed anything is dropped.
        let n2 = l.open().begin(&who(false), now_ms()).unwrap();
        assert_ne!(n2, n);
        assert!(l.open().end("p", &[], true).unwrap().is_none());
        l.open().begin(&who(true), now_ms()).unwrap();
        assert!(l.open().turns().iter().all(|t| t.n != n2));
    }

    #[test]
    fn a_file_renamed_only_in_case() {
        let l = Lab::new("case");
        l.write("Button.tsx", "x");
        let a = l.all();
        let t = l.turn("p", |l| fs::rename(l.root.join("Button.tsx"), l.root.join("button.tsx")).unwrap());
        assert_eq!(t.files.len(), 2);
        let r = l.open().undo(t.n, false, &Pick::default()).unwrap();
        assert!(r.failed.is_empty(), "{r:?}");
        assert_eq!(l.all(), a);
    }

    #[test]
    fn a_point_you_saved() {
        let l = Lab::new("save");
        l.write("a", "1");
        let n = l.open().save("before I try it").unwrap();
        l.write("a", "2");
        l.turn("p", |l| l.write("b", "agent"));
        l.write("a", "3");
        let r = l.open().undo(n, true, &all()).unwrap();
        assert!(r.failed.is_empty());
        assert_eq!((l.read("a").as_deref(), l.read("b")), (Some("1"), None));
    }

    #[test]
    fn copies_are_encrypted_and_tidied() {
        let l = Lab::new("store");
        l.write(".env", "TOKEN=marker-4711-secret\n");
        l.write("a", "marker-4711 v1");
        let t = l.turn("p", |l| l.write("a", "marker-4711 v2"));
        let mut files = vec![];
        let mut dirs = vec![l.home.join("undo")];
        while let Some(d) = dirs.pop() {
            assert_eq!(fs::metadata(&d).unwrap().permissions().mode() & 0o77, 0, "{} is private", d.display());
            for e in fs::read_dir(d).unwrap().flatten() {
                if e.path().is_dir() { dirs.push(e.path()) } else { files.push(e.path()) }
            }
        }
        let plain = sha(&[b"TOKEN=marker-4711-secret\n"]);
        for f in &files {
            let b = fs::read(f).unwrap();
            assert!(!b.windows(11).any(|w| w == b"marker-4711"), "{}", f.display());
            assert_eq!(fs::metadata(f).unwrap().permissions().mode() & 0o77, 0, "{} is private", f.display());
            let name = f.to_string_lossy();
            assert!(!name.contains(&hex(&plain)[2..]), "names don't reveal contents");
        }
        // Old steps go, and with them the copies only they needed.
        let count = |l: &Lab| fs::read_dir(project_dir(&l.home, &l.root).join("objects")).unwrap().flatten().map(|d| fs::read_dir(d.path()).unwrap().count()).sum::<usize>();
        let before = count(&l);
        l.open().prune(1).unwrap();
        assert_eq!((count(&l), l.open().turns().len()), (before, 1), "recent steps stay whole");
        l.open().undo(t.n, false, &Pick::default()).unwrap();
        assert_eq!(l.read("a").as_deref(), Some("marker-4711 v1"));
        std::thread::sleep(std::time::Duration::from_millis(5));
        l.open().prune(0).unwrap();
        assert_eq!(l.open().turns().len(), 0);
        assert_eq!(count(&l), 3, "the folder, .env and a as they are now");
        l.write("a", "after tidying");
        l.turn("p", |l| l.rm("a"));
        let n = l.open().newest().unwrap().unwrap();
        l.open().undo(n, false, &Pick::default()).unwrap();
        assert_eq!(l.read("a").as_deref(), Some("after tidying"));
        // Over the disk limit: the oldest steps go first, then the whole copy.
        assert!(!projects(&l.home).is_empty());
        enforce(&l.home, 0, 7);
        assert!(l.open().turns().len() <= 1);
        l.open().forget().unwrap();
        assert!(!exists(&l.home, &l.root));
    }

    #[test]
    fn a_damaged_copy_stops_before_touching_anything() {
        let l = Lab::new("damage");
        l.write("a", "aaa");
        l.write("b", "bbb");
        let t = l.turn("p", |l| {
            l.rm("a");
            l.rm("b");
        });
        let s = l.open();
        let h = sha(&[&s.salt, b"bbb"]);
        let p = s.object(&h);
        drop(s);
        let mut d = fs::read(&p).unwrap();
        let n = d.len();
        d[n - 1] ^= 1;
        fs::write(&p, d).unwrap();
        let e = l.open().undo(t.n, false, &Pick::default()).unwrap_err();
        assert!(format!("{e:#}").contains("nothing was changed: b"), "{e:#}");
        assert!(l.all().is_empty(), "all or nothing");
        l.open().undo(t.n, false, &Pick { paths: Some([b"a".to_vec()].into()), all: false }).unwrap();
        assert_eq!(l.read("a").as_deref(), Some("aaa"));
    }

    #[test]
    fn which_folder() {
        let h = Path::new("/Users/me");
        for (p, git, wide) in [
            ("/", false, true),
            ("/Users", false, true),
            ("/Users/me", true, true),
            ("/Users/me/Documents", false, true),
            ("/Users/me/Documents", true, false),
            ("/Users/me/Documents/app", false, false),
            ("/Users/me/code", false, false),
            ("/private/tmp", false, true),
            ("/private/tmp/x", false, false),
        ] {
            assert_eq!(too_wide(Path::new(p), h, git), wide, "{p}");
        }
        let l = Lab::new("root");
        fs::create_dir_all(l.root.join(".git")).unwrap();
        fs::create_dir_all(l.root.join("a/b")).unwrap();
        assert_eq!(root_of(&l.root.join("a/b")).unwrap(), l.root);
        // Another agent's worktree inside the repository isn't part of this project.
        l.write("wt/.git", "gitdir: /x/.git/worktrees/wt\n");
        l.write("wt/f", "other");
        l.write("sub/.git", "gitdir: ../.git/modules/sub\n");
        l.write("sub/f", "submodule");
        let mut s = l.open();
        let t = s.scan().unwrap();
        assert!(s.at(&t, b"wt/f").unwrap().is_none());
        assert!(s.at(&t, b"sub/f").unwrap().is_some());
        drop(s);
        // A full clone isn't either; but its loss is reported.
        l.write("clone/.git/HEAD", "ref: refs/heads/main\n");
        l.write("clone/f", "downloaded");
        let t = l.turn("p", |l| l.rm("clone"));
        assert_eq!(t.files.iter().map(|f| (f.path.as_str(), f.status)).collect::<Vec<_>>(), [("clone", Status::Unsaved)]);
        assert_eq!(root_of(&l.root.join("wt")).unwrap(), l.root.join("wt"));
    }

    #[test]
    fn line_diffs() {
        let d = |a: &str, b: &str| line_diff(a, b).iter().map(|(c, l)| format!("{c}{l}")).collect::<Vec<_>>().join("|");
        assert_eq!(d("a\nb\nc", "a\nx\nc\nd"), " a|-b|+x| c|+d");
        assert_eq!(d("", "a"), "+a");
        assert_eq!(d("a", ""), "-a");
        assert_eq!(d("a\nb", "a\nb"), " a| b");
        // Any two texts: the kept and removed lines are the old text, the kept and added the new.
        let mut s = 7u64;
        for _ in 0..300 {
            let mut text = || {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let n = (s >> 33) % 40;
                (0..n).map(|i| ((s >> (i % 50)) % 5).to_string()).collect::<Vec<_>>().join("\n")
            };
            let (a, b) = (text(), text());
            let r = line_diff(&a, &b);
            let side = |c: char| r.iter().filter(|l| l.0 == ' ' || l.0 == c).map(|l| l.1.as_str()).collect::<Vec<_>>().join("\n");
            assert_eq!((side('-'), side('+')), (a, b));
        }
        let big = |p: &str| (0..5000).map(|i| format!("{p}{i}")).collect::<Vec<_>>().join("\n");
        assert_eq!(line_diff(&big("a"), &big("b")).len(), 10_000);
    }
}
