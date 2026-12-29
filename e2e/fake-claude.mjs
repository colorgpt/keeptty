#!/usr/bin/env node
// A stand-in for Claude Code in tests (no API calls, $0). It behaves like the real one
// where keeptty cares:
// - takes --session-id / --resume / --settings / --model;
// - writes a transcript to $HOME/.claude/projects/<folder>/<id>.jsonl (or under
//   $CLAUDE_CONFIG_DIR), and quits if it should resume one that has no message in it;
// - FAKE_CLAUDE=silent: nobody has written to it yet, so it saves nothing. "settings": it
//   saves a file, but without a message;
// - runs the hook commands from --settings (SessionStart, Notification, Stop, ...) with
//   the same JSON on stdin that Claude Code sends.
// Typing a line into it triggers events: "ask" (permission prompt), "work", "done",
// "turn <prompt>", "bash <cmd>" and "edit <file> <text>" (a turn with tools, for undo),
// "later <cmd>" (a tool call that stays in the background), "interrupted" (after Esc or a No), "asks <question>", "answered",
// "query" (asks the terminal what it is), "osc" (OSC 7501 status), "bg" (starts a background command like Claude's Bash tool).
// As an agent-team lead it drives tmux exactly the way Claude Code 2.1.104's TmuxBackend
// does (same commands, same order): "team a b c" spawns teammates, "hide %N" / "show %N" /
// "kill %N" manage their panes, "copy text" copies like Claude (tmux load-buffer -w -),
// "pass" sends a title wrapped in tmux passthrough, "sh cmd" runs a shell command,
// "env" prints what tmux variables Claude sees.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawn, spawnSync } from 'node:child_process';
import readline from 'node:readline';

const argv = process.argv.slice(2);
const val = (f) => {
  const i = argv.indexOf(f);
  return i >= 0 ? argv[i + 1] : undefined;
};
const resumed = val('--resume');
const id = resumed || val('--session-id') || crypto.randomUUID();
const settings = val('--settings');
const cwd = process.cwd();
const slug = cwd.replace(/[^A-Za-z0-9]/g, '-');
const dir = path.join(process.env.CLAUDE_CONFIG_DIR || path.join(os.homedir(), '.claude'), 'projects', slug);
fs.mkdirSync(dir, { recursive: true });
const transcript = path.join(dir, `${id}.jsonl`);

function hook(event, extra = {}) {
  if (!settings) return;
  const cfg = JSON.parse(fs.readFileSync(settings, 'utf8'));
  for (const group of cfg.hooks?.[event] ?? []) {
    for (const h of group.hooks ?? []) {
      const input = JSON.stringify({ session_id: id, transcript_path: transcript, cwd, hook_event_name: event, ...extra });
      spawnSync('/bin/sh', ['-c', h.command], { input, stdio: ['pipe', 'ignore', 'ignore'] });
    }
  }
}

const quiet = process.env.FAKE_CLAUDE;
const line = (o) => quiet || fs.appendFileSync(transcript, JSON.stringify(o) + '\n');
console.log(`fake claude args: ${argv.join(' ')}`);
if (resumed && !(fs.existsSync(transcript) && /"type":"(user|assistant)"/.test(fs.readFileSync(transcript, 'utf8')))) {
  console.log(`No conversation found with session ID: ${id}`);
  process.exit(1);
}
if (quiet === 'settings') fs.writeFileSync(transcript, `${JSON.stringify({ type: 'permission-mode', permissionMode: 'default', sessionId: id })}\n`);
console.log(resumed ? `resumed conversation ${id}` : `new conversation ${id}`);
if (!resumed) {
  const meta = { sessionId: id, cwd, timestamp: new Date().toISOString() };
  line({ type: 'user', ...meta, message: { role: 'user', content: 'fix the bug' } });
  line({
    type: 'assistant',
    ...meta,
    message: {
      id: `msg_fake_${id.slice(0, 8)}`,
      model: 'claude-opus-4-6',
      // Token counts like a real answer late in a long session: the context is 85% full.
      usage: { input_tokens: 1200, output_tokens: 800, cache_creation_input_tokens: 20000, cache_read_input_tokens: 150000 },
      role: 'assistant',
      content: [
        {
          type: 'text',
          text: 'Fixed it. The bug was an off-by-one in the loop that walks the list, so the last item was never checked. I changed `<` to `<=` and added a test for a one-item list.',
        },
      ],
    },
  });
}
hook('SessionStart', { source: resumed ? 'resume' : 'startup' });
setInterval(() => line({ type: 'system', tick: Date.now() }), 1000);

// ---- agent teams, the way Claude Code's TmuxBackend drives tmux ----
const tmux = (...a) => spawnSync('tmux', a, { encoding: 'utf8' });
const out = (r) => (r.stdout || '').trim();
const COLORS = { red: 'red', blue: 'blue', green: 'green', yellow: 'yellow', purple: 'magenta', orange: 'colour208', pink: 'colour205', cyan: 'cyan' };
const palette = ['blue', 'green', 'purple', 'orange', 'pink', 'cyan', 'yellow', 'red'];
let windowTarget = null;
let spawned = 0;
function currentWindow() {
  if (windowTarget) return windowTarget;
  const pane = process.env.TMUX_PANE || out(tmux('display-message', '-p', '#{pane_id}'));
  windowTarget = out(tmux('display-message', '-t', pane, '-p', '#{window_id}'));
  return windowTarget;
}
function rebalanceWithLeader(w) {
  const panes = out(tmux('list-panes', '-t', w, '-F', '#{pane_id}')).split('\n').filter(Boolean);
  if (panes.length <= 2) return;
  tmux('select-layout', '-t', w, 'main-vertical');
  tmux('resize-pane', '-t', panes[0], '-x', '30%');
}
function spawnTeammate(name) {
  const color = palette[spawned % palette.length];
  const c = COLORS[color];
  if (tmux('-V').status !== 0) throw new Error('tmux -V failed');
  const leader = process.env.TMUX_PANE || out(tmux('display-message', '-p', '#{pane_id}'));
  const w = currentWindow();
  const count = out(tmux('list-panes', '-t', w, '-F', '#{pane_id}')).split('\n').filter(Boolean).length;
  const first = count === 1;
  let r;
  if (first) r = tmux('split-window', '-t', leader, '-h', '-l', '70%', '-P', '-F', '#{pane_id}');
  else {
    const mates = out(tmux('list-panes', '-t', w, '-F', '#{pane_id}')).split('\n').filter(Boolean).slice(1);
    const D = mates.length, odd = D % 2 === 1, j = Math.floor((D - 1) / 2);
    const M = mates[j] || mates.at(-1);
    r = tmux('split-window', '-t', M, odd ? '-v' : '-h', '-P', '-F', '#{pane_id}');
  }
  if (r.status !== 0) throw new Error(`split failed: ${r.stderr}`);
  const pane = out(r);
  tmux('select-pane', '-t', pane, '-P', `bg=default,fg=${c}`);
  tmux('set-option', '-p', '-t', pane, 'pane-border-style', `fg=${c}`);
  tmux('set-option', '-p', '-t', pane, 'pane-active-border-style', `fg=${c}`);
  tmux('select-pane', '-t', pane, '-T', name);
  tmux('set-option', '-p', '-t', pane, 'pane-border-format', `#[fg=${c},bold] #{pane_title} #[default]`);
  rebalanceWithLeader(w);
  if (first) tmux('set-option', '-w', '-t', currentWindow(), 'pane-border-status', 'top');
  const q = (x) => `'${x.replace(/'/g, `'\\''`)}'`;
  const cmd = `cd ${q(cwd)} && env CLAUDECODE=1 CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1 ${q(process.argv[1])} --agent-id ${name}@team --agent-name ${name} --team-name team --agent-color ${color} --parent-session-id ${id}${settings ? ` --settings ${q(settings)}` : ''} --teammate-mode auto`;
  const s = tmux('send-keys', '-t', pane, cmd, 'Enter');
  if (s.status !== 0) throw new Error(`send-keys failed: ${s.stderr}`);
  spawned++;
  return pane;
}
const agentName = val('--agent-name');
if (agentName) console.log(`teammate ${agentName} ready`);

const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (l) => {
  const cmd = l.replace(/\x1b\[\?[\d;]*c|\x1b/g, '').trim(); // without the terminal's answers, and Esc
  if (cmd === 'query') {
    process.stdout.write('\x1b[c\x1b[?u'); // asks the terminal what it is, like the real one
    console.log('[asked the terminal]');
  } else if (cmd === 'interrupted') {
    // What the real one does when you press Esc: a line in its transcript, and no hook.
    line({ type: 'user', message: { role: 'user', content: [{ type: 'text', text: '[Request interrupted by user for tool use]' }] }, timestamp: new Date().toISOString() });
    console.log('[interrupted]');
  } else if (cmd.startsWith('asks ')) {
    // The question tool: its own hook at once, Claude's general notice seconds later.
    hook('PreToolUse', { tool_name: 'AskUserQuestion', tool_input: { questions: [{ question: cmd.slice(5), options: [] }] } });
    console.log('[asked]');
    hook('Notification', { message: 'Claude Code needs your attention' });
    console.log('[noticed]');
  } else if (cmd === 'answered') {
    hook('PostToolUse', { tool_name: 'AskUserQuestion', tool_input: {} });
    console.log('[got it]');
  } else if (cmd.startsWith('later ')) {
    // A Bash tool call with run_in_background.
    const input = { command: cmd.slice(6), run_in_background: true };
    hook('PreToolUse', { tool_name: 'Bash', tool_input: input });
    spawn('/bin/sh', ['-c', input.command], { stdio: 'ignore', detached: true }).unref();
    hook('PostToolUse', { tool_name: 'Bash', tool_input: input });
    console.log('[left running]');
  } else if (cmd === 'ask') {
    hook('Notification', { message: 'Claude needs your permission to use Bash' });
    console.log('[asked for permission]');
  } else if (cmd === 'work') {
    hook('UserPromptSubmit', { prompt: 'work' });
    console.log('[working]');
  } else if (cmd.startsWith('turn ')) {
    hook('UserPromptSubmit', { prompt: cmd.slice(5) });
    console.log('[turn started]');
  } else if (cmd.startsWith('bash ')) {
    // Like Claude's Bash tool: the command only runs once the PreToolUse hook is back.
    const t0 = Date.now();
    hook('PreToolUse', { tool_name: 'Bash', tool_input: { command: cmd.slice(5) } });
    const waited = Date.now() - t0;
    const r = spawnSync('/bin/sh', ['-c', cmd.slice(5)], { encoding: 'utf8' });
    hook('PostToolUse', { tool_name: 'Bash', tool_input: { command: cmd.slice(5) } });
    console.log(`bash-done[${r.status}] waited=${waited}`);
  } else if (cmd.startsWith('edit ')) {
    const [, file, text] = cmd.match(/^edit (\S+) (.*)$/);
    const input = { file_path: path.resolve(cwd, file), content: text };
    hook('PreToolUse', { tool_name: 'Write', tool_input: input });
    fs.writeFileSync(input.file_path, text.replaceAll('\\n', '\n'));
    hook('PostToolUse', { tool_name: 'Write', tool_input: input });
    console.log(`edited ${file}`);
  } else if (cmd === 'done') {
    hook('Stop', {});
    console.log('[done]');
  } else if (cmd === 'osc') {
    process.stdout.write(`\x1b]7501;state=blocked:kind=question:msg=${Buffer.from('Which database?').toString('base64')}\x1b\\`);
    console.log('[status sent]');
  } else if (cmd === 'env') {
    const t = process.env.TMUX || '';
    console.log(`tmux-env TMUX=${t.includes('keeptty.sock,') ? 'keeptty' : t ? 'other' : 'unset'} TMUX_PANE=${process.env.TMUX_PANE || 'unset'} TRUECOLOR=${process.env.CLAUDE_CODE_TMUX_TRUECOLOR || 'unset'}`);
  } else if (cmd.startsWith('team ')) {
    try {
      for (const name of cmd.slice(5).split(/\s+/).filter(Boolean)) console.log(`team-spawned ${name} ${spawnTeammate(name)}`);
    } catch (e) {
      console.log(`team-error ${e.message}`);
    }
  } else if (cmd.startsWith('hide ')) {
    const p = cmd.slice(5).trim();
    tmux('new-session', '-d', '-s', 'claude-hidden');
    const r = tmux('break-pane', '-d', '-s', p, '-t', 'claude-hidden:');
    console.log(`hidden ${p} ${r.status}`);
  } else if (cmd.startsWith('show ')) {
    const p = cmd.slice(5).trim();
    const w = currentWindow();
    const r = tmux('join-pane', '-h', '-s', p, '-t', w);
    tmux('select-layout', '-t', w, 'main-vertical');
    const first = out(tmux('list-panes', '-t', w, '-F', '#{pane_id}')).split('\n')[0];
    if (first) tmux('resize-pane', '-t', first, '-x', '30%');
    console.log(`shown ${p} ${r.status}`);
  } else if (cmd.startsWith('kill ')) {
    const p = cmd.slice(5).trim();
    console.log(`killed ${p} ${tmux('kill-pane', '-t', p).status}`);
  } else if (cmd.startsWith('copy ')) {
    const r = spawnSync('tmux', ['load-buffer', '-w', '-'], { input: cmd.slice(5), encoding: 'utf8' });
    console.log(`copied ${r.status}`);
  } else if (cmd === 'pass') {
    process.stdout.write('\x1bPtmux;\x1b\x1b]2;passthrough-title\x07\x1b\\');
    console.log('[passthrough sent]');
  } else if (cmd.startsWith('sh ')) {
    const r = spawnSync('/bin/sh', ['-c', cmd.slice(3)], { encoding: 'utf8' });
    console.log(`sh-out[${r.status}]: ${((r.stdout || '') + (r.stderr || '')).trim().replace(/\n/g, ' | ')}`);
  } else if (cmd === 'bg') {
    spawn('/bin/sh', ['-c', "eval 'vite --port 5173' 2>/dev/null; sleep 1000"], { stdio: 'ignore' });
    console.log('[background command started]');
  }
});
