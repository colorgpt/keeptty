// PAID test: one real Claude Code agent team inside keeptty. It costs real API usage
// (a lead and two teammates on Sonnet, one short message each; well under $1), so it
// only runs with KEEPTTY_PAID_OK=1.
//
// It uses your real HOME (Claude needs your login) but its own KEEPTTY_HOME, so it never
// touches a keeptty or tmux server you are using. It watches the token use in the
// transcripts and stops everything if the estimate passes $0.80. It never answers a
// permission prompt: if one shows up, it stops.
//
//   KEEPTTY_PAID_OK=1 node e2e/real-team.mjs
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { openWindow } from './window.mjs';

if (process.env.KEEPTTY_PAID_OK !== '1') {
  console.error('This test spends real API usage. Run it with KEEPTTY_PAID_OK=1 if that's OK (about $1).');
  process.exit(2);
}
const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const OUT = path.join(HERE, 'out');
const CWD = path.resolve(HERE, '..');
const LIMIT_USD = 0.8;
const MAX_MS = 6 * 60 * 1000;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
const check = (name, ok, detail = '') => {
  results.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`);
};

const TMP = process.env.KEEPTTY_E2E_TMP || os.tmpdir();
const KEEPTTY_HOME = fs.mkdtempSync(path.join(TMP, 'keeptty-team-real-'));
const DEBUG = path.join(TMP, `real-team-debug-${Date.now()}.txt`);
const debug = (s) => fs.appendFileSync(DEBUG, `\n[${new Date().toISOString()}] ${s}\n`);
const env = { ...process.env, KEEPTTY_HOME, KEEPTTY_NO_NOTIFY: '1', KEEPTTY_NO_CAFFEINATE: '1', KEEPTTY_NO_PBCOPY: '1', TERM: 'xterm-256color' };
for (const k of Object.keys(env)) if (/^(CLAUDE|ANTHROPIC|TMUX|KEEPTTY_PANE|OTEL_)/.test(k)) delete env[k];
const keeptty = (...a) => execFileSync(BIN, a, { env, encoding: 'utf8', timeout: 10000 }).trim();
const state = () => JSON.parse(keeptty('json'));
const capture = (id) => {
  try {
    return keeptty('capture', '-t', `%${id}`);
  } catch {
    return '';
  }
};
const REDACT = [/(?<=Welcome back )[^│!]+/, /[\w.+-]+@[\w-]+\.[\w.]+/, /(?<=· )[\w.+-]+@[\w.-]*/, /(?<=Organization: ).*/, /[\w.-]+@[\w.-]+(?=[\s%$#>])/, new RegExp(os.userInfo().username, 'g')];

// ---- cost: read token use from the transcripts this run created ----
const HOME = os.homedir();
const projDir = path.join(HOME, '.claude', 'projects', CWD.replace(/[^a-zA-Z0-9]/g, '-'));
const PRICES = {
  // $ per million tokens: input, output, cache write, cache read (list API prices).
  haiku: [1, 5, 1.25, 0.1],
  sonnet: [3, 15, 3.75, 0.3],
  opus: [5, 25, 6.25, 0.5],
  'opus-old': [15, 75, 18.75, 1.5],
};
const priceOf = (model = '') =>
  /haiku/.test(model) ? PRICES.haiku : /sonnet/.test(model) ? PRICES.sonnet : /opus-4-(0|1)|opus-4-2025|claude-3/.test(model) ? PRICES['opus-old'] : /opus/.test(model) ? PRICES.opus : PRICES['opus-old'];
const t0 = Date.now();
function usage() {
  const files = [];
  const walk = (d, depth) => {
    if (!fs.existsSync(d)) return;
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
      const p = path.join(d, e.name);
      if (e.isDirectory() && depth < 3) walk(p, depth + 1);
      else if (e.name.endsWith('.jsonl') && fs.statSync(p).birthtimeMs >= t0 - 2000) files.push(p);
    }
  };
  walk(projDir, 0);
  const msgs = new Map();
  for (const f of files) {
    for (const l of fs.readFileSync(f, 'utf8').split('\n')) {
      if (!l.includes('"usage"')) continue;
      try {
        const j = JSON.parse(l);
        const m = j.message;
        if (m?.usage && m.id) msgs.set(m.id, { model: m.model, u: m.usage });
      } catch {}
    }
  }
  let usd = 0;
  const tok = { input: 0, output: 0, cache_write: 0, cache_read: 0 };
  const models = new Set();
  for (const { model, u } of msgs.values()) {
    const [pi, po, pw, pr] = priceOf(model);
    models.add(model);
    const i = u.input_tokens || 0,
      o = u.output_tokens || 0,
      w = u.cache_creation_input_tokens || 0,
      r = u.cache_read_input_tokens || 0;
    tok.input += i;
    tok.output += o;
    tok.cache_write += w;
    tok.cache_read += r;
    usd += (i * pi + o * po + w * pw + r * pr) / 1e6;
  }
  return { usd, tok, models: [...models], files: files.length, calls: msgs.size };
}

const listDir = (d) => (fs.existsSync(d) ? fs.readdirSync(d) : []);
const teamsBefore = new Set(listDir(path.join(HOME, '.claude', 'teams')));
const tasksBefore = new Set(listDir(path.join(HOME, '.claude', 'tasks')));
const TEAM = `keepttydemo${Math.floor(Math.random() * 900 + 100)}`;
const PROMPT =
  `This is a quick test of agent teams inside a terminal. Create an agent team named ${TEAM} with exactly two teammates, named alpha and beta, both on the sonnet model. ` +
  'Tell each teammate: use no tools at all, just send the team lead one short sentence saying hello and your name, then stop and wait. ' +
  'When both have replied, tell me in one line what each one said, then shut down both teammates and clean up the team. ' +
  'Do not read, search or change any files, and do not run any commands.';

let w;
let aborted = '';
let leadId;
const seen = { maxPanes: 1, labels: new Set(), mates: new Map(), headers: false };
try {
  w = openWindow({ cols: 200, rows: 50, env, cwd: CWD, command: BIN, args: ['attach'] });
  await w.settle(1500, 15000);
  leadId = state().sessions[0].windows[0].active;
  keeptty('send', '-t', `%${leadId}`, '-l', 'CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1 claude --model sonnet');
  keeptty('send', '-t', `%${leadId}`, 'Enter');
  const up = await w.waitFor(/for shortcuts|bypass permissions|Welcome|Claude Code/, 30000);
  check('the real Claude Code starts in a keeptty pane, as a team lead', up);
  if (/trust (the files|this folder)/i.test(w.text())) throw new Error('Claude asked to trust the folder; stopping without answering');
  let s;
  for (let i = 0; i < 40; i++) {
    s = state();
    if (s.panes[leadId].agent?.session_id && s.panes[leadId].agent?.explicit) break;
    await sleep(250);
  }
  await w.settle(1500, 8000);
  keeptty('send', '-t', `%${leadId}`, '-l', PROMPT);
  await sleep(700);
  keeptty('send', '-t', `%${leadId}`, 'Enter');
  debug(`prompt sent: ${PROMPT}`);

  let savedTeamPic = false;
  let teamGoneAt = 0;
  let lastCost = { usd: 0 };
  while (Date.now() - t0 < MAX_MS) {
    await sleep(2000);
    s = state();
    const win = s.sessions.flatMap((x) => x.windows).find((x) => x.panes.includes(leadId));
    const panes = win?.panes || [leadId];
    seen.maxPanes = Math.max(seen.maxPanes, panes.length);
    if (win?.opts?.['pane-border-status'] === 'top') seen.headers = true;
    for (const [id, p] of Object.entries(s.panes)) {
      if (Number(id) === leadId) continue;
      if (p.label) seen.labels.add(p.label);
      if (p.agent?.kind === 'claude' && /--agent-id/.test(p.fg?.args || '')) {
        const name = (p.fg.args.match(/--agent-name (\S+)/) || [])[1];
        seen.mates.set(Number(id), { name, session: p.agent.session_id, explicit: p.agent.explicit, model: (p.fg.args.match(/--model (\S+)/) || [])[1] });
      }
    }
    lastCost = usage();
    debug(`panes=${panes.join(',')} labels=${[...seen.labels]} mates=${JSON.stringify([...seen.mates])} lead=${JSON.stringify(s.panes[leadId]?.agent?.state)} usd=${lastCost.usd.toFixed(3)}`);
    if (lastCost.usd > LIMIT_USD) {
      aborted = `estimated cost passed $${LIMIT_USD}`;
      break;
    }
    if (/Please run \/login|authentication_error|OAuth (access )?token (is invalid|has expired)/.test(capture(leadId))) {
      aborted = 'Claude is not signed in (401); run `claude auth login` in your terminal, then run this again';
      break;
    }
    for (const id of panes) {
      const t = capture(id);
      if (/Do you want to (proceed|make this edit|create|allow)|❯ 1\. Yes/.test(t)) {
        aborted = `a permission prompt appeared in pane %${id}; not answering it`;
        debug(`permission prompt in %${id}:\n${t}`);
      }
    }
    if (aborted) break;
    if (!savedTeamPic && panes.length >= 3 && seen.mates.size >= 2) {
      await w.settle(1500, 6000);
      w.saveHtml(path.join(OUT, '06-real-team.html'), 'keeptty running a REAL Claude Code agent team: teammates alpha and beta opened as keeptty panes by Claude itself (account details masked)', REDACT);
      savedTeamPic = true;
      debug(`team picture saved; screen:\n${w.text()}`);
    }
    if (seen.mates.size >= 2 && panes.length === 1) {
      teamGoneAt ||= Date.now();
      if (!/working/i.test(String(s.panes[leadId]?.agent?.state)) || Date.now() - teamGoneAt > 30000) break;
    }
  }
  if (!aborted && Date.now() - t0 >= MAX_MS) aborted = 'ran out of time (6 minutes)';
  await w.settle(1500, 8000);
  const leadText = capture(leadId);
  debug(`lead screen at end:\n${leadText}`);
  w.saveHtml(path.join(OUT, '07-real-team-done.html'), 'the same lead after the team finished: what each teammate said, and the team shut down (account details masked)', REDACT);

  const log = fs.readFileSync(path.join(KEEPTTY_HOME, 'keepttyd.log'), 'utf8');
  const calls = (log.match(/tmux from \S+: [^\n]*/g) ?? []).map((l) => l.replace(/^tmux from \S+: /, ''));
  const errs = log.match(/tmux error: [^\n]*/g) ?? [];
  debug(`tmux calls (${calls.length}):\n${calls.join('\n')}\nerrors:\n${errs.join('\n')}`);
  const verbs = [...new Set(calls.map((c) => c.replace(/^\["?/, '').split(/[",\s]/)[0]))];

  check('Claude chose the tmux backend and drove keeptty through `tmux`', calls.some((c) => c.includes('split-window')), `${calls.length} tmux calls: ${verbs.join(', ')}`);
  check('every tmux call Claude made worked', errs.length === 0, errs.slice(0, 3).join(' · ').replace(/\|/g, '/'));
  check('two teammates opened as keeptty panes next to the lead', seen.maxPanes >= 3 && seen.mates.size >= 2, `up to ${seen.maxPanes} panes; teammates ${[...seen.mates.values()].map((m) => m.name).join(', ')}`);
  check('each teammate got a title line with its name', seen.headers && ['alpha', 'beta'].every((n) => seen.labels.has(n)), [...seen.labels].join(', '));
  check(
    'keeptty tracked each teammate as its own Claude, with its own conversation id from its hooks',
    [...seen.mates.values()].filter((m) => m.session && m.explicit).length >= 2,
    [...seen.mates.values()].map((m) => `${m.name}: ${m.session ? m.session.slice(0, 8) : 'none'}`).join(', '),
  );
  check('the lead got both replies and reported them', /alpha/i.test(leadText) && /beta/i.test(leadText));
  const end = state();
  const leadWin = end.sessions.flatMap((x) => x.windows).find((x) => x.panes.includes(leadId));
  check('when the team shut down, its panes closed', leadWin?.panes.length === 1, `panes left: ${leadWin?.panes.length}`);
  if (aborted) check(`run finished on its own`, false, aborted);
} catch (e) {
  check('no crash in the test itself', false, String(e?.message || e));
} finally {
  // Quit every Claude still running, then the isolated keeptty server.
  try {
    const s = state();
    for (const [id, p] of Object.entries(s.panes)) {
      if (p.agent) {
        keeptty('send', '-t', `%${id}`, 'C-c');
        await sleep(300);
        keeptty('send', '-t', `%${id}`, 'C-c');
      }
    }
    await sleep(1500);
  } catch {}
  try {
    w?.kill();
    keeptty('kill-server');
  } catch {}
  const cost = usage();
  // Budget: about $1. The $0.80 line stops a run early; shutdown adds a little after it.
  check('the whole run cost under $1', cost.usd < 1, `about $${cost.usd.toFixed(2)} at list API prices; ${cost.calls} model calls; ${cost.models.join(', ')}`);
  const newTeams = listDir(path.join(HOME, '.claude', 'teams')).filter((x) => !teamsBefore.has(x));
  const newTasks = listDir(path.join(HOME, '.claude', 'tasks')).filter((x) => !tasksBefore.has(x));
  check('the team cleaned up after itself (no team left in ~/.claude/teams)', newTeams.length === 0, newTeams.length ? `left: teams ${newTeams.join(', ')}; tasks ${newTasks.join(', ')}` : `tasks folders left: ${newTasks.length}`);
  for (const f of ['06-real-team.html', '07-real-team-done.html']) {
    const p = path.join(OUT, f);
    if (!fs.existsSync(p)) continue;
    const html = fs.readFileSync(p, 'utf8');
    const leaked = /@[\w-]+\.(com|io|org|net)/.test(html.replace(/claude-hooks\.json/g, '')) || html.includes(os.userInfo().username);
    check(`${f} has no email address or user name`, !leaked);
  }
  fs.rmSync(KEEPTTY_HOME, { recursive: true, force: true });
  const pass = results.filter((r) => r.ok).length;
  console.log(`\n${pass}/${results.length} passed · about $${cost.usd.toFixed(2)} (${JSON.stringify(cost.tok)}) · debug log ${DEBUG}`);
  const resFile = path.join(OUT, 'RESULTS.md');
  const prev = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').replace(/\n## Real agent team[\s\S]*?(?=\n## |$)/, '') : '';
  fs.writeFileSync(
    resFile,
    prev.trimEnd() +
      '\n' +
      [
        '',
        '## Real agent team (PAID, about $1)',
        '',
        `${new Date().toISOString()} · ${pass}/${results.length} passed · Claude Code ${execFileSync('claude', ['--version'], { encoding: 'utf8' }).trim()} · about $${cost.usd.toFixed(2)} at list API prices`,
        '',
        '| | Check | Detail |',
        '|---|---|---|',
        ...results.map((r) => `| ${r.ok ? '✅' : '❌'} | ${r.name} | ${String(r.detail).replace(/\|/g, '\\|')} |`),
        '',
      ].join('\n'),
  );
  process.exit(pass === results.length ? 0 : 1);
}
