// End-to-end test of M6: the config file, `keeptty up`, history encrypted at rest with secrets
// scrubbed, per-pane "history off", keeptty as an MCP server, passthrough attach, and live
// upgrade. Isolated temp HOME, KEEPTTY_HOME and config; no network, no API calls ($0).
//
//   node e2e/m6.mjs            (after `cargo build --release`)
//
// Checks:
//  1. config.toml: a C-a prefix, a custom key binding, `keeptty config check|reload`
//  2. encryption: state, journals and history segments hold no plaintext; search still works
//  3. secrets (a GitHub-token-shaped string) are masked in history and search; the screen keeps them
//  4. `keeptty history off`: nothing from that pane is archived or searchable
//  5. `keeptty up`: windows, layouts, commands and a git worktree from keeptty.toml; running it twice is fine
//  6. MCP over stdio: initialize, tools, list/read/wait/send/run, permissions, prefix S
//  7. passthrough attach: the pane alone, native scrollback, keys through, prefix d detaches
//  8. live upgrade: same process, same shells, a running loop and a full-screen program carry on,
//     attached windows (normal and passthrough) reconnect by themselves, and nothing typed
//     meanwhile is lost; an upgrade that can't start changes nothing
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { openWindow } from './window.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const OUT = path.join(HERE, 'out');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
function check(name, ok, detail = '') {
  results.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`);
}

const base = process.env.KEEPTTY_E2E_DIR || fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-m6-'));
const T = fs.realpathSync(base);
const HOME = path.join(T, 'home');
const PROJ = path.join(T, 'proj');
for (const d of [HOME, PROJ, OUT]) fs.mkdirSync(d, { recursive: true });
const sysPath = `${path.dirname(process.execPath)}:/usr/bin:/bin:/usr/sbin:/sbin`;
fs.writeFileSync(path.join(HOME, '.zshrc'), `export PATH="${sysPath}"\nPS1='$ '\nunsetopt PROMPT_SP\nbindkey -e\n`);
const CONFIG = path.join(T, 'config.toml');
const env = {
  HOME,
  ZDOTDIR: HOME,
  SHELL: '/bin/zsh',
  PATH: sysPath,
  TERM: 'xterm-256color',
  LANG: 'en_US.UTF-8',
  KEEPTTY_HOME: path.join(T, 'keeptty'),
  KEEPTTY_CONFIG: CONFIG,
  KEEPTTY_NO_NOTIFY: '1',
  KEEPTTY_NO_CAFFEINATE: '1',
  KEEPTTY_NO_PBCOPY: '1',
  KEEPTTY_CHECKPOINT_SECS: '2',
  KEEPTTY_USAGE: '0',
};
const run = (args, opts = {}) => spawnSync(BIN, args, { env, encoding: 'utf8', timeout: 30000, cwd: T, ...opts });
const keeptty = (...args) => execFileSync(BIN, args, { env, encoding: 'utf8', timeout: 30000, cwd: T }).trim();
const state = () => JSON.parse(keeptty('json'));
const capture = (id) => keeptty('capture', '-t', id);
const CA = '\x01';
const REDACT = [];
const PH = env.KEEPTTY_HOME;

async function waitFor(pred, ms = 8000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    try {
      const v = pred();
      if (v) return v;
    } catch {}
    await sleep(150);
  }
  try {
    return pred();
  } catch {
    return false;
  }
}
function filesUnder(dir) {
  if (!fs.existsSync(dir)) return [];
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((e) => (e.isDirectory() ? filesUnder(path.join(dir, e.name)) : [path.join(dir, e.name)]));
}
const holds = (file, needle) => {
  try {
    return fs.readFileSync(file).includes(Buffer.from(needle));
  } catch {
    return false;
  }
};
const paneIds = (s) => Object.keys(s.panes).map((k) => `%${k}`);

// A minimal MCP client over stdio.
function mcpClient(callerPane) {
  const proc = spawn(BIN, ['mcp'], { env: { ...env, KEEPTTY_PANE: callerPane }, cwd: T });
  let buf = '';
  const waiting = new Map();
  proc.stdout.on('data', (d) => {
    buf += d;
    let i;
    while ((i = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, i);
      buf = buf.slice(i + 1);
      if (!line.trim()) continue;
      const m = JSON.parse(line);
      waiting.get(m.id)?.(m);
      waiting.delete(m.id);
    }
  });
  let next = 1;
  const send = (method, params) =>
    new Promise((resolve, reject) => {
      const id = next++;
      waiting.set(id, resolve);
      proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
      setTimeout(() => reject(new Error(`no reply to ${method}`)), 60000);
    });
  const notify = (method) => proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', method }) + '\n');
  const call = async (name, args = {}) => {
    const r = await send('tools/call', { name, arguments: args });
    return { text: r.result?.content?.[0]?.text ?? '', isError: r.result?.isError, raw: r };
  };
  return { proc, send, notify, call, close: () => proc.stdin.end() };
}

let w, pt;
/** Types numbers without a pause into `cat > file` while keeptty is upgraded three times. */
async function typeThrough(win, file, next) {
  win.proc.write(`cat > ${file}\r`);
  await waitFor(() => fs.existsSync(file));
  let n = 0;
  let stop = false;
  const typing = (async () => {
    while (!stop) {
      n++;
      win.proc.write(n % 20 ? `${n} ` : `${n}\r`);
      await sleep(4);
    }
    win.proc.write('\r\x04');
  })();
  for (let i = 0; i < 3; i++) {
    await new Promise((r) => spawn(BIN, ['upgrade', '--to', next], { env, stdio: 'ignore' }).on('close', r));
    await sleep(200);
  }
  stop = true;
  await typing;
  const words = () => fs.readFileSync(file, 'utf8').split(/\s+/).filter(Boolean);
  const all = Array.from({ length: n }, (_, i) => String(i + 1)).join(' ');
  const ok = await waitFor(() => words().join(' ') === all, 6000);
  return { ok, detail: `${n} numbers typed, ${words().length} arrived` };
}

try {
  // ---- 1. config ----
  fs.writeFileSync(CONFIG, 'prefix = "C-a"\nscrollback = 5000\n\n[bind]\ng = "split -t {pane} -- echo bound-key-ran"\n');
  const cc = run(['config', 'check']);
  check('`keeptty config check` accepts a valid file', cc.status === 0 && /ok/.test(cc.stdout), cc.stdout.trim());
  const BAD = path.join(T, 'bad.toml');
  fs.writeFileSync(BAD, 'prefix = "Hyper-Q"\nnot_a_setting = 1\n');
  const bad = run(['config', 'check'], { env: { ...env, KEEPTTY_CONFIG: BAD } });
  check('`keeptty config check` rejects a bad file and says why', bad.status !== 0 && /(prefix|not_a_setting|unknown)/i.test(bad.stdout + bad.stderr), (bad.stdout + bad.stderr).trim().split('\n')[0]);

  w = openWindow({ cols: 140, rows: 40, env, cwd: HOME, command: BIN, args: ['attach'] });
  check('keeptty starts and draws a shell', await w.waitFor(/\$ /));
  check('the status bar shows the configured prefix (C-a)', await w.waitFor(/C-a \? help|C-a: /), (w.text().match(/C-a[^\n]{0,30}/) || [''])[0]);
  let s = state();
  const P1 = `%${s.sessions[0].windows[0].panes[0]}`;
  check('`keeptty json` reports the config file and prefix', s.config && s.config.prefix === 'C-a' && !s.config.error, JSON.stringify(s.config?.prefix));
  w.proc.write(`${CA}g`);
  s = await waitFor(() => {
    const st = state();
    return Object.keys(st.panes).length === 2 ? st : null;
  });
  const P2 = s ? paneIds(s).find((p) => p !== P1) : null;
  check('a [bind] key runs its command (prefix g split a pane)', P2 && (await waitFor(() => /^bound-key-ran$/m.test(capture(P2)))), P2 || 'no new pane');
  fs.writeFileSync(CONFIG, 'prefix = "C-a"\nscrollback = 5000\n\n[bind]\ng = "split -t {pane} -- echo bound-key-ran"\n\n[mcp]\nread = ["dev-server"]\n');
  const rl = run(['config', 'reload']);
  check('`keeptty config reload` applies changes to the running server', rl.status === 0, rl.stdout.trim().split('\n')[0]);

  // ---- 2. encryption at rest ----
  w.proc.write(`${CA}o`); // back to the first pane
  await sleep(300);
  keeptty('send', '-t', P1, '-l', 'echo enc-marker-$((6*7))');
  keeptty('send', '-t', P1, 'Enter');
  await waitFor(() => /^enc-marker-42$/m.test(capture(P1)));
  // Enough output to roll the journal over into history segments.
  keeptty('send', '-t', P1, '-l', 'for i in $(seq 1 120); do echo "filler row $i"; done');
  keeptty('send', '-t', P1, 'Enter');
  await sleep(3500);
  keeptty('send', '-t', P1, '-l', 'echo after-roll');
  keeptty('send', '-t', P1, 'Enter');
  keeptty('save');
  const segs = await waitFor(() => {
    const f = filesUnder(path.join(PH, 'history')).filter((x) => x.endsWith('.seg.zst'));
    return f.length ? f : null;
  }, 10000);
  const all = filesUnder(PH);
  const leaks = all.filter((f) => holds(f, 'enc-marker-42'));
  check('history segments were written', segs && segs.length > 0, `${segs ? segs.length : 0} segments`);
  check('no file under KEEPTTY_HOME holds the plaintext (journals, checkpoints, history, state)', leaks.length === 0, leaks.map((f) => path.relative(PH, f)).join(', ') || `${all.length} files checked`);
  const head = (f) => fs.readFileSync(f).subarray(0, 5).toString();
  const whole = all.filter((f) => /(state\.json|\.ckpt\.zst|\.seg\.zst|\.txt\.zst|meta\.json)$/.test(f));
  const recs = all.filter((f) => /\.(jnl|key)$/.test(f) && !f.endsWith('history.key') && fs.statSync(f).size > 0);
  const unsealed = [...whole.filter((f) => head(f) !== 'PMXE1'), ...recs.filter((f) => !holds(f, 'PMXE1'))];
  check('state, checkpoints, history and journal records are all sealed (PMXE1)', unsealed.length === 0 && whole.length >= 4 && recs.length > 0, unsealed.map((f) => path.relative(PH, f)).join(', ') || `${whole.length} files + ${recs.length} journals`);
  const keyFile = path.join(PH, 'history.key');
  const mode = fs.existsSync(keyFile) ? (fs.statSync(keyFile).mode & 0o777).toString(8) : 'none';
  s = state();
  check('the key is in a 0600 file here (the Keychain is used only for your real ~/.keeptty)', mode === '600' && s.encrypted === true && /file/.test(s.history_key), `${mode} · ${s.history_key}`);
  const dec = run(['__decrypt', path.join(PH, 'state.json')]);
  let decOk = false;
  try {
    decOk = !!JSON.parse(dec.stdout).sessions;
  } catch {}
  check('`keeptty __decrypt` opens a sealed file', decOk);
  const se = run(['search', 'enc-marker-42']);
  check('`keeptty search` still finds encrypted history', se.status === 0 && /enc-marker-42/.test(se.stdout), se.stdout.split('\n')[0]);

  // ---- 3. secrets scrubbed ----
  // Built by the shell so the typed command line doesn't contain the token itself.
  keeptty('send', '-t', P1, '-l', "echo tok-line ghp_$(printf 'a1b2%.0s' 1 2 3 4 5 6 7 8 9)");
  keeptty('send', '-t', P1, 'Enter');
  const TOKEN = 'ghp_' + 'a1b2'.repeat(9);
  check('the live screen still shows the token (you see what you ran)', await waitFor(() => capture(P1).includes(TOKEN)));
  const sl = run(['search', 'tok-line']);
  check('search shows the line with the token masked', sl.status === 0 && /tok-line \[secret\]\*+/.test(sl.stdout) && !sl.stdout.includes(TOKEN), (sl.stdout.match(/tok-line[^\n]*/) || [''])[0].slice(0, 60));
  await sleep(3000);
  keeptty('send', '-t', P1, '-l', 'echo roll-again');
  keeptty('send', '-t', P1, 'Enter');
  await sleep(1500);
  const sl2 = run(['search', 'a1b2a1b2']);
  const tokFiles = filesUnder(path.join(PH, 'history')).filter((f) => holds(f, TOKEN));
  check('the token itself is not searchable and not in the archive', sl2.status === 1 && tokFiles.length === 0, `search exit ${sl2.status}`);

  // ---- 4. history off ----
  const ho = run(['history', 'off', '-t', P2]);
  check('`keeptty history off -t` turns a pane\'s history off', ho.status === 0 && state().panes[P2.slice(1)].no_history === true, ho.stdout.trim().slice(0, 70));
  keeptty('send', '-t', P2, '-l', 'echo private-marker-$((5*5))');
  keeptty('send', '-t', P2, 'Enter');
  await waitFor(() => /^private-marker-25$/m.test(capture(P2)));
  await sleep(3500);
  keeptty('send', '-t', P2, '-l', 'echo more');
  keeptty('send', '-t', P2, 'Enter');
  await sleep(1500);
  const sp = run(['search', 'private-marker-25']);
  check('nothing from that pane is searchable', sp.status === 1, `exit ${sp.status}`);
  check('nothing from that pane is in the archive', !filesUnder(path.join(PH, 'history')).some((f) => holds(f, 'private-marker-25')));

  // ---- 5. keeptty up ----
  const git = (...a) => execFileSync('git', ['-c', 'user.name=keeptty-test', '-c', 'user.email=test@example.invalid', ...a], { cwd: PROJ, env: { ...env, GIT_CONFIG_GLOBAL: '/dev/null', GIT_CONFIG_NOSYSTEM: '1' }, encoding: 'utf8' });
  git('init', '-q', '-b', 'main');
  fs.writeFileSync(path.join(PROJ, 'README'), 'hello\n');
  git('add', 'README');
  git('commit', '-q', '-m', 'init');
  fs.writeFileSync(
    path.join(PROJ, 'keeptty.toml'),
    `session = "proj"

[[window]]
name = "dev-server"
layout = "even-horizontal"
panes = [
  { run = "echo server-up-marker" },
  { run = "echo tests-marker" },
]

[[window]]
name = "work"
panes = [
  { worktree = "feature-x", run = "git branch --show-current", focus = true },
]
`,
  );
  const up = run(['up', '-d'], { cwd: PROJ, env: { ...env, GIT_CONFIG_GLOBAL: '/dev/null', GIT_CONFIG_NOSYSTEM: '1' } });
  s = state();
  const proj = s.sessions.find((x) => x.name === 'proj');
  check('`keeptty up` builds the session from keeptty.toml', up.status === 0 && proj && proj.windows.length === 2, (up.stdout + up.stderr).trim().split('\n')[0]);
  check('windows get their names and pane counts', proj && proj.windows[0].name === 'dev-server' && proj.windows[0].panes.length === 2 && proj.windows[1].name === 'work', proj ? proj.windows.map((x) => `${x.name}:${x.panes.length}`).join(' ') : '');
  const devPanes = proj ? proj.windows[0].panes.map((n) => `%${n}`) : [];
  check('each pane runs its command', devPanes.length === 2 && (await waitFor(() => /^server-up-marker$/m.test(capture(devPanes[0])) && /^tests-marker$/m.test(capture(devPanes[1])))));
  const wt = path.join(PROJ, '.keeptty', 'worktrees', 'feature-x');
  const workPane = proj ? `%${proj.windows[1].panes[0]}` : '%0';
  check('a worktree pane gets its own git worktree on its own branch', fs.existsSync(wt) && (await waitFor(() => /^feature-x$/m.test(capture(workPane)))), path.relative(PROJ, wt));
  check('focus = true makes that window the active one', proj && proj.active === 1);
  const up2 = run(['up', '-d'], { cwd: PROJ });
  check('running `keeptty up` again leaves the session as it is', up2.status === 0 && /already up/.test(up2.stdout) && state().sessions.find((x) => x.name === 'proj').windows.length === 2, up2.stdout.trim());

  // ---- 6. MCP ----
  const m = mcpClient(P1);
  const init = await m.send('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'e2e', version: '1' } });
  m.notify('notifications/initialized');
  check('MCP initialize answers with the asked protocol version and tools', init.result?.protocolVersion === '2025-06-18' && init.result?.capabilities?.tools && init.result?.serverInfo?.name === 'keeptty');
  const tl = await m.send('tools/list', {});
  const names = (tl.result?.tools || []).map((t) => t.name).sort().join(',');
  check('tools/list offers the five tools', names === 'list_panes,read_pane,run_command,send_keys,wait_for', names);
  let r = await m.call('list_panes');
  check('list_panes marks the caller and what it may read', new RegExp(`^${P1} .* you$`, 'm').test(r.text) && new RegExp(`^${P2} .* not shared$`, 'm').test(r.text), r.text.split('\n').length + ' panes');
  check('a [mcp] read pattern shares matching panes (window "dev-server")', new RegExp(`^${devPanes[0]} .* read$`, 'm').test(r.text));
  r = await m.call('read_pane', { pane: devPanes[0], lines: 20 });
  check('read_pane reads a pane shared by the config', !r.isError && /server-up-marker/.test(r.text));
  r = await m.call('read_pane', { pane: P2 });
  check('read_pane on an unshared pane is refused and says how to share', r.isError && r.text.includes(`keeptty share -t ${P2}`), r.text.slice(0, 80));
  keeptty('share', '-t', P2);
  r = await m.call('read_pane', { pane: P2, lines: 50 });
  check('after `keeptty share` the agent can read it', !r.isError && /private-marker-25/.test(r.text));
  r = await m.call('send_keys', { pane: P2, text: 'echo nope' });
  check('send_keys needs a --write share', r.isError && /--write/.test(r.text));
  keeptty('share', '-t', P2, '--write');
  r = await m.call('send_keys', { pane: P2, text: 'echo typed-by-agent-$((3*3))' });
  check('send_keys types into a pane shared --write', !r.isError && (await waitFor(() => /^typed-by-agent-9$/m.test(capture(P2)))));
  const waitP = m.call('wait_for', { pane: P2, text: 'late-marker-1-done', timeout_secs: 15 });
  await sleep(300);
  keeptty('send', '-t', P2, '-l', 'sleep 1; echo late-marker-$((1))-done');
  keeptty('send', '-t', P2, 'Enter');
  r = await waitP;
  check('wait_for returns when new output matches', !r.isError && /appeared/.test(r.text) && /late-marker-1-done/.test(r.text), r.text.split('\n')[0]);
  r = await m.call('wait_for', { pane: P2, text: 'never-printed-xyz', timeout_secs: 1 });
  check('wait_for times out politely', !r.isError && /timed out/.test(r.text));
  const before = state();
  const activeBefore = before.sessions.find((x) => x.name === before.sessions[0].name).active;
  r = await m.call('run_command', { command: 'echo scratch-out-$((2*21)); (exit 3)', wait_secs: 20 });
  check('run_command returns output and exit code', /exit 3/.test(r.text) && /scratch-out-42/.test(r.text) && r.isError === true, r.text.split('\n')[0]);
  s = state();
  const sess0 = s.sessions.find((x) => x.name === before.sessions[0].name);
  const mcpWin = sess0.windows.find((x) => x.name === 'mcp');
  check('it runs in a scratch pane in a background "mcp" window; your screen stays put', mcpWin && sess0.active === activeBefore, mcpWin ? `window ${sess0.windows.indexOf(mcpWin)}, active still ${sess0.active}` : 'no mcp window');
  r = await m.call('run_command', { command: 'echo second-$((1+1))', wait_secs: 20 });
  const mcpWin2 = state().sessions.find((x) => x.name === before.sessions[0].name).windows.find((x) => x.name === 'mcp');
  check('a second command gets its own pane in the same window', !r.isError && /second-2/.test(r.text) && mcpWin2 && mcpWin2.panes.length === 2);
  const scratch = `%${mcpWin2.panes[0]}`;
  r = await m.call('read_pane', { pane: scratch });
  check('the agent can read its scratch panes', !r.isError && /scratch-out-42/.test(r.text));
  const bad2 = await m.send('no/such/method', {});
  check('unknown methods get a JSON-RPC error', bad2.error?.code === -32601);
  keeptty('unshare', '-t', P2);
  r = await m.call('read_pane', { pane: P2 });
  check('`keeptty unshare` takes access away again', r.isError);
  m.close();
  // prefix S in the app shares the active pane.
  w.proc.write(`${CA}S`);
  const sharedNow = await waitFor(() => state().panes[P1.slice(1)].share === 'read');
  check('prefix S shares the active pane; the status bar says so', sharedNow && (await w.waitFor(/shared ·/)));
  await w.settle(300, 2000);
  w.saveHtml(path.join(OUT, '14-mcp-shared.html'), 'keeptty M6: prefix S shared this pane with agents over MCP ("shared" in the status bar)', REDACT);
  w.proc.write(`${CA}S`);
  check('prefix S again stops sharing', await waitFor(() => state().panes[P1.slice(1)].share == null));

  // ---- 7. passthrough ----
  keeptty('send', '-t', P2, '-l', "clear; seq 1 150 | sed 's/^/pt-line-/'; echo pt-ready");
  keeptty('send', '-t', P2, 'Enter');
  await waitFor(() => /^pt-ready$/m.test(capture(P2)));
  pt = openWindow({ cols: 100, rows: 30, env, cwd: HOME, command: BIN, args: ['attach', '-p', P2], scrollback: 2000 });
  check('`keeptty attach -p` shows the pane', await pt.waitFor(/pt-ready/));
  await pt.settle(300, 3000);
  check('no keeptty status bar or borders around it', !/\? help|C-a: /.test(pt.text()) && !/│/.test(pt.text()));
  const nat = pt.allText();
  check('earlier output is in the terminal\'s own scrollback', /^pt-line-1$/m.test(nat) && pt.term.buffer.active.baseY > 0, `${pt.term.buffer.active.baseY} lines above the screen`);
  const pp = state().panes[P2.slice(1)];
  check('the pane takes this window\'s size', pp.cols === 100 && pp.rows === 30, `${pp.cols}x${pp.rows}`);
  pt.proc.write('echo typed-through-$((4*4))\r');
  check('keys go straight to the program', await pt.waitFor(/^typed-through-16$/m) && /^typed-through-16$/m.test(capture(P2)));
  pt.proc.write(`echo abc${CA}${CA}#\r`);
  check('prefix twice sends the prefix key itself (C-a: start of line)', await pt.waitFor(/\$ #echo abc/));
  await pt.settle(300, 2000);
  pt.saveHtml(path.join(OUT, '15-passthrough.html'), 'keeptty M6: `keeptty attach -p %2`, one pane straight to the terminal (its own scrollback, no keeptty screen)', REDACT);

  // ---- 8. live upgrade (the passthrough window stays attached) ----
  const NEXT = path.join(T, 'keeptty-next');
  fs.copyFileSync(BIN, NEXT);
  fs.chmodSync(NEXT, 0o755);
  keeptty('send', '-t', P1, '-l', 'i=0; while :; do i=$((i+1)); echo tick-$i; sleep 0.2; done');
  keeptty('send', '-t', P1, 'Enter');
  const P3 = devPanes[1];
  fs.writeFileSync(path.join(T, 'long.txt'), Array.from({ length: 300 }, (_, i) => `less-line-${i + 1}`).join('\n') + '\n');
  keeptty('send', '-t', P3, '-l', `clear; echo before-less; less ${path.join(T, 'long.txt')}`);
  keeptty('send', '-t', P3, 'Enter');
  await waitFor(() => /less-line-1\b/.test(capture(P3)));
  await sleep(800);
  const b = state();
  const shells = Object.fromEntries(Object.entries(b.panes).map(([k, v]) => [k, v.shell_pid]));
  const lastTick = (id) => Math.max(0, ...[...capture(id).matchAll(/^tick-(\d+)$/gm)].map((x) => +x[1]));
  const tickBefore = lastTick(P1);
  const notKeeptty = run(['upgrade', '--to', '/bin/ls']);
  check('`keeptty upgrade` refuses a binary that isn\'t keeptty, and nothing changes', notKeeptty.status !== 0 && state().pid === b.pid && !state().upgraded, (notKeeptty.stderr || notKeeptty.stdout).trim().slice(0, 80));
  // Other daemons try to start all through the upgrade, as a second window would: they must
  // wait for the new one, and the new one must not mistake them (or its own past) for a server.
  const rivals = spawn('/bin/sh', ['-c', `for i in $(seq 40); do "${BIN}" __daemon & sleep 0.01; done; wait`], { env, stdio: 'ignore' });
  const ug = run(['upgrade', '--to', NEXT]);
  check('`keeptty upgrade` hands every session to the new binary', ug.status === 0 && /kept their programs running/.test(ug.stdout), ug.stdout.trim().split('\n').pop());
  const a = state();
  check('same daemon process, now running the new binary', a.pid === b.pid && a.exe === NEXT && a.upgraded, `pid ${a.pid}, exe ${path.basename(a.exe || '')}`);
  const sameShells = Object.entries(shells).every(([k, pid]) => a.panes[k] && a.panes[k].shell_pid === pid);
  check('every pane kept its shell (same process ids)', sameShells && Object.keys(a.panes).length === Object.keys(b.panes).length, `${Object.keys(shells).length} panes`);
  const ppid = execFileSync('ps', ['-o', 'ppid=', '-p', String(shells[P1.slice(1)])], { encoding: 'utf8' }).trim();
  check('the shells are still the daemon\'s children', +ppid === a.pid, `ppid ${ppid}`);
  const tickAfter = await waitFor(() => (lastTick(P1) > tickBefore + 3 ? lastTick(P1) : null), 5000);
  check('a running loop keeps printing through the upgrade', !!tickAfter, `tick ${tickBefore} → ${tickAfter}`);
  check('the screen came across: earlier output is still there', /^enc-marker-42$/m.test(capture(P1)) || /tick-/.test(capture(P1)));
  check('a full-screen program (less) is still up, showing its screen', /less-line-1\b/.test(capture(P3)) && !/before-less/.test(capture(P3)));
  keeptty('send', '-t', P3, 'q');
  check('quitting it returns to the shell\'s main screen as it was', await waitFor(() => /before-less/.test(capture(P3)) && !/less-line-1\b/.test(capture(P3))));
  check('the attached window reconnected by itself', !w.exited && (await w.waitFor(/tick-\d+/)));
  const tA = lastTick(P1);
  check('…and keeps updating', await w.waitFor(new RegExp(`tick-(${tA + 2}|${tA + 3}|${tA + 4}|${tA + 5})\\b`), 6000));
  check('the passthrough window reconnected too', !pt.exited);
  pt.proc.write('echo after-upgrade-$((8*8))\r');
  check('keys still reach the pane after the upgrade', await pt.waitFor(/^after-upgrade-64$/m));
  const typedPt = await typeThrough(pt, path.join(T, 'typed-pt.txt'), NEXT);
  check('typing all through three upgrades loses nothing (passthrough window)', typedPt.ok, typedPt.detail);
  const tNow = lastTick(P1);
  const sh = run(['search', `tick-${tNow}`, '--panes']);
  check('history keeps recording after the upgrade', sh.status === 0 && sh.stdout.includes(`tick-${tNow}`), `tick-${tNow}: exit ${sh.status}`);
  check('per-pane settings came across (history still off for that pane)', state().panes[P2.slice(1)].no_history === true && run(['search', 'after-upgrade-64', '--panes']).status === 1);
  pt.proc.write(`${CA}d`);
  check('prefix d detaches the passthrough window', await waitFor(() => pt.exited, 5000) && /detached from %/.test(pt.allText()));
  const back = await waitFor(() => {
    const p = state().panes[P2.slice(1)];
    return p.cols !== 100 || p.rows !== 30 ? p : null;
  });
  check('the pane goes back to its place in the layout', !!back, back ? `${back.cols}x${back.rows}` : '');
  const w3 = openWindow({ cols: 100, rows: 30, env, cwd: HOME, command: BIN, args: ['attach', '-t', 'typed'] });
  await w3.waitFor(/\$ /);
  const typedW = await typeThrough(w3, path.join(T, 'typed-w.txt'), NEXT);
  check('typing all through three upgrades loses nothing (a normal window)', typedW.ok, typedW.detail);
  // A binary that answers like keeptty, then can't be started.
  const BROKEN = path.join(T, 'keeptty-broken');
  fs.writeFileSync(BROKEN, '#!/bin/sh\ncase $1 in __handoff-version) echo 1 ;; --version) echo broken; chmod -x "$0" ;; esac\n', { mode: 0o755 });
  const calm = state();
  const failing = spawn(BIN, ['upgrade', '--to', BROKEN], { env, stdio: 'ignore' });
  await waitFor(() => /couldn't start .*keeptty-broken/.test(fs.readFileSync(path.join(PH, 'keepttyd.log'), 'utf8')));
  failing.kill();
  w3.proc.write('echo still-here-$((6*7))\r');
  check('an upgrade that can\'t start leaves everything running, windows too', (await w3.waitFor(/still-here-42/)) && state().pid === calm.pid && state().upgraded === calm.upgraded);
  await w3.kill();
  check('the log records the handover', /took over \d+ running panes/.test(fs.readFileSync(path.join(PH, 'keepttyd.log'), 'utf8')));
  check('the handoff file is gone', !fs.existsSync(path.join(PH, 'handoff.json')));
} catch (e) {
  check('no exceptions', false, String(e && e.stack ? e.stack.split('\n').slice(0, 3).join(' | ') : e));
} finally {
  try {
    w?.kill();
    pt?.kill();
  } catch {}
  run(['kill-server']);
  const pass = results.filter((r) => r.ok).length;
  const md = [
    `## M6: config, keeptty up, encryption, scrubbing, MCP, passthrough, live upgrade ($0)`,
    '',
    `${new Date().toISOString()} · ${pass}/${results.length} passed · pictures: 14-mcp-shared.html, 15-passthrough.html`,
    '',
    '| | Check | Detail |',
    '|---|---|---|',
    ...results.map((r) => `| ${r.ok ? '✅' : '❌'} | ${r.name} | ${String(r.detail).split(T).join('$TMP').replace(/\|/g, '\\|')} |`),
    '',
  ].join('\n');
  const resFile = path.join(OUT, 'RESULTS.md');
  const prev = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').replace(/\n## M6: [\s\S]*?(?=\n## |$)/, '') : '';
  fs.writeFileSync(resFile, prev.trimEnd() + '\n\n' + md);
  console.log(`\n${pass}/${results.length} passed`);
  if (!process.env.KEEPTTY_E2E_DIR && pass === results.length) fs.rmSync(T, { recursive: true, force: true });
  else console.log(`files kept in ${T}`);
  process.exit(pass === results.length ? 0 : 1);
}
