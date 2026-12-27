// The keys after Ctrl-b, compared with the real tmux: the same key presses go to tmux and to
// keeptty, and the windows, panes, sizes and focus must come out the same.
//
//   node e2e/tmux-keys.mjs               keeptty against what tmux 3.4 did (saved in tmux-keys.json)
//   node e2e/tmux-keys.mjs --record      ask the tmux on this computer again, and save it
//   node e2e/tmux-keys.mjs swap clock    only the cases with these words in their name
//
// Everything runs in temp folders with its own HOME, its own keeptty server and its own tmux
// server (`-L`, no config file). Your sessions are never touched.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { openWindow } from './window.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const GOLD = path.join(HERE, 'tmux-keys.json');
const argv = process.argv.slice(2);
const RECORD = argv.includes('--record');
const only = argv.filter((a) => !a.startsWith('--'));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const COLS = 100;
const ROWS = 31;

export const T = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'kt-keys-')));
const HOME = path.join(T, 'home');
fs.mkdirSync(HOME, { recursive: true });
fs.writeFileSync(path.join(HOME, '.zshrc'), `PS1='$ '\nunsetopt PROMPT_SP\n`);
const sysPath = `${path.dirname(process.execPath)}:/usr/bin:/bin:/usr/sbin:/sbin`;
const baseEnv = { HOME, ZDOTDIR: HOME, SHELL: '/bin/zsh', PATH: sysPath, TERM: 'xterm-256color', LANG: 'en_US.UTF-8' };

// ---- key names -> what a terminal sends ----
const NAMED = {
  DQ: '"', Enter: '\r', Esc: '\x1b', Tab: '\t', Space: ' ', BSpace: '\x7f', DC: '\x1b[3~', PPage: '\x1b[5~', NPage: '\x1b[6~',
  Up: '\x1b[A', Down: '\x1b[B', Right: '\x1b[C', Left: '\x1b[D', Home: '\x1b[H', End: '\x1b[F',
};
const ARROW = { Up: 'A', Down: 'B', Right: 'C', Left: 'D' };
export function bytes(k) {
  if (NAMED[k]) return NAMED[k];
  const m = /^([CMS])-(.+)$/.exec(k);
  if (m && ARROW[m[2]]) return `\x1b[1;${{ S: 2, M: 3, C: 5 }[m[1]]}${ARROW[m[2]]}`;
  if (m && m[1] === 'C') return String.fromCharCode(m[2].charCodeAt(0) & 0x1f);
  if (m && m[1] === 'M') return `\x1b${m[2]}`;
  return k;
}

/** 'C-b % "some text" Enter ~600' : keys, quoted text, and ~milliseconds to wait. */
export async function press(w, script) {
  for (const k of script.match(/"[^"]{2,}"|\S+/g) ?? []) {
    if (/^~\d+$/.test(k)) await sleep(Number(k.slice(1)));
    else {
      w.proc.write(k.length > 1 && k.startsWith('"') ? k.slice(1, -1) : bytes(k));
      await sleep(k === 'C-b' ? 15 : 60);
    }
  }
}

// ---- the two programs ----
let serial = 0;
function realTmux() {
  for (const d of (process.env.PATH ?? '').split(':').concat('/opt/homebrew/bin', '/usr/local/bin')) {
    const f = path.join(d, 'tmux');
    if (fs.existsSync(f)) return f;
  }
  return null;
}
const TMUX = RECORD ? realTmux() : null;

function tmuxDriver() {
  const sock = `kt-keys-${process.pid}-${++serial}`;
  const run = (...a) => {
    const r = spawnSync(TMUX, ['-L', sock, ...a], { env: baseEnv, encoding: 'utf8', timeout: 8000 });
    return r.status === 0 ? r.stdout : '';
  };
  return {
    open: () => openWindow({ cols: COLS, rows: ROWS, env: baseEnv, cwd: HOME, command: TMUX, args: ['-L', sock, '-f', '/dev/null', 'new-session', '-s', 'main'] }),
    state() {
      const f = '#{session_name}\t#{window_id}\t#{window_name}\t#{window_active}\t#{window_zoomed_flag}\t#{pane_id}\t#{pane_active}\t#{pane_left}\t#{pane_top}\t#{pane_width}\t#{pane_height}';
      const S = {};
      for (const l of run('list-panes', '-a', '-F', f).trim().split('\n').filter(Boolean)) {
        const [s, wid, name, wa, z, p, pa, x, y, cw, h] = l.split('\t');
        const ws = (S[s] ??= {});
        const win = (ws[wid] ??= { name, active: wa === '1', zoomed: z === '1', panes: [] });
        win.panes.push({ id: Number(p.slice(1)), active: pa === '1', r: [x, y, cw, h].map(Number) });
      }
      const order = run('list-windows', '-a', '-F', '#{session_name}\t#{window_id}').trim().split('\n').map((l) => l.split('\t'));
      return {
        sessions: Object.fromEntries(Object.entries(S).map(([s, ws]) => [s, order.filter((o) => o[0] === s).map((o) => ws[o[1]])])),
        attached: run('list-clients', '-F', '#{client_session}').trim().split('\n').filter(Boolean),
        buffers: run('list-buffers', '-F', '#{buffer_name}').trim().split('\n').filter(Boolean).length,
      };
    },
    text: (id) => run('capture-pane', '-p', '-t', `%${id}`),
    end: () => run('kill-server'),
  };
}

export function keepttyDriver(config = '', more = {}) {
  const K = path.join(T, `k${++serial}`);
  fs.mkdirSync(K, { recursive: true });
  fs.writeFileSync(path.join(K, 'config.toml'), config);
  const env = {
    ...baseEnv, KEEPTTY_HOME: K, KEEPTTY_CONFIG: path.join(K, 'config.toml'), KEEPTTY_NO_NOTIFY: '1', KEEPTTY_NO_CAFFEINATE: '1',
    KEEPTTY_NO_PBCOPY: '1', KEEPTTY_USAGE: '0', ...more,
  };
  const run = (...a) => {
    const r = spawnSync(BIN, a, { env, encoding: 'utf8', timeout: 8000 });
    return r.stdout ?? '';
  };
  return {
    env,
    run,
    json: () => JSON.parse(run('json')),
    open: (size = {}) => openWindow({ cols: COLS, rows: ROWS, env, cwd: HOME, command: BIN, args: ['attach', '-t', 'main'], ...size }),
    state() {
      const j = JSON.parse(run('json'));
      return {
        sessions: Object.fromEntries(
          j.sessions.map((s) => [
            s.name,
            s.windows.map((w, i) => ({
              name: w.name, active: i === s.active, zoomed: w.zoomed,
              panes: w.panes.map((id) => ({ id, active: id === w.active, r: (w.rects.find((r) => r[0] === id) ?? [0, 0, 0, 0, 0]).slice(1) })),
            })),
          ]),
        ),
        attached: j.attached,
        buffers: j.buffers.length,
      };
    },
    text: (id) => run('capture', '-t', `%${id}`, '-n', '40'),
    end: () => run('kill-server'),
  };
}

/** Panes are named by the order they were made (a, b, c, ...), so both programs' ids compare. */
export function normal(st) {
  const ids = Object.values(st.sessions).flat().flatMap((w) => w.panes.map((p) => p.id)).sort((x, y) => x - y);
  const name = (id) => String.fromCharCode(97 + ids.indexOf(id));
  const sessions = {};
  for (const [s, ws] of Object.entries(st.sessions).sort((x, y) => (x[0] < y[0] ? -1 : 1))) {
    sessions[s] = ws.map((w) => ({
      name: w.name,
      on: w.active,
      zoomed: w.zoomed,
      focus: name(w.panes.find((p) => p.active)?.id),
      panes: w.panes.map((p) => name(p.id)).join(''),
      rects: w.zoomed ? {} : Object.fromEntries(w.panes.map((p) => [name(p.id), p.r])),
    }));
  }
  return { sessions, attached: st.attached, buffers: st.buffers };
}

// ---- the cases: name, keys. `strict`: with tmux_keys = true. `text`: also compare the active pane's text ----
const P3 = 'C-b % C-b DQ '; // a | b over c, focus c
const P4 = 'C-b % C-b DQ C-b Left ~600 C-b DQ '; // a over d | b over c, focus d
const W3 = 'C-b c C-b c '; // windows 0 1 2, on 2
const TWO = 'C-b : "new-session -d -s two" Enter C-b : "new-session -d -s zed" Enter ~200 ';
export const CASES = [
  ['split side by side', 'C-b %'],
  ['split stacked', 'C-b DQ'],
  ['four panes', P4],
  ['arrow left', P3 + 'C-b Left'],
  ['arrow left, then back right goes to the pane used last', P3 + 'C-b Left ~600 C-b Right'],
  ['arrow right wraps around', P3 + 'C-b Right'],
  ['arrow down wraps around', P3 + 'C-b Down'],
  ['arrows repeat without the prefix', P4 + 'C-b Right Up Left'],
  ['arrow in a zoomed window', P3 + 'C-b z C-b Up'],
  ['next pane', P3 + 'C-b o'],
  ['last pane', P3 + 'C-b Left C-b ;'],
  ['last pane twice', P3 + 'C-b Left C-b ; C-b ;'],
  ['pane numbers, then a number', P3 + 'C-b q 0'],
  ['swap with the previous pane', P3 + 'C-b {'],
  ['swap with the next pane', P3 + 'C-b }'],
  ['rotate', P3 + 'C-b C-o'],
  ['rotate twice from the first pane', P3 + 'C-b Left C-b C-o C-b C-o'],
  ['rotate back', P3 + 'C-b M-o'],
  ['layout: side by side', P4 + 'C-b M-1'],
  ['layout: stacked', P4 + 'C-b M-2', { slack: 3 }],
  ['layout: main on top', P4 + 'C-b M-3', { slack: 3 }],
  ['layout: main at the left', P4 + 'C-b M-4'],
  ['layout: tiled', P4 + 'C-b M-5'],
  ['next layout', P4 + 'C-b Space C-b Space C-b Space', { strict: true, slack: 3 }],
  ['next layout after a preset', P4 + 'C-b M-2 C-b Space', { strict: true, slack: 3 }],
  ['window menu: move it to the right', W3 + 'C-b 0 C-b < r'],
  ['window menu: rename', 'C-b < n C-u "logs" Enter', { name: true }],
  ['window menu: new window after this one', W3 + 'C-b 0 C-b < w'],
  ['pane menu: split', 'C-b > h'],
  ['pane menu: fill the window', P3 + 'C-b > z'],
  ['pane menu: swap', P3 + 'C-b > u'],
  ['pane menu: escape', P3 + 'C-b > Down Esc ~600'],
  ['move a window to the end', W3 + 'C-b 0 C-b . 5 Enter ~100'],
  ['rename a window: edit the name', `C-b , C-u "lgs" Left Left "o" ~0 Enter`.replace('"o"', 'o'), { name: true }],
  ['mark a pane, then swap windows', W3 + 'C-b 0 C-b m C-b 2 C-b : "swap-window" Enter ~100'],
  ['spread the panes evenly', 'C-b % C-b % C-b E', { slack: 3 }],
  ['spread: the row around an even column', 'C-b % C-b C-Left ~600 C-b DQ C-b E C-b E'],
  ['spread a column evenly', 'C-b % C-b DQ C-b DQ C-b E'],
  ['resize left', 'C-b % C-b C-Left'],
  ['resize repeats without the prefix', 'C-b % C-b C-Left C-Left C-Left'],
  ['resize by five', 'C-b % C-b M-Right'],
  ['resize the middle pane right', 'C-b % C-b % C-b Left ~600 C-b M-Right'],
  ['resize the middle pane left', 'C-b % C-b % C-b Left ~600 C-b M-Left'],
  ['resize past the neighbor', 'C-b % C-b % C-b Left Left ~600 C-b M-Right M-Right M-Right M-Right M-Right M-Right M-Right'],
  ['resize to the edge', 'C-b % C-b C-Left M-Left M-Left M-Left M-Left M-Left M-Left M-Left M-Left M-Left M-Left M-Left M-Left'],
  ['resize up', P3 + 'C-b C-Up C-Up'],
  ['resize down from the top pane', P3 + 'C-b Up ~600 C-b M-Down'],
  ['zoom', P3 + 'C-b z'],
  ['zoom and back', P3 + 'C-b z C-b z'],
  ['last pane from a zoomed window', P3 + 'C-b z C-b ;'],
  ['swap in a zoomed window', P3 + 'C-b z C-b {'],
  ['pane to its own window', P3 + 'C-b !'],
  ['pane to its own window, when it is alone', 'C-b !'],
  ['close a pane', P3 + 'C-b x y ~300'],
  ['close a pane: no', P3 + 'C-b x n'],
  ['close a pane: focus goes to the last one used', 'C-b % C-b DQ C-b Left C-b Right C-b x y ~300'],
  ['close a window', W3 + 'C-b & y ~300'],
  ['close a window: no', W3 + 'C-b & n'],
  ['close a window: back to the last one used', W3 + 'C-b 0 C-b 1 C-b & y ~300'],
  ['close another window: stay here', W3 + 'C-b 1 C-b : "kill-window -t 0" Enter ~300'],
  ['last window', W3 + 'C-b 0 C-b l'],
  ['last window twice', W3 + 'C-b 0 C-b l C-b l'],
  ['next window wraps', W3 + 'C-b n'],
  ['previous window', W3 + 'C-b p'],
  ['window by number', W3 + 'C-b 1'],
  ['window by number: none there', W3 + 'C-b 7'],
  ['ask for a window number', W3 + `C-b ' 1 Enter ~100`],
  ['next window with an alert: none', W3 + 'C-b M-n'],
  ['next window with an alert', `C-b c "sleep 1; printf '\\a'" Enter C-b c C-b c ~1500 C-b M-n`],
  ['previous window with an alert', `C-b c "sleep 1; printf '\\a'" Enter C-b c C-b c ~1500 C-b M-p`],
  ['rename a window', 'C-b , C-u "my work" Enter', { name: true }],
  ['rename a window: escape', 'C-b , "zzz" Esc ~600'],
  ['rename the session', 'C-b $ C-u "shop" Enter ~100'],
  ['next session', TWO + 'C-b )'],
  ['previous session', TWO + 'C-b ('],
  ['next session is by name', 'C-b : "new-session -d -s zed" Enter C-b : "new-session -d -s two" Enter ~200 C-b )'],
  ['last session', TWO + 'C-b ) C-b ) C-b L'],
  ['mark a pane, then swap with it', P3 + 'C-b Left C-b m C-b ; C-b : "swap-pane" Enter'],
  ['mark a pane, then join it to another window', P3 + 'C-b m C-b c C-b : "join-pane -h" Enter'],
  ['mark and clear', P3 + 'C-b Left C-b m C-b M C-b ; C-b : "swap-pane" Enter'],
  ['command line: split', 'C-b : "split-window -h" Enter'],
  ['command line: two commands', 'C-b : "split-window -h ; split-window -v" Enter'],
  ['command line: rename with quotes', `C-b : "rename-window 'a b'" Enter`, { name: true }],
  ['command line: move a pane', P3 + 'C-b : "swap-pane -s 0 -t 2" Enter'],
  ['command line: unknown command', 'C-b : "frobnicate" Enter'],
  ['paste', 'C-b : "set-buffer hello-there" Enter C-b ] ~200', { text: true }],
  ['paste the newest of two', 'C-b : "set-buffer one1" Enter C-b : "set-buffer two2" Enter C-b ] ~200', { text: true }],
  ['choose a buffer', 'C-b : "set-buffer one1" Enter C-b : "set-buffer two2" Enter C-b = Down Enter ~200', { text: true }],
  ['delete the newest buffer', 'C-b : "set-buffer one1" Enter C-b : "set-buffer two2" Enter C-b - C-b ] ~200', { text: true, strict: true }],
  ['window list: up, enter', W3 + 'C-b w ~100 Up Enter'],
  ['window list: up twice, enter', W3 + 'C-b w ~100 Up Up Enter'],
  ['window list: k and j', W3 + 'C-b w ~100 k k j Enter', { strict: true }],
  ['window list: down wraps', W3 + 'C-b w ~100 Down Down Enter'],
  ['window list: a number picks the line', W3 + 'C-b w ~100 2 ~100'],
  ['window list: q changes nothing', W3 + 'C-b w ~100 Up q'],
  ['window list: escape changes nothing', W3 + 'C-b w ~100 Up Esc ~600'],
  ['window list: another session', TWO + 'C-b w ~100 Down Down Enter'],
  ['window list: close a window', W3 + 'C-b w ~100 Up x y ~300 q', { strict: true }],
  ['session list: down, enter', TWO + 'C-b s ~100 Down Enter'],
  ['session list: open it and pick a window', W3 + 'C-b s ~100 Right Down Enter'],
  ['new window is next to nothing', W3 + 'C-b 0 C-b c'],
  ['clock, any key closes it', 'C-b t ~100 q "echo hi" Enter ~200', { strict: true, text: true }],
  ['the prefix twice types it', `"cat -v" Enter ~200 C-b C-b Enter ~200`, { text: true }],
  ['page up scrolls', `"seq 100" Enter ~200 C-b PPage q "echo hi" Enter ~200`, { text: true }],
];

async function runCase(driver, [, script, opt = {}]) {
  const w = driver.open();
  try {
    await w.waitFor(/\$ /, 8000);
    await sleep(150);
    await press(w, script);
    await sleep(180);
    const st = normal(driver.state());
    // tmux renames a window a moment after a program ends, so names count only where they are the point.
    if (!opt.name) for (const ws of Object.values(st.sessions)) for (const x of ws) delete x.name;
    if (opt.text) {
      const raw = driver.state();
      const win = raw.sessions[raw.attached[0]].find((x) => x.active);
      const id = win.panes.find((p) => p.active).id;
      st.text = driver.text(id).split('\n').map((l) => l.trimEnd()).filter(Boolean).slice(-4);
    }
    return st;
  } finally {
    w.kill();
    driver.end();
  }
}

/** Runs jobs a few at a time (each has its own server), keeping their order. */
export async function pool(jobs, n) {
  const out = [];
  let i = 0;
  await Promise.all(Array.from({ length: n }, async () => {
    while (i < jobs.length) {
      const k = i++;
      try {
        out[k] = await jobs[k]();
      } catch (e) {
        out[k] = { error: String(e?.message ?? e) };
      }
    }
  }));
  return out;
}

/** Sizes may differ by one cell where a split doesn't divide evenly (tmux gives what is left over
 *  to the last pane, keeptty spreads it); everything else must match. */
export function differs(want, got, slack = 1) {
  const strip = (s) => JSON.stringify(s, (k, v) => (k === 'rects' ? undefined : v));
  if (strip(want) !== strip(got)) return `want ${strip(want)}\n        got  ${strip(got)}`;
  for (const [s, ws] of Object.entries(want.sessions)) {
    for (const [i, w] of ws.entries()) {
      for (const [p, r] of Object.entries(w.rects)) {
        const g = got.sessions[s][i].rects[p] ?? [];
        if (r.some((v, k) => Math.abs(v - g[k]) > slack)) return `pane ${p}: want ${r} got ${g}`;
      }
    }
  }
  return null;
}

const MAIN = process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url);
const picked = !MAIN ? [] : CASES.filter((c) => !only.length || only.some((o) => c[0].includes(o)));
if (MAIN && RECORD) {
  if (!TMUX) throw new Error('no tmux on this computer');
  const version = execFileSync(TMUX, ['-V'], { encoding: 'utf8' }).trim();
  const got = await pool(picked.map((c) => () => runCase(tmuxDriver(), c)), 6);
  const old = fs.existsSync(GOLD) ? JSON.parse(fs.readFileSync(GOLD, 'utf8')) : { cases: {} };
  const cases = { ...old.cases, ...Object.fromEntries(picked.map((c, i) => [c[0], got[i]])) };
  const names = new Set(CASES.map((c) => c[0]));
  fs.writeFileSync(GOLD, `{\n"tmux": ${JSON.stringify(version)},\n"cases": {\n${Object.entries(cases).filter(([k]) => names.has(k)).map(([k, v]) => `${JSON.stringify(k)}: ${JSON.stringify(v)}`).join(',\n')}\n}}\n`);
  console.log(`${version}: recorded ${picked.length} cases`);
  fs.rmSync(T, { recursive: true, force: true });
  process.exit(got.some((g) => g.error) ? 1 : 0);
}

// Every case in keeptty as it comes, then all of them again with tmux_keys = true.
if (MAIN) {
  const gold = JSON.parse(fs.readFileSync(GOLD, 'utf8'));
  const jobs = [
    ...picked.filter((c) => !c[2]?.strict).map((c) => ({ c, mode: '', config: '' })),
    ...picked.map((c) => ({ c, mode: ' (tmux_keys)', config: 'tmux_keys = true\n' })),
  ];
  const t0 = Date.now();
  const N = Number(process.env.JOBS || Math.max(2, Math.min(8, os.cpus().length - 2)));
  let done = await pool(jobs.map((j) => () => runCase(keepttyDriver(j.config), j.c)), N);
  const why = (j, got) => (got.error ? `error: ${got.error}` : differs(gold.cases[j.c[0]], got, j.c[2]?.slack));
  // A busy computer can be late for a repeating key: what failed runs again, by itself.
  for (const [i, j] of jobs.entries()) if (why(j, done[i])) done[i] = (await pool([() => runCase(keepttyDriver(j.config), j.c)], 1))[0];
  let failed = 0;
  for (const [i, j] of jobs.entries()) {
    const d = why(j, done[i]);
    if (d) failed++;
    if (d || process.env.VERBOSE) console.log(`${d ? 'FAIL' : 'ok  '} ${j.c[0]}${j.mode}${d ? `\n        ${d}` : ''}`);
  }
  console.log(`${jobs.length - failed}/${jobs.length} the same as ${gold.tmux} (${((Date.now() - t0) / 1000).toFixed(0)}s)`);
  fs.rmSync(T, { recursive: true, force: true });
  process.exit(failed ? 1 : 0);
}
