// End-to-end test of keeptty's tmux shim: Claude Code agent teams open their teammates as
// keeptty panes. A fake Claude lead (e2e/fake-claude.mjs, $0) drives tmux with exactly the
// commands, in exactly the order, that Claude Code 2.1.104's TmuxBackend uses.
// Isolated temp HOME and KEEPTTY_HOME; the only real tmux touched is a throwaway server on
// its own socket (-L keeptty-test-<pid>), stopped at the end.
//
//   node e2e/team.mjs            (after `cargo build --release`)
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';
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

const base = process.env.KEEPTTY_E2E_DIR || fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-team-'));
const T = fs.realpathSync(base);
const HOME = path.join(T, 'home');
const PROJ = path.join(T, 'proj');
const FAKEBIN = path.join(T, 'fakebin');
for (const d of [HOME, PROJ, FAKEBIN, OUT]) fs.mkdirSync(d, { recursive: true });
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
const win = () => openWindow({ cols: 150, rows: 42, env, cwd: HOME, command: BIN, args: ['attach'] });
const type = (w, s) => w.proc.write(s);
const capture = (id) => keeptty('capture', '-t', `%${id}`);
let LEAD = 1;
const lead = (cmd) => keeptty('send', '-t', `%${LEAD}`, '-l', cmd) + keeptty('send', '-t', `%${LEAD}`, 'Enter');

async function until(pred, ms = 10000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    try {
      const v = pred();
      if (v) return v;
    } catch {}
    await sleep(150);
  }
  return pred();
}
let tagN = 0;
/** Runs a shell command inside the lead (so it has Claude's environment); returns its output. */
async function sh(cmd) {
  const tag = `T${++tagN}x`;
  lead(`sh echo ${tag}; ${cmd}`);
  const line = await until(() => capture(LEAD).split('\n').find((l) => l.includes(`: ${tag} | `) || l.endsWith(`: ${tag}`)));
  return line ? line.slice(line.indexOf(tag) + tag.length).replace(/^ \| /, '') : undefined;
}
const mainWindow = (s) => s.sessions.find((x) => x.name === 'main').windows[0];
const rectOf = (w, id) => w.rects.find((r) => r[0] === id);
const after = (text, prefix) => {
  const m = text.split('\n').filter((l) => l.startsWith(prefix));
  return m.at(-1)?.slice(prefix.length).trim();
};

try {
  let w = win();
  check('keeptty starts', await w.waitFor(/\$ /));
  type(w, `cd "${PROJ}" && claude\r`);
  check('the team lead (fake Claude) starts through keeptty\'s claude wrapper', await w.waitFor(/new conversation/));
  LEAD = state().sessions[0].windows[0].active;

  // ---- 1. Claude believes it runs inside tmux, and that tmux is keeptty ----
  lead('env');
  const envLine = await until(() => after(capture(LEAD), 'tmux-env '));
  check(
    'Claude sees $TMUX pointing at keeptty, its own pane id, and true color kept',
    envLine === `TMUX=keeptty TMUX_PANE=%${LEAD} TRUECOLOR=1`,
    envLine,
  );
  const fmt = await sh("tmux -V; tmux display-message -p '#S:#I.#P #{pane_id} #{?pane_active,active,idle} #{window_id}'");
  check('tmux -V and tmux formats answer like tmux', /^tmux 3\.4 \| main:0\.0 %\d+ active @\d+$/.test(fmt || ''), fmt);

  // ---- 2. an agent team: three teammates ----
  lead('team researcher tester reviewer');
  const spawned = await until(() => {
    const t = capture(LEAD);
    const m = [...t.matchAll(/team-spawned (\w+) %(\d+)/g)];
    return m.length === 3 ? m.map((x) => ({ name: x[1], id: Number(x[2]) })) : null;
  });
  check('the lead spawned three teammates with tmux split-window', spawned?.length === 3, spawned?.map((m) => `${m.name}=%${m.id}`).join(' ') || capture(LEAD).split('\n').filter((l) => l.includes('team-')).join(' '));
  const mates = spawned || [];
  const byName = Object.fromEntries(mates.map((m) => [m.name, m.id]));
  let s = await until(() => {
    const s = state();
    return mates.every((m) => s.panes[m.id]?.agent?.explicit && s.panes[m.id]?.agent?.session_id) ? s : null;
  }, 15000);
  s = s || state();
  const mw = mainWindow(s);
  check('they are keeptty panes in the lead\'s window', mw.panes.length === 4 && mates.every((m) => mw.panes.includes(m.id)), `panes ${mw.panes.map((p) => `%${p}`).join(' ')}`);
  check(
    'each teammate runs in its pane (the command waited for the shell)',
    mates.every((m) => capture(m.id).includes(`teammate ${m.name} ready`)),
  );
  const ids = new Set(mates.map((m) => s.panes[m.id]?.agent?.session_id));
  check(
    'keeptty tracks each teammate as its own Claude, with its own conversation id',
    mates.every((m) => s.panes[m.id]?.agent?.kind === 'claude') && ids.size === 3 && !ids.has(s.panes[LEAD]?.agent?.session_id),
  );
  const L = rectOf(mw, LEAD);
  const R = mates.map((m) => rectOf(mw, m.id));
  check(
    'layout: lead on the left at 30%, teammates stacked on the right',
    L && L[1] === 0 && Math.abs(L[3] - 45) <= 1 && R.every((r) => r && r[1] === L[3] + 1 && r[3] === 150 - L[3] - 1),
    L ? `lead ${L[3]} cols, teammates at x=${R.map((r) => r?.[1]).join('/')}` : 'no rects',
  );
  check(
    'title lines name each teammate in its color',
    mw.opts['pane-border-status'] === 'top' &&
      mates.every((m) => s.panes[m.id].label === m.name && /fg=\w+/.test(s.panes[m.id].opts['window-style'] || '')) &&
      (await w.waitFor(/ researcher /)) &&
      / tester /.test(w.text()) &&
      / reviewer /.test(w.text()),
  );
  await w.settle(600, 4000);
  w.saveHtml(path.join(OUT, '05-agent-team.html'), 'keeptty: a Claude Code agent team (fake lead, $0); teammates open as keeptty panes with named, colored title lines');

  // ---- 3. hide, show and close a teammate (break-pane / join-pane / kill-pane) ----
  lead(`hide %${byName.tester}`);
  await until(() => after(capture(LEAD), `hidden %${byName.tester} `) !== undefined);
  s = state();
  const hidden = s.sessions.find((x) => x.name === 'claude-hidden');
  check(
    'hiding a teammate moves it to the claude-hidden session (still running)',
    hidden && hidden.windows.some((x) => x.panes.includes(byName.tester)) && mainWindow(s).panes.length === 3 && s.panes[byName.tester]?.agent,
  );
  check('your window stays on the team session', JSON.stringify(s.attached) === '["main"]', JSON.stringify(s.attached));
  lead(`show %${byName.tester}`);
  await until(() => after(capture(LEAD), `shown %${byName.tester} `) !== undefined);
  s = state();
  const shown = mainWindow(s);
  check(
    'showing it joins it back into the team window, layout rebalanced',
    shown.panes.length === 4 && shown.panes.includes(byName.tester) && Math.abs(rectOf(shown, LEAD)[3] - 45) <= 1,
  );
  lead(`kill %${byName.reviewer}`);
  await until(() => !state().panes[byName.reviewer]);
  check('kill-pane closes a teammate', !state().panes[byName.reviewer] && mainWindow(state()).panes.length === 3);

  // ---- 4. copy, passthrough ----
  lead('copy hello from claude');
  await until(() => after(capture(LEAD), 'copied ') !== undefined);
  const buf = await sh('tmux show-buffer');
  check("Claude's copy (tmux load-buffer -w -) works", buf === 'hello from claude' && state().buffers.length >= 1, buf);
  lead('pass');
  await until(() => state().panes[LEAD].title === 'passthrough-title');
  check('escape codes Claude wraps for tmux (passthrough) are unwrapped', state().panes[LEAD].title === 'passthrough-title');

  // ---- 5. `claude --worktree --tmux`: a new session, and your window switches to it ----
  const pre = await sh('tmux show-options -g prefix; tmux has-session -t wt; echo rc=$?');
  check('show-options and has-session answer like tmux', /^prefix C-b \| rc=1/.test(pre || ''), pre);
  lead(`sh tmux new-session -d -s wt -c "${PROJ}" -- sh -c 'echo hi-from-worktree; sleep 60' && tmux switch-client -t wt && echo switched`);
  s = await until(() => {
    const s = state();
    return JSON.stringify(s.attached) === '["wt"]' ? s : null;
  });
  check('new-session + switch-client moves your window to the new session', !!s, JSON.stringify(state().attached));
  check('the new session runs its command in the right folder', await w.waitFor(/hi-from-worktree/), state().panes[state().sessions.find((x) => x.name === 'wt')?.windows[0].panes[0]]?.cwd?.replace(T, '<tmp>'));
  lead('sh tmux switch-client -t main && echo back');
  await until(() => JSON.stringify(state().attached) === '["main"]');
  check('switch-client back', JSON.stringify(state().attached) === '["main"]');

  // ---- 6. safety ----
  const pid = daemonPid();
  const ks = await sh('tmux kill-server; echo rc=$?');
  let alive = true;
  try {
    process.kill(pid, 0);
  } catch {
    alive = false;
  }
  check("an agent's `tmux kill-server` can't stop keeptty", alive && /won't stop/.test(ks || ''), ks);
  const realTmux = ['/opt/homebrew/bin/tmux', '/usr/local/bin/tmux', '/usr/bin/tmux'].find((p) => fs.existsSync(p));
  if (realTmux) {
    const sock = `keeptty-test-${process.pid}`;
    const shimEnv = { ...env, PATH: `${path.join(env.KEEPTTY_HOME, 'bin')}:${path.dirname(realTmux)}:/usr/bin:/bin` };
    delete shimEnv.TMUX;
    const shim = (...a) => spawnSync(path.join(env.KEEPTTY_HOME, 'bin', 'tmux'), a, { env: shimEnv, encoding: 'utf8', timeout: 10000 });
    const made = shim('-L', sock, '-f', '/dev/null', 'new-session', '-d', '-s', 'iso');
    const ls = shim('-L', sock, 'ls');
    const plain = shim('-V');
    shim('-L', sock, 'kill-server');
    check(
      'outside Claude, `tmux` is your real tmux (isolated test socket)',
      made.status === 0 && /^iso:/.test(ls.stdout) && !state().sessions.some((x) => x.name === 'iso') && /^tmux \d/.test(plain.stdout),
      `${ls.stdout.trim().split(':')[0]} on -L ${sock}`,
    );
  } else {
    check('outside Claude, `tmux` is your real tmux (skipped: no tmux installed)', true);
  }

  // ---- 7. crash and restore: titles stay, teammates are not resumed on their own ----
  const tester = byName.tester;
  // keeptty saves its state every 2 s; crash only once the teammate is in the saved state.
  await until(() => {
    // state.json is encrypted (M6); keeptty decrypts it for the test.
    const saved = JSON.parse(execFileSync(BIN, ['__decrypt', path.join(env.KEEPTTY_HOME, 'state.json')], { env, encoding: 'utf8' }));
    return /--agent-id/.test(saved.panes[String(tester)]?.fg?.args || '');
  });
  process.kill(daemonPid(), 'SIGKILL');
  // Wait until the old daemon is really gone, or the new window may reach it as it dies.
  await w.waitFor(/lost the connection/, 3000);
  w.kill();
  w = win();
  s = await until(() => {
    const s = state();
    return s.panes[LEAD]?.agent ? s : null;
  }, 15000);
  s = s || state();
  check(
    'after a crash: team window, title lines and teammate names come back',
    mainWindow(s).opts['pane-border-status'] === 'top' && s.panes[tester]?.label === 'tester',
  );
  check('the lead resumes its conversation', /resumed conversation/.test(capture(LEAD)));
  check(
    'teammates are not resumed alone (the lead starts new ones); Ctrl-b r can',
    !s.panes[tester]?.pending_input && !!s.panes[tester]?.rerun && /teammate tester stopped with its team/.test(capture(tester)),
    `pending=${JSON.stringify(s.panes[tester]?.pending_input)} rerun=${s.panes[tester]?.rerun ? 'yes' : 'no'} note=${capture(tester).split('\n').filter((l) => l.includes('keeptty restored') || l.includes('stopped') || l.includes('was running')).map((l) => l.trim().slice(0, 90)).join(' / ').replace(T, '<tmp>')}`,
  );
  await w.settle(600, 4000);
  w.kill();
} catch (e) {
  check(`no crash in the test itself: ${e.message}`, false);
} finally {
  try {
    keeptty('kill-server');
  } catch {}
}

const passed = results.filter((r) => r.ok).length;
console.log(`\n${passed}/${results.length} passed`);
const md = [
  '',
  '## Agent teams through the tmux shim ($0, fake Claude lead)',
  '',
  `${new Date().toISOString()} · ${passed}/${results.length} passed · the fake lead runs the same tmux commands, in the same order, as Claude Code 2.1.104`,
  '',
  '| | Check | Detail |',
  '|---|---|---|',
  ...results.map((r) => `| ${r.ok ? '✅' : '❌'} | ${r.name} | ${String(r.detail).replace(/\|/g, '\\|')} |`),
  '',
].join('\n');
const resFile = path.join(OUT, 'RESULTS.md');
const prev = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').replace(/\n## Agent teams through the tmux shim[\s\S]*?(?=\n## |$)/, '') : '';
fs.writeFileSync(resFile, prev.trimEnd() + '\n' + md);
if (!process.env.KEEPTTY_E2E_KEEP && !process.env.KEEPTTY_E2E_DIR) fs.rmSync(T, { recursive: true, force: true });
process.exit(passed === results.length ? 0 : 1);
