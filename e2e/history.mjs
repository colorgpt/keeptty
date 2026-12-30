// End-to-end test of M5: every pane's history kept, searchable, replayable; time travel;
// the usage meter. Isolated temp HOME and KEEPTTY_HOME, fake Claude ($0, no API calls).
//
//   node e2e/history.mjs            (after `cargo build --release`)
//
// Checks:
//  1. output is archived with timestamps as the journal rolls over (fast checkpoints here)
//  2. `keeptty search` finds text in panes (exit 0) and says when nothing matches (exit 1)
//  3. Ctrl-b / searches everything in the app; Enter time-travels to the moment, highlighted
//  4. time travel: ← → moments, [ ] minutes, q back to live; `keeptty replay --at` prints a past screen
//  5. scroll mode: / finds a line in the scrollback and scrolls to it; n finds the next one
//  6. the usage meter: fake Claude's tokens -> "≈$ today" in the status bar, context 85% warning,
//     `keeptty usage` per pane
//  7. conversations are searchable; Enter on one reopens it with `claude --resume`
//  8. a closed pane's history stays: listed, searchable, replayable; `--clear` deletes it
//  9. asciinema export; history survives a daemon restart (same pane uid)
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { openWindow } from '../../proof/tools/window.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const OUT = path.join(HERE, 'out');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
function check(name, ok, detail = '') {
  results.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`);
}

const base = process.env.KEEPTTY_E2E_DIR || fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-hist-'));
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
  KEEPTTY_CHECKPOINT_SECS: '2',
  KEEPTTY_USAGE_SECS: '1',
};
const run = (...args) => spawnSync(BIN, args, { env, encoding: 'utf8', timeout: 15000, cwd: T });
const keeptty = (...args) => execFileSync(BIN, args, { env, encoding: 'utf8', timeout: 15000, cwd: T }).trim();
const state = () => JSON.parse(keeptty('json'));
const win = () => openWindow({ cols: 150, rows: 40, env, cwd: HOME, command: BIN, args: ['attach'] });
const type = (w, s) => w.proc.write(s);
const CB = '\x02';
const REDACT = [];
const histDir = () => path.join(env.KEEPTTY_HOME, 'history');
const segFiles = () => (fs.existsSync(histDir()) ? fs.readdirSync(histDir()).flatMap((d) => (fs.statSync(path.join(histDir(), d)).isDirectory() ? fs.readdirSync(path.join(histDir(), d)) : [])) : []);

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

try {
  // ---- 1. archive ----
  let w = win();
  check('keeptty starts and draws a shell', await w.waitFor(/\$ /));
  type(w, `echo alpha-marker-one\r`);
  await w.waitFor(/^alpha-marker-one/m);
  type(w, `for i in $(seq 1 300); do echo "row $i of the long output"; done\r`);
  await w.waitFor(/row 300 of/);
  const t1 = Date.now();
  await sleep(3500);
  type(w, `echo bravo-marker-two\r`);
  await w.waitFor(/^bravo-marker-two/m);
  const ok1 = await waitFor(() => segFiles().filter((f) => f.endsWith('.seg.zst')).length >= 1 && segFiles().includes('meta.json'), 8000);
  const files = segFiles();
  check('output is archived as timestamped segments with a text index', ok1, `${files.filter((f) => f.endsWith('.seg.zst')).length} segments, ${files.filter((f) => f.endsWith('.txt.zst')).length} indexes`);
  let s = state();
  const p1 = s.sessions[0].windows[0].panes[0];
  check('each pane has a stable history id', /^\d+-\d+$/.test(s.panes[p1].uid), s.panes[p1].uid);

  // ---- 2. CLI search ----
  const sr = run('search', 'alpha-marker-one');
  check('`keeptty search` finds text in a pane', sr.status === 0 && /%1 shell/.test(sr.stdout) && /alpha-marker-one/.test(sr.stdout), sr.stdout.split('\n').slice(0, 2).join(' / '));
  const none = run('search', 'zebra-never-printed');
  check('`keeptty search` with no match exits 1', none.status === 1 && /nothing found/.test(none.stdout));
  const live = run('search', 'bravo-marker-two', '--panes');
  check('search also covers the newest minute (not yet archived)', live.status === 0 && /bravo-marker-two/.test(live.stdout));

  // ---- 3. in-app search -> time travel ----
  type(w, `${CB}/`);
  check('Ctrl-b / opens the search prompt', await w.waitFor(/search all history and conversations:/));
  type(w, 'alpha-marker');
  type(w, '\r');
  check('results box lists matches', await w.waitFor(/found for “alpha-marker”/), (w.text().match(/\d+ found for “alpha-marker”/) || [''])[0]);
  await w.settle(300, 2000);
  w.saveHtml(path.join(OUT, '08-search.html'), 'keeptty M5: Ctrl-b / searched every pane’s history and every Claude/Codex conversation', REDACT);
  type(w, '\r');
  s = await waitFor(() => {
    const st = state();
    return st.panes[p1].travel_at ? st : null;
  });
  check('Enter time-travels to that moment', s && s.panes[p1].travel_at && s.panes[p1].travel_at <= t1 + 1000, s ? new Date(s.panes[p1].travel_at).toISOString() : 'no travel');
  check('the found line is highlighted', s && s.panes[p1].sel_line !== null && /alpha-marker-one/.test(w.text()));
  check('status bar shows the time travel keys', await w.waitFor(/time travel: ← →/));
  await w.settle(300, 2000);
  w.saveHtml(path.join(OUT, '09-time-travel.html'), 'keeptty M5: time travel — the pane as it was when "alpha-marker-one" printed, the match highlighted', REDACT);

  // ---- 4. time travel keys ----
  const at0 = s.panes[p1].travel_at;
  type(w, '\x1b[C'); // →
  await sleep(300);
  type(w, '\x1b[C');
  s = await waitFor(() => {
    const st = state();
    return st.panes[p1].travel_at > at0 ? st : null;
  });
  check('→ steps to a later moment', s && s.panes[p1].travel_at > at0, s ? `+${s.panes[p1].travel_at - at0} ms` : '');
  type(w, 'G');
  await sleep(300);
  check('G goes to now (bravo is on screen)', await w.waitFor(/bravo-marker-two/, 3000));
  type(w, 'g');
  s = await waitFor(() => {
    const st = state();
    return st.panes[p1].travel_at < at0 + 500 ? st : null;
  });
  check('g goes to the oldest moment', s && s.panes[p1].travel_at <= at0 + 500);
  type(w, 'q');
  s = await waitFor(() => {
    const st = state();
    return st.panes[p1].travel_at == null ? st : null;
  });
  check('q returns to the live pane', !!s);
  // A second after the long output (times are whole seconds), before bravo was printed.
  const rp = run('replay', '-t', `%${p1}`, '--at', new Date(t1 + 1000).toTimeString().slice(0, 8));
  check('`keeptty replay --at` prints the screen as it was then', rp.status === 0 && /row 300 of/.test(rp.stdout) && !/bravo-marker-two/.test(rp.stdout), rp.stderr.trim());

  // ---- 5. find in scroll mode ----
  type(w, `${CB}[`);
  await sleep(200);
  type(w, '/');
  check('/ in scroll mode opens find', await w.waitFor(/find above:/));
  type(w, 'row 37 of\r');
  s = await waitFor(() => {
    const st = state();
    return st.panes[p1].offset > 0 && st.panes[p1].sel_line !== null ? st : null;
  });
  check('find scrolls to the match and highlights it', s && (await w.waitFor(/row 37 of/, 3000)), s ? `offset ${s.panes[p1].offset}` : '');
  w.saveHtml(path.join(OUT, '10-find.html'), 'keeptty M5: / in scroll mode found "row 37 of" in the scrollback and highlighted it', REDACT);
  const line0 = s?.panes[p1].sel_line;
  type(w, '/');
  type(w, 'row 2\r');
  await sleep(300);
  type(w, 'n');
  s = await waitFor(() => {
    const st = state();
    return st.panes[p1].sel_line !== null && st.panes[p1].sel_line < line0 ? st : null;
  });
  check('n finds the next match up', !!s, s ? `line ${line0} -> ${s.panes[p1].sel_line}` : '');
  type(w, 'q');
  await sleep(300);

  // ---- 6. usage ----
  type(w, `${CB}%`);
  await sleep(700);
  type(w, `cd "${PROJ}" && claude "fix the bug"\r`);
  check('fake Claude starts in a split', await w.waitFor(/fake claude args/));
  s = await waitFor(() => {
    const st = state();
    return Object.values(st.panes).some((p) => p.context_pct >= 80) && st.usage_today_usd > 0 ? st : null;
  }, 10000);
  const agentPane = s ? Object.entries(s.panes).find(([, p]) => p.agent)?.[0] : null;
  check('usage is read from the transcript', s && Math.abs(s.usage_today_usd - 0.226) < 0.001, s ? `$${s.usage_today_usd.toFixed(3)} (claude-opus-4-6 list prices)` : '');
  check('context fill is known per pane', s && s.panes[agentPane]?.context_pct === 85, s ? `%${agentPane} ${s.panes[agentPane]?.context_pct}%` : '');
  check('status bar warns about the full context and shows the cost today', await w.waitFor(/context 85% · ≈\$0\.23 today/, 5000));
  await w.settle(300, 2000);
  w.saveHtml(path.join(OUT, '11-usage.html'), 'keeptty M5: the status bar shows today’s estimated agent cost and warns that Claude’s context is 85% full', REDACT);
  const us = run('usage');
  check('`keeptty usage` lists today and each agent pane', us.status === 0 && /claude\s+\$0\.23/.test(us.stdout) && new RegExp(`%${agentPane}\\s+claude\\s+claude-opus-4-6\\s+context\\s+85%`).test(us.stdout), us.stdout.split('\n').find((l) => /context/.test(l))?.trim());

  // ---- 7. conversations ----
  const cs = run('search', 'off-by-one');
  check('`keeptty search` finds text in Claude conversations, with the resume command', cs.status === 0 && /In conversations/.test(cs.stdout) && /claude --resume [0-9a-f-]{36}/.test(cs.stdout));
  const sid = s.panes[agentPane].agent.session_id;
  // Stop the agent, then reopen its conversation from the search box.
  keeptty('send', '-t', `%${agentPane}`, 'C-c');
  await waitFor(() => !state().panes[agentPane].agent, 5000);
  type(w, `${CB}/`);
  await sleep(200);
  type(w, 'off-by-one\r');
  await w.waitFor(/found for “off-by-one”/);
  type(w, '\r');
  s = await waitFor(() => {
    const st = state();
    return Object.values(st.panes).some((p) => p.pending_input == null && p.agent?.session_id === sid && p !== st.panes[agentPane]) ? st : null;
  }, 10000);
  const reopened = s ? Object.entries(s.panes).find(([id, p]) => id !== agentPane && p.agent?.session_id === sid) : null;
  check('Enter on a conversation reopens it in a new window with claude --resume', reopened && /--resume/.test(keeptty('capture', '-t', `%${reopened[0]}`)), reopened ? `%${reopened[0]} resumed ${sid.slice(0, 8)}` : '');

  // ---- 8. closed panes ----
  keeptty('split', '-t', `%${p1}`, '-v');
  s = state();
  const p3 = Math.max(...Object.keys(s.panes).map(Number));
  keeptty('send', '-t', `%${p3}`, 'echo charlie-closed-pane', 'Enter');
  await sleep(600);
  keeptty('kill-pane', '-t', `%${p3}`);
  const closedUid = s.panes[p3].uid;
  const hist = await waitFor(() => {
    const r = run('history');
    return /closed/.test(r.stdout) ? r : null;
  });
  check('`keeptty history` lists the closed pane', hist && new RegExp(closedUid).test(hist.stdout), closedUid);
  const cl = run('search', 'charlie-closed-pane');
  check('a closed pane is still searchable', cl.status === 0 && /\(closed\)/.test(cl.stdout));
  const rc = run('replay', '-t', closedUid);
  check('a closed pane can be replayed', rc.status === 0 && /charlie-closed-pane/.test(rc.stdout));

  // ---- 9. export, restart, clear ----
  const cast = path.join(T, 'p1.cast');
  const ex = run('export', '-t', `%${p1}`, '-o', cast);
  const castLines = fs.existsSync(cast) ? fs.readFileSync(cast, 'utf8').trim().split('\n') : [];
  let castOk = false;
  try {
    const head = JSON.parse(castLines[0]);
    const evs = castLines.slice(1).map((l) => JSON.parse(l));
    castOk = head.version === 2 && head.width > 0 && evs.length > 5 && evs.every((e, i) => i === 0 || e[0] >= evs[i - 1][0]) && evs.some((e) => e[2].includes('alpha-marker-one'));
  } catch {}
  check('asciinema v2 export: valid, in order, has the output', ex.status === 0 && castOk, `${castLines.length - 1} events`);
  const uid1 = state().panes[p1].uid;
  w.kill();
  keeptty('kill-server', '--keep');
  w = win();
  await w.waitFor(/keeptty restored this pane/, 10000);
  s = state();
  check('a restored pane keeps its history id', s.panes[p1]?.uid === uid1, uid1);
  const after = run('search', 'alpha-marker-one');
  check('history from before the restart is still searchable', after.status === 0 && /%1 shell/.test(after.stdout));
  const clr = run('history', '--clear', '-t', closedUid);
  check('`keeptty history --clear -t` deletes one pane’s history', clr.status === 0 && !fs.existsSync(path.join(histDir(), closedUid)), clr.stdout.trim());

  // ---- 8. text on its way from the journal to the archive ----
  // A lot of output makes the archive slow to write, so searches hit that moment.
  const gapPane = Object.keys(state().panes)[0];
  let searched = 0, missed = 0, holes = 0, moves = 0;
  // The move can also come before `before` is read; then this pane, quiet now, has no other, so try again.
  for (let round = 1; moves < 3 && round <= 9; round++) {
    const mark = `gap-${round}-marker`;
    const gen = () => state().panes[gapPane].journal_gen;
    keeptty('send', '-t', `%${gapPane}`, '-l', `seq 1 150000; echo gap-${round}"-marker"`);
    keeptty('send', '-t', `%${gapPane}`, 'Enter');
    await waitFor(() => keeptty('capture', '-t', `%${gapPane}`).includes(`\n${mark}`), 20000);
    const before = gen();
    for (const end = Date.now() + 8000; Date.now() < end && gen() === before; ) { searched++; if (run('search', mark, '--panes').status !== 0) missed++; }
    if (gen() !== before) moves++;
    for (let i = 0; i < 4; i++) { searched++; if (run('search', mark, '--panes').status !== 0) missed++; }
    if (!run('replay', '-t', `%${gapPane}`).stdout.includes(mark)) holes++;
  }
  check('search never misses a line while it moves to the archive', moves === 3 && missed === 0 && holes === 0, `${missed} of ${searched} searches missed it, ${moves} moves`);
  let lost = 0;
  for (let i = 1; i <= 5; i++) {
    const id = keeptty('split', '-t', `%${gapPane}`).match(/%(\d+)/)[1];
    keeptty('send', '-t', `%${id}`, '-l', `seq 1 40000; echo bye-${i}"-marker"`);
    keeptty('send', '-t', `%${id}`, 'Enter');
    await waitFor(() => keeptty('capture', '-t', `%${id}`).includes(`\nbye-${i}-marker`), 20000);
    keeptty('kill-pane', '-t', `%${id}`);
    if (run('search', `bye-${i}-marker`, '--panes').status !== 0) lost++;
  }
  check('…nor right after its pane is closed', lost === 0, `${lost} of 5 missed`);
  w.kill();
} catch (e) {
  check('no crash in the test itself', false, String(e?.stack || e));
} finally {
  try {
    keeptty('kill-server');
  } catch {}
  const pass = results.filter((r) => r.ok).length;
  const md = [
    '## M5: history, search, time travel, usage ($0, fake Claude)',
    '',
    `${new Date().toISOString()} · ${pass}/${results.length} passed · isolated temp HOME and KEEPTTY_HOME · \`node e2e/history.mjs\``,
    '',
    '| | Check | Detail |',
    '|---|---|---|',
    ...results.map((r) => `| ${r.ok ? '✅' : '❌'} | ${r.name} | ${String(r.detail).replace(/\|/g, '\\|').replace(/\n/g, ' ')} |`),
    '',
  ].join('\n');
  const resFile = path.join(OUT, 'RESULTS.md');
  const prev = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').replace(/\n## M5: history[\s\S]*?(?=\n## |$)/, '') : '';
  fs.writeFileSync(resFile, prev.trimEnd() + '\n\n' + md);
  console.log(`\n${pass}/${results.length} passed`);
  if (!process.env.KEEPTTY_E2E_KEEP) fs.rmSync(T, { recursive: true, force: true });
  process.exit(pass === results.length ? 0 : 1);
}
