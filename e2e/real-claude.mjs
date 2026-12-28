// Smoke test with the REAL Claude Code, at $0: it starts Claude inside a keeptty pane, checks
// what keeptty learns, and quits without sending any message (so no API call is made).
// It uses your real HOME (Claude needs your login) but its own KEEPTTY_HOME, so it never
// touches a keeptty server you are using.
//
//   node e2e/real-claude.mjs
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
const check = (name, ok, detail = '') => {
  results.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`);
};

const KEEPTTY_HOME = fs.mkdtempSync(path.join(process.env.KEEPTTY_E2E_TMP || os.tmpdir(), 'keeptty-real-'));
const env = { ...process.env, KEEPTTY_HOME, KEEPTTY_NO_NOTIFY: '1', KEEPTTY_NO_CAFFEINATE: '1', KEEPTTY_NO_PBCOPY: '1', TERM: 'xterm-256color' };
for (const k of Object.keys(env)) if (/^(CLAUDE|ANTHROPIC|TMUX|KEEPTTY_PANE|OTEL_)/.test(k)) delete env[k];
const keeptty = (...a) => execFileSync(BIN, a, { env, encoding: 'utf8', timeout: 10000 }).trim();
const state = () => JSON.parse(keeptty('json'));
// Claude's welcome box shows the account name and email: mask them in the saved picture.
const REDACT = [/(?<=Welcome back )[^│!]+/, /[\w.+-]+@[\w-]+\.[\w.]+/, /(?<=· )[\w.+-]+@[\w.-]*/, /(?<=Organization: ).*/, /[\w.-]+@[\w.-]+(?=[\s%$#>])/, new RegExp(os.userInfo().username, 'g')];

let w;
try {
  w = openWindow({ cols: 140, rows: 40, env, cwd: path.resolve(HERE, '..'), command: BIN, args: ['attach'] });
  await w.settle(1500, 15000);
  const id = state().sessions[0].windows[0].active;
  check('your own shell (with your .zshrc) starts in a keeptty pane', state().panes[id].alive);
  keeptty('send', '-t', `%${id}`, 'claude', 'Enter');
  const up = await w.waitFor(/Claude Code|bypass permissions|for shortcuts|Welcome/, 30000);
  check('real Claude Code starts and draws', up);
  if (/trust (the files|this folder)/i.test(w.text())) {
    check('no folder-trust dialog', false, 'Claude asked to trust the folder; stopping without answering');
  }
  let s;
  for (let i = 0; i < 40; i++) {
    s = state();
    if (s.panes[id].agent?.session_id && s.panes[id].agent?.explicit) break;
    await sleep(250);
  }
  const a = s.panes[id].agent;
  check('keeptty sees Claude in the pane', a?.kind === 'claude', `pid ${a?.pid}`);
  const flagId = (a?.session_id && s.panes[id].fg?.args.match(/--session-id ([0-9a-f-]{36})/)?.[1]) || null;
  check("keeptty's wrapper started Claude with a known --session-id and the hooks file", !!flagId && /--settings/.test(s.panes[id].fg?.args ?? ''), flagId);
  check("Claude's own SessionStart hook reported the same id", a?.explicit && a?.session_id === flagId, `${a?.session_id} via ${a?.id_source}`);
  const log = fs.readFileSync(path.join(KEEPTTY_HOME, 'keepttyd.log'), 'utf8');
  const osc = log.match(/OSC 7501 [^\n]*/g) ?? [];
  check('Claude reports status over OSC 7501 inside keeptty (info only)', true, osc.length ? osc.slice(-1)[0] : 'none seen at startup');
  check('Claude turned on the kitty keyboard protocol (Shift+Enter) in its pane (info only)', true, s.panes[id].modes);
  // The wrapper tells Claude it runs inside tmux (keeptty's tmux), so agent teams open
  // teammates as keeptty panes. Claude must still start cleanly, and any tmux command it
  // runs on its own must work.
  await w.settle(800, 5000);
  const log2 = fs.readFileSync(path.join(KEEPTTY_HOME, 'keepttyd.log'), 'utf8');
  const tm = (log2.match(/tmux from %\d+: [^\n]*/g) ?? []).map((l) => l.replace(/^tmux from %\d+: /, ''));
  const tmErr = log2.match(/tmux error: [^\n]*/g) ?? [];
  check(
    "Claude starts cleanly believing it's inside tmux, and every tmux call it made worked",
    up && tmErr.length === 0,
    tm.length ? `it ran: ${[...new Set(tm)].join(' · ')}` : 'it ran no tmux commands at startup',
  );
  await w.settle(800, 5000);
  w.saveHtml(path.join(OUT, '04-real-claude.html'), 'keeptty (Rust) running the real Claude Code; keeptty knows its exact conversation id (account details masked)', REDACT);
  // Quit Claude without sending anything.
  keeptty('send', '-t', `%${id}`, 'C-c');
  await sleep(400);
  keeptty('send', '-t', `%${id}`, 'C-c');
  let gone = false;
  for (let i = 0; i < 30 && !gone; i++) {
    await sleep(200);
    gone = !state().panes[id].agent;
  }
  check('quitting Claude clears the agent from the pane', gone);
} catch (e) {
  check('no crash in the test itself', false, String(e?.stack || e));
} finally {
  try {
    w?.kill();
    keeptty('kill-server');
  } catch {}
  const html = fs.existsSync(path.join(OUT, '04-real-claude.html')) ? fs.readFileSync(path.join(OUT, '04-real-claude.html'), 'utf8') : '';
  const leaked = /@[\w-]+\.(com|io|org|net)/.test(html.replace(/claude-hooks\.json/g, '')) || html.includes(os.userInfo().username);
  check('saved picture has no email address or user name', !leaked);
  fs.rmSync(KEEPTTY_HOME, { recursive: true, force: true });
  const pass = results.filter((r) => r.ok).length;
  console.log(`\n${pass}/${results.length} passed`);
  // Replace this test's section (the other tests keep theirs).
  const resFile = path.join(OUT, 'RESULTS.md');
  const prevRes = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').replace(/\n## Real Claude Code smoke test[\s\S]*?(?=\n## |$)/g, '') : '';
  fs.writeFileSync(resFile, prevRes.trimEnd() + '\n');
  fs.appendFileSync(
    resFile,
    [
      '',
      `## Real Claude Code smoke test ($0, no message sent)`,
      '',
      `${new Date().toISOString()} · ${pass}/${results.length} passed`,
      '',
      '| | Check | Detail |',
      '|---|---|---|',
      ...results.map((r) => `| ${r.ok ? '✅' : '❌'} | ${r.name} | ${String(r.detail).replace(/\|/g, '\\|')} |`),
      '',
    ].join('\n'),
  );
  process.exit(pass === results.length ? 0 : 1);
}
