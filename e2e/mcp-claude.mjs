// The REAL Claude Code connecting to keeptty's MCP server, at $0: it starts Claude in a keeptty
// pane with `--mcp-config` pointing at `keeptty mcp`, opens Claude's /mcp screen, checks that
// keeptty is connected with its tools, and quits without sending any message (no API call).
// Your real HOME (Claude needs your login), its own KEEPTTY_HOME; ~/.claude.json is not changed
// (to add keeptty for good: claude mcp add keeptty -- keeptty mcp).
//
//   node e2e/mcp-claude.mjs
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

const KEEPTTY_HOME = fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-mcp-claude-'));
const env = { ...process.env, KEEPTTY_HOME, KEEPTTY_NO_NOTIFY: '1', KEEPTTY_NO_CAFFEINATE: '1', KEEPTTY_NO_PBCOPY: '1', KEEPTTY_USAGE: '0', TERM: 'xterm-256color' };
for (const k of Object.keys(env)) if (/^(CLAUDE|ANTHROPIC|TMUX|KEEPTTY_PANE|OTEL_)/.test(k)) delete env[k];
const keeptty = (...a) => execFileSync(BIN, a, { env, encoding: 'utf8', timeout: 10000 }).trim();
const state = () => JSON.parse(keeptty('json'));
const REDACT = [/(?<=Welcome back )[^│!]+/, /[\w.+-]+@[\w-]+\.[\w.]+/, /(?<=· )[\w.+-]+@[\w.-]*/, /(?<=Organization: ).*/, new RegExp(os.userInfo().username, 'g')];
const MCP = path.join(KEEPTTY_HOME, 'mcp.json');
fs.writeFileSync(MCP, JSON.stringify({ mcpServers: { keeptty: { command: BIN, args: ['mcp'], env: { KEEPTTY_HOME } } } }));

let w;
try {
  w = openWindow({ cols: 140, rows: 40, env, cwd: path.resolve(HERE, '..'), command: BIN, args: ['attach'] });
  await w.settle(1500, 15000);
  const id = state().sessions[0].windows[0].active;
  keeptty('send', '-t', `%${id}`, '-l', `claude --strict-mcp-config --mcp-config ${MCP}`);
  keeptty('send', '-t', `%${id}`, 'Enter');
  const up = await w.waitFor(/for shortcuts|bypass permissions|Welcome|Claude Code/, 30000);
  check('real Claude Code starts with keeptty as an MCP server', up);
  if (/trust (the files|this folder)|Do you trust/i.test(w.text())) {
    throw new Error('Claude asked to trust the folder; stopping without answering');
  }
  await w.settle(1500, 8000);
  keeptty('send', '-t', `%${id}`, '-l', '/mcp');
  await sleep(500);
  keeptty('send', '-t', `%${id}`, 'Enter');
  // The /mcp list: one line per server, the selected one marked with ❯.
  const listed = await w.waitFor(/Manage MCP servers|MCP Servers|MCP servers/i, 15000);
  await w.settle(800, 5000);
  // The server's line in the list (not the folder path in Claude's welcome box).
  const screen = w.text().split('\n');
  const from = screen.findIndex((l) => /❯ \/mcp/.test(l));
  const keepttyLine = (screen.slice(from + 1).find((l) => /\bkeeptty\b/.test(l) && !/\//.test(l)) || '').trim();
  check("Claude's /mcp list shows keeptty as connected", listed && /connected|✔/.test(keepttyLine), keepttyLine.replace(/[│╭╮╰╯─]/g, '').trim().slice(0, 60));
  const log = fs.readFileSync(path.join(KEEPTTY_HOME, 'keepttyd.log'), 'utf8');
  check('the keeptty daemon kept running with Claude attached to it', state().panes[id].alive && !/panicked/.test(log));
  // Move the selection to keeptty and open it.
  let onKeeptty = false;
  for (let i = 0; i < 15 && !onKeeptty; i++) {
    onKeeptty = w.text().split('\n').some((l) => /❯/.test(l) && /\bkeeptty\b/.test(l));
    if (!onKeeptty) {
      keeptty('send', '-t', `%${id}`, 'Down');
      await sleep(250);
    }
  }
  keeptty('send', '-t', `%${id}`, 'Enter');
  const detail = await w.waitFor(/keeptty MCP Server/i, 8000);
  await w.settle(600, 4000);
  const tools = (w.text().match(/Tools: (\d+) tools?/) || [])[1];
  check("keeptty's own entry: connected, with its 5 tools", detail && /Status: ✔ connected/.test(w.text()) && tools === '5', `${tools ?? '?'} tools`);
  w.saveHtml(path.join(OUT, '16-mcp-claude.html'), 'keeptty M6: the real Claude Code connected to `keeptty mcp` (account details masked)', REDACT);
  // Close the dialogs and quit without sending anything.
  keeptty('send', '-t', `%${id}`, 'Escape');
  await sleep(300);
  keeptty('send', '-t', `%${id}`, 'Escape');
  await sleep(300);
  keeptty('send', '-t', `%${id}`, 'C-c');
  await sleep(400);
  keeptty('send', '-t', `%${id}`, 'C-c');
  let gone = false;
  for (let i = 0; i < 30 && !gone; i++) {
    await sleep(200);
    gone = !state().panes[id].agent;
  }
  check('Claude quits cleanly (no message was sent)', gone);
} catch (e) {
  check('no crash in the test itself', false, String(e?.stack || e).split('\n')[0]);
} finally {
  try {
    w?.kill();
    keeptty('kill-server');
  } catch {}
  const pic = path.join(OUT, '16-mcp-claude.html');
  const html = fs.existsSync(pic) ? fs.readFileSync(pic, 'utf8') : '';
  check('saved picture has no email address or user name', !/@[\w-]+\.(com|io|org|net)/.test(html) && !html.includes(os.userInfo().username));
  fs.rmSync(KEEPTTY_HOME, { recursive: true, force: true });
  const pass = results.filter((r) => r.ok).length;
  console.log(`\n${pass}/${results.length} passed`);
  const resFile = path.join(OUT, 'RESULTS.md');
  const prev = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').replace(/\n## Real Claude Code \+ keeptty MCP[\s\S]*?(?=\n## |$)/g, '') : '';
  fs.writeFileSync(
    resFile,
    prev.trimEnd() +
      '\n' +
      [
        '',
        `## Real Claude Code + keeptty MCP ($0, no message sent)`,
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
