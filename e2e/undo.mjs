// End-to-end test of undo: a copy of the project at every agent turn, `Ctrl-b u`, and
// `keeptty undo` / `keeptty redo`. Isolated temp HOME and KEEPTTY_HOME, fake agents ($0).
//
//   node e2e/undo.mjs            (after `cargo build --release`)
//
// Checks:
//  1. a turn that deletes, edits and adds files (with rm, not an edit tool) is recorded
//  2. Ctrl-b u shows the turn, its prompt and files; `u` puts everything back exactly
//     (git-ignored .env.local, the exec bit, a link); `r` redoes it; git's own files never change
//  3. choosing files, and seeing what changed, inside the app
//  4. the command: list, show, undo, redo; without a terminal it asks for -y
//  5. your own later edits are kept
//  6. the agent's first tool waits until the "before" copy is done, but never over ~4 s;
//     what changes in between turns (a background command, your own edits after Esc) is
//     kept apart and never undone by itself
//  7. keeptty upgraded, or killed (-9), in the middle of a turn: it can still be undone
//  8. an agent without hooks (a fake codex), with a slow and silent command
//  9. two agents in one folder: only what is certainly that agent's goes back by itself
// 10. saved copies are encrypted; `forget` deletes them; `undo.keep = false` keeps none
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawn, spawnSync } from 'node:child_process';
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

const T = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-undo-')));
const HOME = path.join(T, 'home');
const PROJ = path.join(T, 'proj');
const FAKEBIN = path.join(T, 'fakebin');
for (const d of [HOME, PROJ, FAKEBIN, OUT]) fs.mkdirSync(d, { recursive: true });
fs.copyFileSync(path.join(HERE, 'fake-claude.mjs'), path.join(FAKEBIN, 'claude'));
// An agent that reports nothing: it prints while it works, and that's all.
fs.writeFileSync(
  path.join(FAKEBIN, 'codex'),
  `#!/usr/bin/env node
const { spawnSync } = require('node:child_process');
console.log('fake codex ready');
require('node:readline').createInterface({ input: process.stdin }).on('line', (l) => {
  console.log('thinking...');
  setTimeout(() => {
    spawnSync('/bin/sh', ['-c', l]);
    console.log('codex did it');
  }, 700);
});
`,
);
for (const f of ['claude', 'codex']) fs.chmodSync(path.join(FAKEBIN, f), 0o755);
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
  KEEPTTY_CONFIG: path.join(T, 'config.toml'),
  KEEPTTY_NO_NOTIFY: '1',
  KEEPTTY_NO_CAFFEINATE: '1',
  KEEPTTY_NO_PBCOPY: '1',
};
const run = (cwd, ...args) => spawnSync(BIN, args, { env, encoding: 'utf8', timeout: 20000, cwd, stdio: ['ignore', 'pipe', 'pipe'] });
const state = () => JSON.parse(run(T, 'json').stdout);
const win = (cwd = PROJ, ...a) => openWindow({ cols: 130, rows: 36, env, cwd, command: BIN, args: ['attach', ...a] });
const type = (w, s) => w.proc.write(s);
const CB = '\x02';
const git = (...a) => spawnSync('git', a, { cwd: PROJ, env: { ...env, GIT_AUTHOR_NAME: 't', GIT_AUTHOR_EMAIL: 't@example.com', GIT_COMMITTER_NAME: 't', GIT_COMMITTER_EMAIL: 't@example.com' }, encoding: 'utf8' });

/** Every file, link and folder under `dir`, as one string. */
function snap(dir, skip = ['.git', 'node_modules']) {
  const out = [];
  const go = (d) => {
    for (const n of fs.readdirSync(d).sort()) {
      if (skip.includes(n)) continue;
      const p = path.join(d, n);
      const st = fs.lstatSync(p);
      const r = path.relative(dir, p);
      if (st.isSymbolicLink()) out.push(`${r} -> ${fs.readlinkSync(p)}`);
      else if (st.isDirectory()) { out.push(`${r}/`); go(p); }
      else out.push(`${r} ${(st.mode & 0o777).toString(8)} ${crypto.createHash('sha1').update(fs.readFileSync(p)).digest('hex')}`);
    }
  };
  go(dir);
  return out.join('\n');
}
async function waitFor(pred, ms = 8000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    try {
      const v = pred();
      if (v) return v;
    } catch {}
    await sleep(80);
  }
  return false;
}
const paneIds = () => Object.keys(state().panes).map(Number).sort((a, b) => a - b);
const u = (id) => state().panes[id].undo;
/** Holds the project's lock for a while, like a first copy that takes long. */
function busy(ms) {
  const dir = path.join(env.KEEPTTY_HOME, 'undo');
  const lock = fs.readdirSync(dir).map((d) => path.join(dir, d, 'lock'))[0];
  return spawn('/usr/bin/python3', ['-c', `import fcntl,time,sys\nf=open(sys.argv[1],"w")\nfcntl.flock(f,2)\nprint("held",flush=True)\ntime.sleep(${ms / 1000})`, lock], { stdio: ['ignore', 'pipe', 'ignore'] });
}
const held = (p) => new Promise((r) => p.stdout.once('data', r));

try {
  // A small project: a git repository with ignored files, a script, a link.
  fs.mkdirSync(path.join(PROJ, 'src/deep'), { recursive: true });
  fs.mkdirSync(path.join(PROJ, 'node_modules/x'), { recursive: true });
  const files = {
    'src/a.ts': 'one\ntwo\nthree\n', 'src/deep/b.ts': 'export {}\n', 'README.md': '# demo\n', 'node_modules/x/i.js': 'x',
    '.gitignore': '.env.local\nnode_modules\n', '.env.local': 'TOKEN=marker-not-a-real-secret\n', 'run.sh': '#!/bin/sh\necho hi\n',
  };
  for (const [f, c] of Object.entries(files)) fs.writeFileSync(path.join(PROJ, f), c);
  fs.chmodSync(path.join(PROJ, 'run.sh'), 0o755);
  fs.symlinkSync('src/a.ts', path.join(PROJ, 'link'));
  git('init', '-q');
  git('add', '-A');
  git('commit', '-qm', 'start');
  const gitFiles = snap(path.join(PROJ, '.git'), []);
  const start = snap(PROJ);

  // ---- 1. a destructive turn ----
  let w = win();
  await w.waitFor(/\$ /);
  type(w, 'claude\r');
  await w.waitFor(/new conversation/);
  const p1 = paneIds()[0];
  await waitFor(() => fs.existsSync(path.join(env.KEEPTTY_HOME, 'undo')));
  const rm = 'rm -rf src .env.local run.sh link && printf "%s" new > notes.txt && echo more >> README.md';
  type(w, 'turn clean up the old files\r');
  await w.waitFor(/\[turn started\]/);
  type(w, `bash ${rm}\r`);
  await w.waitFor(/bash-done\[0\]/);
  const after = snap(PROJ);
  type(w, 'done\r');
  check('a finished turn says how much it changed', await w.waitFor(/claude changed 7 files, 5 deleted · C-b u to review or undo/), (w.text().match(/claude changed[^\n]*/) || [''])[0].trim());
  check('the daemon remembers it', (await waitFor(() => u(p1).last))?.[1] === 7, JSON.stringify(u(p1).last));

  // ---- 2. the screen ----
  type(w, `${CB}u`);
  const seen = await w.waitFor(/7 files, 5 deleted.*clean up the old files/);
  check('Ctrl-b u shows the turn, its prompt and its files', seen && /deleted\s+\.env\.local/.test(w.text()) && /added\s+notes\.txt/.test(w.text()) && /changed\s+README\.md\s+\+1 −0/.test(w.text()));
  check('the status line shows the keys', await w.waitFor(/u undo it · Enter choose files/));
  await w.settle(300, 2000);
  w.saveHtml(path.join(OUT, '20-undo.html'), 'keeptty undo: what one turn of the agent changed', []);
  type(w, 'u');
  check('`u` puts everything back', await w.waitFor(/undone: put 6 files back, removed 1 file it had added/));
  check('exactly as before: contents, modes, the link, the git-ignored file', snap(PROJ) === start, snap(PROJ) === start ? '' : `\n${snap(PROJ)}\n--- want\n${start}`);
  await w.settle(300, 2000);
  w.saveHtml(path.join(OUT, '21-undone.html'), 'keeptty undo: the same turn, put back', []);
  type(w, 'r');
  check('`r` redoes it', (await w.waitFor(/redone: /)) && snap(PROJ) === after);
  await waitFor(() => state().undo[0]?.busy === false);
  type(w, 'r');
  await w.waitFor(/nothing to redo/);

  // ---- 3. choosing files ----
  type(w, 'G'); // the oldest step: the turn
  await sleep(200);
  type(w, '\r');
  check('Enter lists the files with ticks', await w.waitFor(/7 of 7 ticked/));
  type(w, 'a');
  await w.waitFor(/0 of 7 ticked/);
  type(w, ' '); // .env.local
  await w.waitFor(/1 of 7 ticked/);
  type(w, 'gjjj'); // README.md is the second; go somewhere and look at a diff
  await sleep(150);
  type(w, 'gj\r');
  check('Enter on a file shows what changed', await w.waitFor(/README\.md \(changed\)[\s\S]*\+ more/));
  type(w, '\x1b');
  await w.waitFor(/1 of 7 ticked/);
  type(w, 'u');
  await w.waitFor(/undone: put 1 file back/);
  check('only the ticked file came back', fs.existsSync(path.join(PROJ, '.env.local')) && !fs.existsSync(path.join(PROJ, 'src')));
  type(w, '\x1b');
  await waitFor(() => state().undo.length === 0);

  // ---- 4. the command ----
  let r = run(PROJ, 'undo', 'list');
  check('`keeptty undo list`', r.status === 0 && /claude %1\s+7 files, 5 deleted.*part undone.*clean up the old files/.test(r.stdout), r.stdout.trim().split('\n').at(-1));
  const n = Number(r.stdout.match(/#(\d+)[^\n]*clean up/)[1]);
  r = run(PROJ, 'undo', 'show', String(n), 'README.md');
  check('`keeptty undo show` prints the lines', r.status === 0 && /README\.md \(changed\)/.test(r.stdout) && /^\+ more$/m.test(r.stdout) && !/src\//.test(r.stdout));
  let was = snap(PROJ);
  r = run(PROJ, 'undo');
  check('without a terminal, `keeptty undo` only shows what it would do', /Add -y/.test(r.stdout) && snap(PROJ) === was, r.stdout.trim().split('\n').at(-1));
  r = run(path.join(PROJ, 'node_modules'), 'undo', '-y');
  check('`keeptty undo -y` puts the rest back, from any folder of the project', r.status === 0 && snap(PROJ) === start, r.stdout.trim().split('\n').at(-2));
  r = run(PROJ, 'undo', '-y');
  check('nothing left to undo', r.status === 1 && /Nothing to undo/.test(r.stdout));
  r = run(PROJ, 'redo');
  check('`keeptty redo`', r.status === 0 && snap(PROJ) === was);
  run(PROJ, 'undo', '-y');
  check('git was never touched', snap(path.join(PROJ, '.git'), []) === gitFiles && git('status', '--short').stdout === '');

  // ---- 5. your later edits ----
  let marks = 0;
  const turn = async (prompt, ...cmds) => {
    type(w, `turn ${prompt}\r`);
    await waitFor(() => u(p1).open);
    for (const c of cmds) {
      // The command says it ran in a file outside the project: on a busy computer the screen
      // can't tell.
      const mark = path.join(T, `ran-${++marks}`);
      type(w, `${c}; echo > ${mark}\r`);
      await waitFor(() => fs.existsSync(mark), 15000);
      await sleep(150);
    }
  };
  const finish = async () => {
    const before = JSON.stringify(u(p1).last);
    type(w, 'done\r');
    await waitFor(() => !u(p1).open && JSON.stringify(u(p1).last) !== before);
  };
  await turn('rewrite a', 'bash echo agent > src/a.ts; echo agent > src/c.ts');
  await finish();
  fs.writeFileSync(path.join(PROJ, 'src/c.ts'), 'my own work\n');
  r = run(PROJ, 'undo', '-y');
  check('a file you changed after the turn stays', fs.readFileSync(path.join(PROJ, 'src/c.ts'), 'utf8') === 'my own work\n' && fs.readFileSync(path.join(PROJ, 'src/a.ts'), 'utf8') === files['src/a.ts'] && /c\.ts.*changed again after this/.test(r.stdout), r.stdout.match(/left.*/)?.[0]);
  fs.rmSync(path.join(PROJ, 'src/c.ts'));

  // ---- 6. the first tool waits for the copy ----
  let hold = busy(1500);
  await held(hold);
  await turn('wait for the copy', 'bash rm README.md');
  let waited = Number(w.text().match(/waited=(\d+)/g).at(-1).slice(7));
  await finish();
  check('the first tool waits until the copy is done', waited > 700 && waited < 3500, `${waited} ms`);
  run(PROJ, 'undo', '-y');
  check('so the turn goes back whole', snap(PROJ) === start);
  await turn('no wait', 'bash true');
  waited = Number(w.text().match(/waited=(\d+)/g).at(-1).slice(7));
  check('normally the hook adds next to nothing', waited < 300, `${waited} ms`);
  type(w, 'done\r');
  await waitFor(() => !u(p1).open);
  hold = busy(7000);
  await held(hold);
  await turn('a very slow copy', 'bash true');
  waited = Number(w.text().match(/waited=(\d+)/g).at(-1).slice(7));
  check('and an agent is never held longer than about 4 s', waited > 3000 && waited < 4900, `${waited} ms`);
  hold.kill();
  type(w, 'done\r');
  await waitFor(() => !u(p1).open);

  // ---- 6a. changes that belong to no turn ----
  await turn('build it in the background');
  type(w, 'later sleep 2; rm -rf src; echo late > late.txt\r');
  await w.waitFor(/left running/);
  type(w, 'done\r');
  await waitFor(() => !u(p1).open);
  const early = snap(PROJ) === start;
  await waitFor(() => fs.existsSync(path.join(PROJ, 'late.txt')));
  await sleep(200);
  was = snap(PROJ);
  r = run(PROJ, 'undo', '-y');
  const step = r.stdout.match(/But step (\d+) changed 3 files, 2 deleted in between turns/)?.[1];
  check('what a background command did after the turn is found, not undone by itself', early && step && r.status === 1 && snap(PROJ) === was, r.stdout.trim().split('\n').at(-1));
  check('and undo says whose work it may be', /your own edits, or the work of `sleep 2; rm -rf src; echo late > late.txt`, which claude in %\d+ left running/.test(r.stdout));
  type(w, `${CB}u`);
  await w.waitFor(/in between/);
  type(w, 'gu');
  check('on the screen, `u` alone doesn’t touch it either', (await w.waitFor(/these may be your own edits: press Enter/)) && snap(PROJ) === was);
  await w.settle(300, 2000);
  w.saveHtml(path.join(OUT, '23-between.html'), 'keeptty undo: what changed in between turns is a step of its own', []);
  type(w, '\r');
  await w.waitFor(/3 of 3 ticked/);
  type(w, 'u');
  check('chosen on purpose, it goes back', (await w.waitFor(/undone: put 2 files back, removed 1 file/)) && snap(PROJ) === start);
  type(w, '\x1b');
  await waitFor(() => state().undo.length === 0);

  // ---- 6b. you interrupt the agent, then work yourself ----
  await turn('half a job', 'bash rm run.sh');
  type(w, '\x1b');
  await sleep(300);
  const still = u(p1).open;
  type(w, 'interrupted\r');
  check('Esc in the middle of a turn ends it, once the agent stopped', still && (await waitFor(() => !u(p1).open, 4000)) && state().panes[p1].agent.state === 'idle', state().panes[p1].agent.state);
  await sleep(300);
  fs.writeFileSync(path.join(PROJ, 'README.md'), 'written by me after Esc\n');
  r = run(PROJ, 'undo', '-y');
  check('so your own edits after it aren’t the agent’s', fs.existsSync(path.join(PROJ, 'run.sh')) && fs.readFileSync(path.join(PROJ, 'README.md'), 'utf8') === 'written by me after Esc\n', r.stdout.trim().split('\n').at(-2));
  fs.writeFileSync(path.join(PROJ, 'README.md'), files['README.md']);

  // "No" to a permission question: the same line in the transcript, no Esc, no hook.
  await turn('said no', 'bash rm link');
  type(w, 'interrupted\r');
  check('a No to a question ends the turn too', (await waitFor(() => !u(p1).open, 4000)) && state().panes[p1].agent.state === 'idle', state().panes[p1].agent.state);
  run(PROJ, 'undo', '-y');
  await turn('has a question');
  type(w, 'asks Which colour?\r');
  await w.waitFor(/\[noticed\]/);
  const asks = state().panes[p1].agent;
  check('a question from Claude shows as one at once, in its own words', asks.state === 'blocked' && asks.msg === 'Which colour?', JSON.stringify([asks.state, asks.msg]));
  type(w, 'answered\r');
  check('and answered, it works on', await waitFor(() => state().panes[p1].agent.state === 'working'), state().panes[p1].agent.state);
  type(w, 'done\r');
  await waitFor(() => !u(p1).open);

  // ---- 6c. a live upgrade in the middle of a turn ----
  await turn('half way', 'bash rm run.sh');
  const pid = state().pid;
  const next = path.join(T, 'next-keeptty');
  fs.copyFileSync(BIN, next);
  fs.chmodSync(next, 0o755);
  run(T, 'upgrade', '--to', next);
  await waitFor(() => state().upgraded, 10000);
  type(w, 'bash rm link\r');
  await waitFor(() => !fs.existsSync(path.join(PROJ, 'link')));
  await sleep(200);
  type(w, 'done\r');
  await waitFor(() => u(p1).last);
  r = run(PROJ, 'undo', '-y');
  check('a live `keeptty upgrade` in the middle of a turn keeps it whole', snap(PROJ) === start && state().upgraded, `pid ${pid} → ${state().pid}, ${r.stdout.trim().split('\n').at(-2)}`);

  // ---- 7. killed in the middle of a turn ----
  await turn('a turn that never ends', 'bash rm -rf src');
  const gone = !fs.existsSync(path.join(PROJ, 'src'));
  process.kill(Number(fs.readFileSync(path.join(env.KEEPTTY_HOME, 'keepttyd.pid'), 'utf8')), 'SIGKILL');
  await sleep(300);
  await w.kill();
  r = run(PROJ, 'undo', '-y');
  check('with keeptty dead, `keeptty undo` still puts the turn back', gone && r.status === 0 && snap(PROJ) === start, `deleted ${gone}, ${r.stdout.trim().split('\n').slice(-2)[0]}`);

  // ---- 8. an agent without hooks ----
  w = win();
  await w.waitFor(/resumed conversation|\$ /, 10000);
  type(w, `${CB}c`);
  await waitFor(() => paneIds().length === 2);
  const p2 = paneIds()[1];
  await w.waitFor(/\$ $/m);
  type(w, 'codex\r');
  await w.waitFor(/fake codex ready/);
  await waitFor(() => state().panes[p2].agent?.kind === 'codex');
  await sleep(4600); // quiet: idle
  // Silent for longer than keeptty waits before it calls the agent idle, then destructive.
  type(w, 'sleep 5; rm README.md; echo codex > src/by-codex.ts\r');
  await w.waitFor(/codex did it/);
  await waitFor(() => u(p2).last, 9000);
  r = run(PROJ, 'undo', '-y');
  check('a turn of an agent without hooks is undone too', snap(PROJ) === start && /codex %/.test(r.stdout), r.stdout.trim().split('\n')[1]);

  // ---- 9. two agents at once ----
  await w.kill();
  run(T, 'kill-server');
  w = win(PROJ, '-t', 'two');
  await w.waitFor(/\$ /);
  type(w, 'claude\r');
  await w.waitFor(/new conversation/);
  const a = paneIds()[0];
  type(w, `${CB}%`);
  await waitFor(() => paneIds().length === 2);
  const b = paneIds()[1];
  await sleep(500);
  const send = (id, s) => run(T, 'send', '-t', `%${id}`, s, 'Enter');
  send(b, 'claude');
  await waitFor(() => state().panes[b].agent?.kind === 'claude');
  await sleep(300);
  for (const [id, s] of [[a, 'turn one'], [b, 'turn two'], [a, 'edit src/a.ts by-one'], [b, 'edit two.txt by-two'], [b, 'bash echo ? > who.txt']]) {
    send(id, s);
    await sleep(450);
  }
  await waitFor(() => fs.existsSync(path.join(PROJ, 'who.txt')));
  await sleep(300);
  for (const id of [b, a]) {
    send(id, 'done');
    await waitFor(() => u(id).last && !u(id).open);
  }
  const ls = JSON.parse(run(PROJ, 'undo', 'list', '--json').stdout).turns;
  const one = ls.find((t) => t.pane === a);
  r = run(PROJ, 'undo', String(one.n), '-y');
  check(
    'with two agents in one folder, undo takes back only what is certainly that agent’s',
    fs.readFileSync(path.join(PROJ, 'src/a.ts'), 'utf8') === files['src/a.ts'] && fs.existsSync(path.join(PROJ, 'two.txt')) && fs.existsSync(path.join(PROJ, 'who.txt')) && /could be|not by this agent/.test(r.stdout),
    r.stdout.match(/left.*/g)?.join(' / '),
  );
  r = run(PROJ, 'undo', String(one.n), 'who.txt', '-y');
  check('and more when you name it', !fs.existsSync(path.join(PROJ, 'who.txt')) && fs.existsSync(path.join(PROJ, 'two.txt')));

  // ---- 10. the copies ----
  const store = path.join(env.KEEPTTY_HOME, 'undo');
  const all = [];
  const walk = (d) => fs.readdirSync(d, { withFileTypes: true }).forEach((e) => (e.isDirectory() ? walk(path.join(d, e.name)) : all.push(path.join(d, e.name))));
  walk(store);
  const leaks = all.filter((f) => /marker-not|by-codex|clean up the old|\/proj/.test(fs.readFileSync(f, 'latin1')));
  check('saved copies, names and prompts are encrypted', all.length > 20 && leaks.length === 0, `${all.length} files`);
  r = run(PROJ, 'undo', 'status');
  check('`keeptty undo status` shows what is kept', /undo is on: kept 7 days/.test(r.stdout) && /proj/.test(r.stdout), r.stdout.trim().split('\n').at(-1).trim());
  const steps = () => JSON.parse(run(PROJ, 'undo', 'list', '--json').stdout).turns.length;
  const had = steps();
  run(T, 'history', 'off', '-t', `%${a}`);
  send(a, 'turn private');
  send(a, 'bash echo y > y.txt');
  send(a, 'done');
  await waitFor(() => fs.existsSync(path.join(PROJ, 'y.txt')));
  await sleep(500);
  check('a pane with history off isn’t copied either', steps() === had && /history is off/.test(u(a).off || ''), u(a).off);
  run(T, 'history', 'on', '-t', `%${a}`);
  fs.writeFileSync(env.KEEPTTY_CONFIG, '[undo]\nkeep = false\n');
  run(T, 'config', 'reload');
  r = run(PROJ, 'undo', 'forget', '-y');
  check('`keeptty undo forget` deletes them', r.status === 0 && fs.readdirSync(store).length === 0);
  send(a, 'turn unseen');
  send(a, 'bash echo x > x.txt');
  send(a, 'done');
  await waitFor(() => fs.existsSync(path.join(PROJ, 'x.txt')));
  await sleep(500);
  check('with undo.keep = false nothing is copied', fs.readdirSync(store).length === 0 && /undo is off/.test(u(a).off || ''), u(a).off);
  await w.kill();
} catch (e) {
  check('no exception', false, e.stack);
} finally {
  try {
    run(T, 'kill-server');
  } catch {}
  const bad = results.filter((r) => !r.ok).length;
  console.log(`\n${results.length - bad}/${results.length} passed`);
  if (process.env.KEEP) console.log(T);
  else fs.rmSync(T, { recursive: true, force: true });
  process.exit(bad ? 1 : 0);
}
