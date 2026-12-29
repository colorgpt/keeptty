// End-to-end test of the Rust keeptty, the way a person would use it. Runs in a temp folder
// with its own HOME and KEEPTTY_HOME, so it never touches a real keeptty, tmux or Claude setup.
//
//   node e2e/e2e.mjs            (after `cargo build --release`)
//
// Checks, in order:
//  1. splits, a 400-line colored scrollback, an agent (fake claude) in a split, a third pane
//  2. keeptty's claude wrapper gave Claude a known --session-id and its hooks report back
//  3. inbox: a background agent asks for permission -> status bar + badge -> Ctrl-b Space jumps there
//  4. mouse wheel scrolls a pane's history; dragging a border resizes panes
//  5. Ctrl-b y copies Claude's last answer from its transcript
//  6. closing the window keeps everything running; reattach shows the same screen
//     (and so does a terminal app that kills every process it started)
//  7. kill -9 of the daemon, then restore: layout, folders, full scrollback with colors,
//     Claude resumed with the same conversation id and flags, prompt not re-sent,
//     and the background work that was lost is listed
//     (and a Claude nobody wrote to has nothing to resume: it starts as a new one)
//  8. output printed just before a kill -9 survives (the journal)
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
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

// ---- an isolated world ----
const base = process.env.KEEPTTY_E2E_DIR || fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-e2e-'));
const T = fs.realpathSync(base);
const HOME = path.join(T, 'home');
const PROJ = path.join(T, 'proj');
const OTHER = path.join(T, 'other dir');
const FAKEBIN = path.join(T, 'fakebin');
for (const d of [HOME, PROJ, OTHER, FAKEBIN, OUT]) fs.mkdirSync(d, { recursive: true });
fs.copyFileSync(path.join(HERE, 'fake-claude.mjs'), path.join(FAKEBIN, 'claude'));
fs.chmodSync(path.join(FAKEBIN, 'claude'), 0o755);
const sysPath = `${FAKEBIN}:${path.dirname(process.execPath)}:/usr/bin:/bin:/usr/sbin:/sbin`;
fs.writeFileSync(path.join(HOME, '.zshrc'), `export PATH="${sysPath}"\nPS1='$ '\nunsetopt PROMPT_SP\n`);
const env = {
  HOME,
  ZDOTDIR: HOME,
  SHELL: '/bin/zsh',
  PATH: sysPath,
  TERM: 'xterm-256color',
  LANG: 'en_US.UTF-8',
  KEEPTTY_HOME: path.join(T, 'keeptty'),
  KEEPTTY_NO_NOTIFY: '1',
  KEEPTTY_NO_CAFFEINATE: '1',
  KEEPTTY_NO_PBCOPY: '1',
};
const keeptty = (...args) => execFileSync(BIN, args, { env, encoding: 'utf8', timeout: 10000 }).trim();
const state = () => JSON.parse(keeptty('json'));
const daemonPid = () => Number(fs.readFileSync(path.join(env.KEEPTTY_HOME, 'keepttyd.pid'), 'utf8'));
const win = (args = [], extra = {}) => openWindow({ cols: 150, rows: 42, env: { ...env, ...extra }, cwd: HOME, command: BIN, args: ['attach', ...args] });
const type = (w, s) => w.proc.write(s);
const CB = '\x02';
const REDACT = [];

async function waitState(pred, ms = 8000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    try {
      const s = state();
      if (pred(s)) return s;
    } catch {}
    await sleep(150);
  }
  return state();
}

try {
  // ---- 1. build a workspace ----
  let w = win();
  check('keeptty starts its daemon and draws a shell', await w.waitFor(/\$ /));
  type(w, `for i in $(seq 1 400); do printf '\\033[3%dmline %d\\033[0m\\n' $((i%7+1)) $i; done\r`);
  check('400 colored lines printed', await w.waitFor(/line 400/));
  type(w, `${CB}%`);
  await w.waitFor(/│/);
  await sleep(600);
  type(w, `cd "${PROJ}" && claude --model opus "fix the bug"\r`);
  check('Claude (fake) starts in a split', await w.waitFor(/fake claude args/));
  type(w, `${CB}"`);
  await sleep(800);
  type(w, `cd "${OTHER}" && echo pane-three-here\r`);
  await w.waitFor(/pane-three-here/);
  let s = await waitState((s) => Object.values(s.panes).some((p) => p.agent?.session_id));
  const panes = s.sessions[0].windows[0].panes;
  check('three panes in one window', panes.length === 3, panes.map((p) => `%${p}`).join(' '));
  const [p1, p2, p3] = panes;
  const agent = s.panes[p2].agent;
  const argsLine = keeptty('capture', '-t', `%${p2}`).split('\n').find((l) => l.startsWith('fake claude args')) ?? '';
  const shown = argsLine.match(/--session-id ([0-9a-f-]{36})/)?.[1];
  check("keeptty's wrapper gave Claude a known --session-id and --settings hooks", shown && /--settings \S*claude-hooks\.json/.test(argsLine), shown);
  check('keeptty knows the exact conversation id', agent?.session_id === shown, `${agent?.session_id} via ${agent?.id_source}`);
  check('Claude\'s SessionStart hook reached keeptty', agent?.state === 'idle' || agent?.id_source === 'claude hook', `state=${agent?.state}`);

  // ---- 3. inbox ----
  keeptty('send', '-t', `%${p2}`, 'ask', 'Enter');
  s = await waitState((s) => s.panes[p2].agent?.state === 'blocked');
  check('permission request shows as "needs you"', s.panes[p2].agent?.state === 'blocked', s.panes[p2].agent?.msg);
  await sleep(300);
  check('status bar and pane badge show it', (await w.waitFor(/needs you/)) && /1 waiting/.test(w.text()));
  w.saveHtml(path.join(OUT, '01-inbox.html'), 'keeptty (Rust): Claude in the top-right pane asked for permission; the badge and status bar say so', REDACT);
  type(w, `${CB} `);
  s = await waitState((s) => s.sessions[0].windows[0].active === p2);
  check('Ctrl-b Space jumps to the waiting agent', s.sessions[0].windows[0].active === p2);
  keeptty('send', '-t', `%${p2}`, 'osc', 'Enter');
  s = await waitState((s) => s.panes[p2].agent?.msg === 'Which database?');
  check('OSC 7501 status from the program is understood', s.panes[p2].agent?.msg === 'Which database?');

  // ---- 4. mouse ----
  // Wheel up over pane 1 (left), five notches.
  for (let i = 0; i < 5; i++) type(w, '\x1b[<64;10;10M');
  s = await waitState((s) => s.panes[p1].offset >= 15);
  await sleep(200);
  check('mouse wheel scrolls pane history', s.panes[p1].offset === 15, `offset ${s.panes[p1].offset}`);
  check('scrolled view hides the newest lines', !/line 400/.test(w.text()));
  w.saveHtml(path.join(OUT, '02-scrolled.html'), 'keeptty (Rust): mouse wheel scrolled the left pane back 15 lines; the badge shows where you are', REDACT);
  for (let i = 0; i < 5; i++) type(w, '\x1b[<65;10;10M');
  s = await waitState((s) => s.panes[p1].offset === 0);
  check('wheel down returns to the bottom', s.panes[p1].offset === 0);
  const before = s.panes[p1].cols;
  const bx = before + 1; // the border column, 1-based
  type(w, `\x1b[<0;${bx};5M`);
  type(w, `\x1b[<32;${bx - 20};5M`);
  type(w, `\x1b[<0;${bx - 20};5m`);
  s = await waitState((s) => s.panes[p1].cols < before - 10);
  check('dragging the border resizes panes', s.panes[p1].cols < before - 10, `${before} -> ${s.panes[p1].cols} cols`);

  // ---- 5. clean copy ----
  type(w, `${CB}y`);
  check("Ctrl-b y copies Claude's last answer", await w.waitFor(/copied Claude's last answer \(\d+ chars\)/));

  // ---- 6. close the window, reattach ----
  keeptty('send', '-t', `%${p2}`, 'bg', 'Enter');
  await sleep(2500);
  s = state();
  check('background work under Claude is tracked', (s.panes[p2].agent?.children ?? []).some((c) => c.includes('vite')), (s.panes[p2].agent?.children ?? []).join(' · '));
  w.kill('SIGKILL');
  await sleep(500);
  s = state();
  check('closing the window keeps every pane running', Object.values(s.panes).every((p) => p.alive) && s.clients === 0);
  w = win();
  check('reattach shows the same panes', (await w.waitFor(/pane-three-here/)) && /fake claude args/.test(w.text()));

  // ---- 6b. the terminal app quits and stops everything it started, from parent to child ----
  {
    const e2 = { ...env, KEEPTTY_HOME: path.join(T, 'tree') };
    const k2 = (...args) => execFileSync(BIN, args, { env: e2, encoding: 'utf8', timeout: 10000 }).trim();
    const children = (pid) => {
      const all = execFileSync('ps', ['-axo', 'pid=,ppid='], { encoding: 'utf8' }).trim().split('\n').map((l) => l.trim().split(/\s+/).map(Number));
      const go = (p) => all.filter(([, pp]) => pp === p).flatMap(([c]) => [c, ...go(c)]);
      return go(pid);
    };
    // A shell with keeptty under it, as in any terminal; keeptty starts the server.
    const open2 = () => openWindow({ cols: 100, rows: 30, env: e2, cwd: HOME, command: '/bin/sh', args: ['-c', `"${BIN}"; exit 0`] });
    const w2 = open2();
    await w2.waitFor(/\$ /);
    type(w2, 'KEEP=still-here; echo ready-$KEEP\r');
    await w2.waitFor(/ready-still-here/);
    const server = Number(fs.readFileSync(path.join(e2.KEEPTTY_HOME, 'keepttyd.pid'), 'utf8'));
    const tree = [w2.proc.pid, ...children(w2.proc.pid)];
    check('the window that started the server has keeptty under it, but not the server', tree.length === 2 && !tree.includes(server), `${tree.length} processes`);
    for (const p of tree) try { process.kill(p, 'SIGKILL'); } catch {}
    await sleep(500);
    const w3 = open2();
    await w3.waitFor(/ready-still-here/);
    type(w3, 'echo again-$KEEP\r');
    check('a program that kills all it started, as it quits, leaves the server and its shells alone',
      (await w3.waitFor(/again-still-here/)) && Number(fs.readFileSync(path.join(e2.KEEPTTY_HOME, 'keepttyd.pid'), 'utf8')) === server);
    w3.kill();
    try { k2('kill-server'); } catch {}
  }

  // ---- 7. kill -9 the daemon, restore ----
  // Claude asked the terminal what it is: replayed later, that must not be answered again.
  keeptty('send', '-t', `%${p2}`, 'query', 'Enter');
  await w.waitFor(/asked the terminal/);
  keeptty('save');
  const oldId = s.panes[p2].agent?.session_id;
  // A first crash after which nothing is resumed yet, and a second one: Claude isn't forgotten.
  process.kill(daemonPid(), 'SIGKILL');
  await w.waitFor(/lost the connection/, 3000);
  w.kill();
  w = win([], { KEEPTTY_RESUME: '0' });
  const offered = await w.waitFor(/claude was running: conversation [0-9a-f]{8}/, 10000);
  await sleep(1500);
  const shell = keeptty('capture', '-t', `%${p2}`).trimEnd().split('\n').at(-1);
  check('replayed output types nothing into the new shell', offered && /^\S*\s*[$%#>]$/.test(shell.trim()), JSON.stringify(shell));
  keeptty('save');
  const pid = daemonPid();
  process.kill(pid, 'SIGKILL');
  await sleep(500);
  check('the window notices the daemon died', await w.waitFor(/lost the connection/, 3000));
  w.kill();
  const t0 = Date.now();
  w = win();
  const restoredSeen = await w.waitFor(/keeptty restored this pane/, 10000);
  const restoreMs = Date.now() - t0;
  check('a new daemon starts and restores', restoredSeen && daemonPid() !== pid, `${restoreMs} ms to first restored screen`);
  s = await waitState((s) => Object.keys(s.panes).length === 3 && s.panes[p2]?.agent?.session_id);
  check('same layout: three panes, same ids', JSON.stringify(s.sessions[0].windows[0].panes) === JSON.stringify(panes));
  check('folders restored', s.panes[p2].cwd === PROJ && s.panes[p3].cwd === OTHER, `${s.panes[p3].cwd}`);
  const cap1 = keeptty('capture', '-t', `%${p1}`);
  check('full scrollback restored', /line 1\n/.test(cap1) && /line 400/.test(cap1), `${cap1.split('\n').length} lines`);
  await w.waitFor(/resumed conversation/, 8000);
  const cap2 = keeptty('capture', '-t', `%${p2}`);
  check('Claude resumed the same conversation', cap2.includes(`resumed conversation ${oldId}`), oldId);
  const resumeLine = cap2.split('\n').filter((l) => l.startsWith('fake claude args')).pop() ?? '';
  check('flags kept, first prompt not re-sent', /--resume [0-9a-f-]{36} --model opus/.test(resumeLine) && !/fix the bug/.test(resumeLine), resumeLine.replace(/--settings \S+/, '--settings …'));
  check('lost background work is listed', /had these running; they stopped: .*vite --port 5173/.test(cap2));
  s = await waitState((s) => s.panes[p2].agent?.session_id === oldId);
  check('keeptty tracks the resumed conversation', s.panes[p2].agent?.session_id === oldId, s.panes[p2].agent?.id_source);
  await w.settle(600, 4000);
  w.saveHtml(path.join(OUT, '03-restored.html'), 'keeptty (Rust) after kill -9 of the daemon: layout, folders, colored scrollback and the Claude conversation are back', REDACT);

  // ---- 7b. restore a Claude that nobody wrote to: it has no conversation to resume ----
  // Claude's folder is somewhere else here, and only the shell's own settings say so.
  {
    const z = path.join(T, 'zdot-moved');
    fs.mkdirSync(z, { recursive: true });
    fs.writeFileSync(path.join(z, '.zshrc'), `${fs.readFileSync(path.join(HOME, '.zshrc'), 'utf8')}export CLAUDE_CONFIG_DIR="${path.join(T, 'claude moved')}"\n`);
    const e3 = { ...env, ZDOTDIR: z, KEEPTTY_HOME: path.join(T, 'silent') };
    const k3 = (...args) => execFileSync(BIN, args, { env: e3, encoding: 'utf8', timeout: 10000 }).trim();
    const panes3 = () => JSON.parse(k3('json')).panes;
    const until = async (f, ms = 10000) => {
      for (const t0 = Date.now(); Date.now() - t0 < ms; await sleep(150)) try { if (f()) return true; } catch {}
      return false;
    };
    const open3 = (extra = {}) => openWindow({ cols: 150, rows: 42, env: { ...e3, ...extra }, cwd: PROJ, command: BIN, args: ['attach'] });
    const crash = async (win3) => {
      await sleep(2600); // it saves what it knows every 2 seconds
      process.kill(Number(fs.readFileSync(path.join(e3.KEEPTTY_HOME, 'keepttyd.pid'), 'utf8')), 'SIGKILL');
      await win3.waitFor(/lost the connection/, 3000);
      win3.kill();
    };
    let w3 = open3();
    await w3.waitFor(/\$ /);
    type(w3, `${CB}%`);
    await until(() => Object.keys(panes3()).length === 2);
    type(w3, `${CB}"`);
    await until(() => Object.keys(panes3()).length === 3);
    const ids = Object.keys(panes3()).sort((a, b) => a - b);
    const ready = () => Object.values(panes3()).every((p) => p.agent?.explicit && p.agent.pid); // both the hook and the process
    const cmds = ['FAKE_CLAUDE=silent claude --model opus', 'FAKE_CLAUDE=settings claude --model haiku', 'claude --model sonnet'];
    ids.forEach((id, i) => k3('send', '-t', `%${id}`, cmds[i], 'Enter'));
    await until(ready);
    const was = ids.map((id) => panes3()[id].agent?.session_id);
    const last = (id) => k3('capture', '-t', `%${id}`).split('keeptty restored this pane').at(-1).replace(/\s*\n\s*/g, ' ');
    await crash(w3);
    // Twice: the first time nothing starts on its own.
    w3 = open3({ KEEPTTY_RESUME: '0' });
    await w3.waitFor(/keeptty restored this pane/, 10000);
    const offer = last(ids[0]);
    check('a Claude nobody wrote to is offered as a new start', /claude was running, with no messages yet · press Ctrl-b r to start it again/.test(offer), offer.slice(0, 160));
    await crash(w3);
    w3 = open3();
    await until(() => ids.every((id) => /fake claude args/.test(last(id))));
    const [silent, settingsOnly, spoken] = ids.map(last);
    check('it starts as a new Claude with its flags, instead of quitting',
      /new conversation/.test(silent) && /--session-id [0-9a-f-]{36} --model opus/.test(silent) && !/--resume|No conversation found/.test(silent), silent.replace(/--settings \S+/, '--settings …').slice(0, 200));
    check('so does one whose file has no message in it', /new conversation/.test(settingsOnly) && /--model haiku/.test(settingsOnly) && !/--resume|No conversation found/.test(settingsOnly));
    check("a conversation saved outside ~/.claude still resumes", spoken.includes(`resumed conversation ${was[2]}`) && /--model sonnet/.test(spoken), spoken.replace(/--settings \S+/, '--settings …').slice(0, 200));
    check('all three keep running', await until(ready));
    // The same after `keeptty upgrade`, which hands every running program to a new server.
    k3('send', '-t', `%${ids[0]}`, 'C-c');
    await until(() => !panes3()[ids[0]].agent);
    k3('send', '-t', `%${ids[0]}`, 'clear; FAKE_CLAUDE=silent claude --model opus', 'Enter');
    await until(ready);
    const next = path.join(T, 'keeptty-next');
    fs.copyFileSync(BIN, next);
    fs.chmodSync(next, 0o755);
    k3('upgrade', '--to', next);
    await crash(w3);
    w3 = open3();
    await until(() => ids.every((id) => /fake claude args/.test(last(id))));
    const [after, , kept] = ids.map(last);
    check('the same after an upgrade: the unused Claude starts as a new one, the conversation resumes',
      /starting claude as a new one/.test(after) && /new conversation/.test(after) && kept.includes(`resumed conversation ${was[2]}`), after.replace(/--settings \S+/, '--settings …').slice(0, 200));
    // ---- 7c. a Claude that is stopped before the once-a-second process check has seen it ----
    const agent = () => panes3()[ids[0]].agent;
    const hooked = async () => {
      for (const t0 = Date.now(); Date.now() - t0 < 8000; await sleep(10)) if (agent()?.explicit) return agent();
      return {};
    };
    k3('send', '-t', `%${ids[0]}`, 'C-c');
    await until(() => !agent());
    let early = false, gone = true;
    for (let i = 0; i < 6 && !early && gone; i++) {
      await sleep(130 * i); // another moment of that second
      k3('send', '-t', `%${ids[0]}`, 'clear; claude', 'Enter');
      early = (await hooked()).pid === 0;
      k3('send', '-t', `%${ids[0]}`, 'C-c');
      gone = await until(() => !agent(), 5000);
    }
    check('a Claude stopped in its first second is gone from its pane', early && gone, `early ${early} gone ${gone}`);
    k3('send', '-t', `%${ids[0]}`, 'clear; FAKE_CLAUDE=silent claude < /dev/null > /dev/null &', 'Enter');
    await hooked();
    await sleep(2300); // two checks later
    const stays = agent()?.kind === 'claude';
    k3('send', '-t', `%${ids[0]}`, 'kill %1', 'Enter');
    check('…one in the background stays, until it ends', stays && (await until(() => !agent(), 5000)), `stays ${stays}`);
    w3.kill();
    try { k3('kill-server'); } catch {}
  }

  // ---- kitty keyboard keys are translated for programs that didn't ask for them ----
  keeptty('select', '-t', `%${p3}`);
  keeptty('send', '-t', `%${p3}`, 'cat -v', 'Enter');
  await waitState((s) => s.panes[p3].fg); // a slow computer needs a while to start it
  type(w, 'x\x1b[13;2u'); // what Ghostty/kitty send for "x", Shift+Enter
  let kitty = '';
  for (let i = 0; i < 50 && !kitty.includes('x^['); i++) { await sleep(100); kitty = keeptty('capture', '-t', `%${p3}`); }
  type(w, '\x1b[99;5u'); // Ctrl+C, kitty style
  s = await waitState((s) => !s.panes[p3].fg);
  const kittyOk = kitty.includes('x^[') && !s.panes[p3].fg;
  check('kitty keys reach classic programs: Shift+Enter is ESC CR, Ctrl+C interrupts', kittyOk, kittyOk ? '' : `${JSON.stringify(kitty.slice(-80))}, still running: ${JSON.stringify(s.panes[p3].fg)}`);

  // ---- 8. the journal: output right before a crash survives ----
  type(w, `${CB}o`);
  await sleep(300);
  keeptty('send', '-t', `%${p3}`, 'echo just-before-the-crash', 'Enter');
  await sleep(300);
  process.kill(daemonPid(), 'SIGKILL');
  // Wait until the old daemon is really gone, or the new window may reach it as it dies.
  await w.waitFor(/lost the connection/, 3000);
  w.kill();
  w = win();
  await w.waitFor(/keeptty restored this pane/, 10000);
  const cap3 = keeptty('capture', '-t', `%${p3}`);
  check('output from 0.3 s before a kill -9 survives', cap3.includes('just-before-the-crash'));
  const rss = Number(execFileSync('ps', ['-o', 'rss=', '-p', String(daemonPid())], { encoding: 'utf8' }).trim());
  check('daemon memory', rss > 0, `${(rss / 1024).toFixed(1)} MB RSS with 3 panes`);
  w.kill();
} catch (e) {
  check('no crash in the test itself', false, String(e?.stack || e));
} finally {
  try {
    keeptty('kill-server');
  } catch {}
  try {
    execFileSync('pkill', ['-f', "vite --port 5173"]);
  } catch {}
  const pass = results.filter((r) => r.ok).length;
  const md = [
    `# keeptty (Rust) end-to-end results`,
    '',
    `${new Date().toISOString()} · ${pass}/${results.length} passed · isolated temp HOME and KEEPTTY_HOME · fake Claude ($0, no API calls)`,
    '',
    '| | Check | Detail |',
    '|---|---|---|',
    ...results.map((r) => `| ${r.ok ? '✅' : '❌'} | ${r.name} | ${String(r.detail).replace(/\|/g, '\\|').replace(/\n/g, ' ')} |`),
    '',
  ].join('\n');
  // Keep the other tests' sections (## ...) below this one.
  const resFile = path.join(OUT, 'RESULTS.md');
  const old = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8') : '';
  const rest = old.indexOf('\n## ') >= 0 ? old.slice(old.indexOf('\n## ') + 1) : '';
  fs.writeFileSync(resFile, rest ? `${md}\n${rest}` : md);
  console.log(`\n${pass}/${results.length} passed`);
  if (!process.env.KEEPTTY_E2E_KEEP) fs.rmSync(T, { recursive: true, force: true });
  process.exit(pass === results.length ? 0 : 1);
}
