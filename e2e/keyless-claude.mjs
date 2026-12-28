// The REAL Claude Code in a keyless pane, at $0: it starts Claude, checks that Claude's own
// sign-in and calls to Anthropic pass through keeptty's relay untouched, and quits without
// sending any message. Your real HOME (Claude needs your login), its own KEEPTTY_HOME, and
// a FAKE key in a 0600 file (never your Keychain).
//
//   node e2e/keyless-claude.mjs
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
const check = (name, ok, detail = '') => {
  results.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`);
};

const KEEPTTY_HOME = fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-kl-claude-'));
const env = { ...process.env, KEEPTTY_HOME, KEEPTTY_NO_NOTIFY: '1', KEEPTTY_NO_CAFFEINATE: '1', KEEPTTY_NO_PBCOPY: '1', KEEPTTY_USAGE: '0', KEEPTTY_KEYLESS_TEST: '1', TERM: 'xterm-256color' };
for (const k of Object.keys(env)) if (/^(CLAUDE|ANTHROPIC|TMUX|KEEPTTY_PANE|OTEL_)/.test(k)) delete env[k];
const keeptty = (...a) => execFileSync(BIN, a, { env, encoding: 'utf8', timeout: 10000 }).trim();
const state = () => JSON.parse(keeptty('json'));
const REDACT = [/(?<=Welcome back )[^│!]+/, /[\w.+-]+@[\w-]+\.[\w.]+/, /(?<=· )[\w.+-]+@[\w.-]*/, /(?<=Organization: ).*/, /[\w.-]+@[\w.-]+(?=[\s%$#>])/, new RegExp(os.userInfo().username, 'g'), /(?<=p\d+:)[A-Za-z0-9]{24}(?=@)/g];
const logEntries = () => {
  const f = path.join(KEEPTTY_HOME, 'keyless', 'log.jsonl');
  return fs.existsSync(f) ? fs.readFileSync(f, 'utf8').trim().split('\n').filter(Boolean).map((l) => JSON.parse(l)) : [];
};

let w;
try {
  // A FAKE key tied to a fake host, so the pane is a full keyless pane.
  const add = spawnSync(BIN, ['keyless', 'add', 'fakeai', '--host', 'api.fake-openai.test', '--env', 'FAKEAI_API_KEY'], { env, input: `sk-proj-FAKE${'x'.repeat(40)}\n`, encoding: 'utf8' });
  keeptty('keyless', 'on');
  check('a fake key is set up and new panes are keyless', add.status === 0);
  w = openWindow({ cols: 140, rows: 40, env, cwd: path.resolve(HERE, '..'), command: BIN, args: ['attach'] });
  await w.settle(1500, 15000);
  const id = state().sessions[0].windows[0].active;
  check('your own shell starts in a keyless pane', state().panes[id].keyless != null);
  keeptty('send', '-t', `%${id}`, 'claude', 'Enter');
  const up = await w.waitFor(/Claude Code|bypass permissions|for shortcuts|Welcome/, 30000);
  check('real Claude Code starts and draws in the keyless pane', up);
  if (/trust (the files|this folder)/i.test(w.text())) check('no folder-trust dialog', false, 'Claude asked to trust the folder; stopping without answering');
  let a;
  for (let i = 0; i < 40; i++) {
    a = state().panes[id].agent;
    if (a?.session_id && a?.explicit) break;
    await sleep(250);
  }
  check("keeptty's wrapper and hooks still work: Claude's session id is known", a?.kind === 'claude' && a?.explicit, a?.session_id);
  // Claude's own environment: its pid as keeptty knows it, else the pane's foreground program.
  const envOf = (pid) => (pid ? spawnSync('ps', ['eww', '-o', 'command=', '-p', String(pid)], { encoding: 'utf8' }).stdout : '');
  let ps = '';
  for (let i = 0; i < 20 && !/HTTPS_PROXY=/.test(ps); i++) {
    const p = state().panes[id];
    ps = envOf(p.agent?.pid) || envOf(p.fg?.pid);
    if (!/HTTPS_PROXY=/.test(ps)) await sleep(250);
  }
  check("Claude runs with the relay as its proxy and keeptty's CA (from the pane's environment)", /HTTPS_PROXY=http:\/\/p\d+:/.test(ps) && /NODE_EXTRA_CA_CERTS=\S+ca\.pem/.test(ps), ps ? 'seen in its environment' : 'could not read its environment');
  // Give Claude time for its startup calls (account, settings, feature flags).
  await w.settle(2500, 12000);
  const entries = logEntries();
  const own = entries.filter((e) => /(^|\.)(anthropic\.com|claude\.ai|claude\.com)$/.test(e.host || ''));
  const blocked = entries.filter((e) => e.action === 'block');
  check(
    "Claude's own calls to Anthropic went through the relay as plain tunnels (its sign-in untouched)",
    own.length > 0 && own.every((e) => e.action === 'tunnel' && !e.error),
    [...new Set(own.map((e) => e.host))].join(', ') || 'no calls seen at startup',
  );
  check('nothing Claude needed was blocked', blocked.length === 0, blocked.map((e) => e.host).join(', '));
  const screen = w.text();
  check('Claude shows no sign-in, network or certificate error', !/API Error|Invalid API key|Please run \/login|not logged in|Unable to connect|ECONNREFUSED|certificate|self.signed|proxy/i.test(screen));
  w.saveHtml(path.join(OUT, '13-keyless-claude.html'), 'keeptty Keyless: the real Claude Code in a keyless pane; its own sign-in passes through the relay untouched (account details masked)', REDACT);
  keeptty('send', '-t', `%${id}`, 'C-c');
  await sleep(400);
  keeptty('send', '-t', `%${id}`, 'C-c');
  let gone = false;
  for (let i = 0; i < 30 && !gone; i++) {
    await sleep(200);
    gone = !state().panes[id].agent;
  }
  check('quitting Claude works as usual', gone);
} catch (e) {
  check('no crash in the test itself', false, String(e?.stack || e));
} finally {
  try {
    w?.kill();
    keeptty('kill-server');
  } catch {}
  const pic = path.join(OUT, '13-keyless-claude.html');
  const html = fs.existsSync(pic) ? fs.readFileSync(pic, 'utf8') : '';
  const leaked = /@[\w-]+\.(com|io|org|net)/.test(html.replace(/claude-hooks\.json/g, '')) || html.includes(os.userInfo().username);
  check('saved picture has no email address or user name', !leaked);
  fs.rmSync(KEEPTTY_HOME, { recursive: true, force: true });
  const pass = results.filter((r) => r.ok).length;
  console.log(`\n${pass}/${results.length} passed`);
  const resFile = path.join(OUT, 'RESULTS.md');
  const prev = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').replace(/\n## Real Claude Code in a keyless pane[\s\S]*?(?=\n## |$)/g, '') : '';
  fs.writeFileSync(
    resFile,
    prev.trimEnd() +
      '\n' +
      [
        '',
        '## Real Claude Code in a keyless pane ($0, no message sent)',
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
