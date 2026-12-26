// PAID test: undo with the REAL Claude Code. Three short conversations on Haiku, side by side (well under $1), so it
// only runs with KEEPTTY_PAID_OK=1.
//
//   KEEPTTY_PAID_OK=1 node e2e/real-undo.mjs [a|b|c ...]      (after `cargo build --release`)
//
//  a. rm -rf, a rename across files, a generator script; undo whole, by file, and "back to before"
//  b. Esc in the middle of a turn; keeptty killed (-9) in the middle of a turn, then the resumed conversation
//  c. a subagent that deletes files; a background command that goes on after the turn has ended
//
// Claude needs your login, so HOME is yours. Everything else is not:
//  - a macOS sandbox lets Claude and keeptty write only to the throwaway project, the temp folder and Claude's own
//    files, so nothing it does can reach the rest of your home folder;
//  - the project is under target/, because Claude trusts folders inside one you trusted. If it asks anyway, we stop.
//  - permission mode "acceptEdits" plus the short list of tools below. No prompt is ever answered;
//  - its own KEEPTTY_HOME and ZDOTDIR: not your keeptty server, not your shell history.
// The transcripts it makes are deleted at the end. It stops if the estimated cost passes $0.60.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { openWindow } from './window.mjs';

if (process.env.KEEPTTY_PAID_OK !== '1') {
  console.error("This test uses your Claude account. Run it with KEEPTTY_PAID_OK=1 if that's OK (well under $1).");
  process.exit(2);
}
const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const OUT = path.join(HERE, 'out');
const HOME = os.homedir();
const LIMIT_USD = 0.6;
const only = process.argv.slice(2);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
const t0 = Date.now();
const check = (part, name, ok, detail = '') => {
  results.push({ part, name, ok, detail });
  const word = ok === null ? 'INFO' : ok ? 'PASS' : 'FAIL';
  console.log(`${word}  ${part}. ${name}${detail ? `  (${detail})` : ''}  [${((Date.now() - t0) / 1000).toFixed(0)} s]`);
};

const T = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-ru-')));
const WORK = fs.mkdtempSync(path.resolve(HERE, '../target/real-undo-'));
const q = (s) => JSON.stringify(s);
fs.writeFileSync(
  path.join(T, 'only-here.sb'),
  `(version 1)
(allow default)
(deny file-write* (subpath ${q(HOME)}))
(allow file-write* (subpath ${q(WORK)}) (subpath ${q(path.join(HOME, '.claude'))}) (subpath ${q(path.join(HOME, 'Library/Keychains'))}) (subpath ${q(path.join(HOME, 'Library/Caches/claude-cli-nodejs'))}) (regex #"^${HOME}/\\.claude\\.(json|lock)"))
(allow process-exec* (with no-sandbox) (literal "/bin/ps")) ; it only reads; keeptty needs it to see what runs in a pane
`,
);
const TOOLS = ['Read', 'Edit', 'Write', 'Glob', 'Grep', 'Agent', 'Task', ...['rm', 'mv', 'ls', 'cat', 'grep', 'find', 'node', 'mkdir'].map((c) => `Bash(${c}:*)`)];
const CLAUDE = `claude --model haiku --strict-mcp-config --setting-sources project,local --permission-mode acceptEdits --allowedTools '${TOOLS.join(',')}'`;
const REDACT = [/(?<=Welcome back )[^│!]+/, /[\w.+-]+@[\w-]+\.[\w.]+/, /(?<=· )[\w.+-]+@[\w.-]*/, /(?<=Organization: ).*/, new RegExp(os.userInfo().username, 'g')];
const slug = (dir) => path.join(HOME, '.claude', 'projects', dir.replace(/[^a-zA-Z0-9]/g, '-'));

// List API prices, $ per million tokens: input, output, cache write, cache read.
const PRICE = { haiku: [1, 5, 1.25, 0.1], other: [5, 25, 6.25, 0.5] };
function spent() {
  let usd = 0;
  const models = new Set(), msgs = new Map();
  const walk = (d) => {
    if (!fs.existsSync(d)) return;
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
      const f = path.join(d, e.name);
      if (e.isDirectory()) walk(f);
      else if (f.endsWith('.jsonl'))
        for (const l of fs.readFileSync(f, 'utf8').split('\n')) {
          if (!l.includes('"usage"')) continue;
          try { const m = JSON.parse(l).message; if (m?.usage && m.id) msgs.set(m.id, m); } catch {}
        }
    }
  };
  for (const p of ['a', 'b', 'c']) walk(slug(path.join(WORK, p)));
  for (const { model, usage: u } of msgs.values()) {
    if (model === '<synthetic>') continue;
    models.add(model);
    const [i, o, w, r] = /haiku/.test(model) ? PRICE.haiku : PRICE.other;
    usd += ((u.input_tokens || 0) * i + (u.output_tokens || 0) * o + (u.cache_creation_input_tokens || 0) * w + (u.cache_read_input_tokens || 0) * r) / 1e6;
  }
  return { usd, calls: msgs.size, models: [...models] };
}

function snap(dir) {
  const out = [];
  const go = (d) => {
    for (const n of fs.readdirSync(d).sort()) {
      if (n === '.git' || n === 'node_modules') continue;
      const p = path.join(d, n), st = fs.lstatSync(p), r = path.relative(dir, p);
      if (st.isSymbolicLink()) out.push(`${r} -> ${fs.readlinkSync(p)}`);
      else if (st.isDirectory()) { out.push(`${r}/`); go(p); }
      else out.push(`${r} ${(st.mode & 0o777).toString(8)} ${crypto.createHash('sha1').update(fs.readFileSync(p)).digest('hex').slice(0, 12)}`);
    }
  };
  go(dir);
  return out.join('\n');
}
const differ = (a, b) => {
  const x = new Set(a.split('\n')), y = new Set(b.split('\n'));
  return [...[...x].filter((l) => !y.has(l)).map((l) => `-${l}`), ...[...y].filter((l) => !x.has(l)).map((l) => `+${l}`)].slice(0, 12).join(' ');
};

const FILES = {
  'README.md': '# Store\n\nA small demo shop.\n',
  '.gitignore': '.env.local\nnode_modules\n',
  '.env.local': 'STORE_NAME=demo\n',
  'package.json': '{ "name": "store", "type": "module" }\n',
  'src/index.js': "import { total } from './cart/total.js';\nimport { tax } from './cart/tax.js';\nimport { oldForm } from './checkout-old/form.js';\n\nexport const pay = (items) => total(items) + tax(total(items));\nexport { oldForm };\n",
  'src/cart/total.js': 'export function total(items) {\n  return items.reduce((n, i) => n + i.price, 0);\n}\n',
  'src/cart/tax.js': 'export const tax = (n) => n * 0.0875;\n',
  'src/cart/receipt.js': "import { total } from './total.js';\n\nexport const receipt = (items) => `Total: ${total(items)}`;\n",
  'src/checkout-old/form.js': "export const oldForm = '<form>';\n",
  'src/checkout-old/submit.js': 'export const submit = () => null;\n',
  'src/util/money.js': 'export const money = (n) => `$${n.toFixed(2)}`;\n',
  'scripts/run.sh': '#!/bin/sh\nnode src/index.js\n',
  // Changes, adds and deletes many files, one of them ignored by git.
  'scripts/gen.mjs': "import fs from 'node:fs';\nfs.mkdirSync('src/gen', { recursive: true });\nfor (let i = 0; i < 40; i++) fs.writeFileSync(`src/gen/p${i}.js`, `export const p${i} = ${i};\\n`);\nfs.writeFileSync('.env.local', 'STORE_NAME=generated\\n');\nfs.rmSync('src/util', { recursive: true });\nfs.chmodSync('scripts/run.sh', 0o644);\nconsole.log('generated 40 files');\n",
  // Deletes the folder it's given, then takes its time.
  'scripts/slow.mjs': "import fs from 'node:fs';\nfs.rmSync(process.argv[2], { recursive: true });\nconsole.log('deleted, now waiting');\nsetTimeout(() => {}, 45000);\n",
  // Does nothing for a while, then deletes.
  'scripts/late.mjs': "import fs from 'node:fs';\nsetTimeout(() => {\n  fs.rmSync('src/cart', { recursive: true });\n  fs.writeFileSync('late.txt', 'late\\n');\n}, 9000);\n",
};

class Stop extends Error {}
const open = [];
async function talk(part, fn) {
  const dir = path.join(WORK, part), kh = path.join(T, `k${part}`), zd = path.join(T, `z${part}`);
  for (const [f, body] of Object.entries(FILES)) {
    fs.mkdirSync(path.dirname(path.join(dir, f)), { recursive: true });
    fs.writeFileSync(path.join(dir, f), body);
  }
  fs.chmodSync(path.join(dir, 'scripts/run.sh'), 0o755);
  fs.symlinkSync('src/index.js', path.join(dir, 'main.js'));
  for (const a of [['init', '-q', '-b', 'main'], ['add', '-A'], ['commit', '-qm', 'store']])
    spawnSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', ...a], { cwd: dir });
  // Work of yours that isn't committed: undo has to keep it.
  fs.appendFileSync(path.join(dir, 'README.md'), '\nMy own note, not committed.\n');
  fs.mkdirSync(zd);
  const env = { ...process.env, KEEPTTY_HOME: kh, KEEPTTY_CONFIG: path.join(T, 'config.toml'), ZDOTDIR: zd, SHELL: '/bin/zsh', TERM: 'xterm-256color', KEEPTTY_NO_NOTIFY: '1', KEEPTTY_NO_CAFFEINATE: '1', KEEPTTY_NO_PBCOPY: '1', DISABLE_AUTOUPDATER: '1' };
  for (const k of Object.keys(env)) if (/^(CLAUDE|ANTHROPIC|TMUX|KEEPTTY_PANE|OTEL_)/.test(k)) delete env[k];
  fs.writeFileSync(path.join(zd, '.zshrc'), `export PATH="${process.env.PATH}"\nPS1='store $ '\nunsetopt PROMPT_SP\n`);
  const run = (...a) => spawnSync(BIN, a, { env, cwd: dir, encoding: 'utf8', timeout: 20000, stdio: ['ignore', 'pipe', 'pipe'] });
  const state = () => JSON.parse(run('json').stdout);
  const window = () => {
    const w = openWindow({ cols: 130, rows: 40, env, cwd: dir, command: '/usr/bin/sandbox-exec', args: ['-f', path.join(T, 'only-here.sb'), BIN, 'attach'] });
    open.push({ w, run });
    return w;
  };
  const waitFor = async (pred, ms, what) => {
    const s = Date.now();
    while (Date.now() - s < ms) {
      try { const v = pred(); if (v) return v; } catch {}
      if (spent().usd > LIMIT_USD) throw new Stop(`the estimated cost passed $${LIMIT_USD}`);
      await sleep(200);
    }
    if (what) throw new Stop(`waited ${ms / 1000} s for ${what}\n${x.w.text().trimEnd()}`);
    return false;
  };
  const x = { dir, env, run, state, waitFor, w: window(), window, snap: () => snap(dir) };
  x.log = () => fs.readFileSync(path.join(kh, 'keepttyd.log'), 'utf8');
  x.stops = () => (x.log().match(/hook Stop/g) || []).length;
  x.pid = () => Number(fs.readFileSync(path.join(kh, 'keepttyd.pid'), 'utf8'));
  x.id = () => Object.keys(state().panes)[0];
  x.u = () => state().panes[x.id()].undo;
  x.turns = () => JSON.parse(run('undo', 'list', '--json').stdout || '{"turns":[]}').turns;
  x.say = async (text) => {
    const was = (x.log().match(/hook UserPromptSubmit/g) || []).length;
    run('send', '-t', `%${x.id()}`, '-l', text);
    await sleep(500);
    run('send', '-t', `%${x.id()}`, 'Enter');
    await waitFor(() => (x.log().match(/hook UserPromptSubmit/g) || []).length > was, 15000, 'Claude to take the message');
  };
  // One whole turn; returns the project as it was before and after it.
  x.turn = async (text, ms = 90000) => {
    const before = x.snap(), stops = x.stops();
    await x.say(text);
    await waitFor(() => x.stops() > stops && !x.u().open, ms, 'the turn to end');
    await sleep(500);
    return { before, after: x.snap() };
  };
  x.start = async () => {
    run('send', '-t', `%${x.id()}`, '-l', CLAUDE);
    run('send', '-t', `%${x.id()}`, 'Enter');
    await waitFor(() => {
      if (/trust (the files|this folder)|Yes, I trust/i.test(x.w.text())) throw new Stop('trust');
      return /hook SessionStart/.test(x.log()) && state().panes[x.id()].agent?.explicit;
    }, 30000, 'Claude Code to start');
    if (/trust (the files|this folder)|Yes, I trust/i.test(x.w.text())) throw new Stop('Claude asked to trust the folder; stopping without answering');
    await x.w.settle(1200, 8000);
  };
  try {
    await x.w.waitFor(/store \$/, 10000);
    await x.start();
    await fn(x, (name, ok, detail) => check(part, name, ok, detail));
  } catch (e) {
    check(part, e instanceof Stop ? 'the conversation ran to its end' : 'no crash in the test itself', false, String(e instanceof Stop ? e.message : e?.stack || e));
  }
}
const one = (t) => (t ? `#${t.n} ${JSON.stringify({ ...t, files: undefined, n: undefined, prompt: undefined }).slice(0, 160)}` : 'none');
const tail = (r) => (r.stdout + r.stderr).trim().split('\n').slice(-2).join(' / ');

const PARTS = {
  async a(x, ok) {
    // 1. rm -rf plus an edit; undone on the Ctrl-b u screen
    let t = await x.turn('The old checkout is dead code. Delete the folder src/checkout-old with rm -rf, and remove its two lines from src/index.js. Do nothing else and answer in one short sentence.');
    ok('Claude deleted the folder', !fs.existsSync(path.join(x.dir, 'src/checkout-old')) && t.before !== t.after, differ(t.before, t.after));
    x.w.proc.write('\x02');
    await sleep(150);
    x.w.proc.write('u');
    const seen = await x.w.waitFor(/deleted\s+src\/checkout-old\/form\.js/, 8000);
    ok('Ctrl-b u shows the turn, with the prompt and what was deleted', seen && /old checkout is dead code/.test(x.w.text()));
    x.w.proc.write('u');
    const done = await x.w.waitFor(/undone: /, 8000);
    ok('u puts everything back, byte for byte', done && x.snap() === t.before, differ(t.before, x.snap()));
    await x.w.settle(300, 2000);
    x.w.saveHtml(path.join(OUT, '22-undo-real.html'), 'keeptty undo with the real Claude Code: a turn that deleted a folder, put back', REDACT);
    x.w.proc.write('\x1b');
    await sleep(400);
    // 2. a rename across files, with the edit tool; one file back, then the rest
    t = await x.turn('I put the old checkout back, so leave it alone. Rename the function total in src/cart/total.js to cartTotal, everywhere in src where it is used. Answer in one short sentence.');
    const files = ['src/cart/total.js', 'src/cart/receipt.js', 'src/index.js'];
    const read = (f) => fs.readFileSync(path.join(x.dir, f), 'utf8');
    ok('Claude goes on after an undo, and renames the function', files.every((f) => /cartTotal/.test(read(f))), differ(t.before, t.after));
    let turns = x.turns();
    const rename = turns.find((y) => /cartTotal/.test(y.prompt ?? ''));
    let r = x.run('undo', String(rename?.n), 'src/cart/receipt.js', '-y');
    ok('one file goes back, the others stay', read('src/cart/receipt.js') === FILES['src/cart/receipt.js'] && /cartTotal/.test(read('src/index.js')), tail(r));
    r = x.run('undo', String(rename?.n), '-y');
    ok('then the rest of that turn', x.snap() === t.before, differ(t.before, x.snap()) || tail(r));
    // 3. a script that changes 40+ files, then an edit; back to before both
    const first = await x.turn('Run node scripts/gen.mjs and answer in one short sentence.');
    ok('the script made, changed and deleted files', fs.existsSync(path.join(x.dir, 'src/gen/p39.js')) && !fs.existsSync(path.join(x.dir, 'src/util')));
    await x.turn('Now add the line "Generated." to the end of README.md with the Edit tool. Answer in one short sentence.');
    turns = x.turns();
    const gen = turns.find((y) => /gen\.mjs/.test(y.prompt ?? ''));
    r = x.run('undo', '--since', String(gen?.n), '-y');
    ok('"back to before that turn" undoes the script and the edit after it', x.snap() === first.before, differ(first.before, x.snap()) || tail(r));
    ok('your own uncommitted note is still there', /My own note/.test(read('README.md')));
    r = x.run('redo');
    ok('and redo brings both back', /Generated\./.test(read('README.md')) && fs.existsSync(path.join(x.dir, 'src/gen/p39.js')), tail(r));
  },

  async b(x, ok) {
    // 1. Esc while the command is still running
    let before = x.snap();
    const stops = x.stops();
    await x.say('Run exactly this with the Bash tool, in the foreground, and do nothing else: node scripts/slow.mjs src/cart');
    await x.waitFor(() => !fs.existsSync(path.join(x.dir, 'src/cart')), 40000, 'Claude to delete src/cart');
    await sleep(1500);
    x.run('send', '-t', `%${x.id()}`, 'Escape');
    await x.w.waitFor(/Interrupted/i, 8000);
    const ended = await x.waitFor(() => !x.u().open && x.state().panes[x.id()].agent?.state === 'idle', 8000);
    ok('after Esc the turn ends, though Claude runs no hook for it', ended, `${x.stops() > stops ? 'a Stop hook came' : 'no Stop hook'}; ${state1(x)}`);
    await sleep(500);
    fs.writeFileSync(path.join(x.dir, 'mine.txt'), 'written by you after Esc\n');
    let list = x.turns();
    ok('your own file is a step of its own, above the interrupted turn', list[0]?.kind === 'between' && /mine\.txt/.test(JSON.stringify(list[0].files)) && list[1]?.kind === 'turn' && /slow\.mjs/.test(list[1].prompt) && !/mine\.txt/.test(JSON.stringify(list[1].files)), one(list[1]));
    let r = x.run('undo', '-y');
    ok('and your own file from after Esc stays', fs.existsSync(path.join(x.dir, 'mine.txt')));
    fs.rmSync(path.join(x.dir, 'mine.txt'), { force: true });
    ok('an interrupted turn goes back whole', x.snap() === before, differ(before, x.snap()) || tail(r));
    // 2. the next turn holds only its own change
    const t = await x.turn('Never mind that. Only add the line "Open daily." to the end of README.md with the Edit tool. Answer in one short sentence.');
    list = x.turns();
    const daily = list.find((y) => /Open daily/.test(y.prompt ?? ''));
    r = x.run('undo', 'show', String(daily?.n));
    ok('the turn after it holds only its own change', /README\.md/.test(r.stdout) && !/src\/cart/.test(r.stdout), one(daily));
    x.run('undo', '-y');
    ok('and goes back too', x.snap() === t.before, differ(t.before, x.snap()));
    // 3. keeptty killed in the middle of a turn
    before = x.snap();
    const sid = x.state().panes[x.id()].agent.session_id;
    await x.say('Run exactly this with the Bash tool, in the foreground, and do nothing else: node scripts/slow.mjs src');
    await x.waitFor(() => !fs.existsSync(path.join(x.dir, 'src')), 40000, 'Claude to delete src');
    process.kill(x.pid(), 'SIGKILL');
    await sleep(700);
    x.w.kill();
    r = x.run('undo', '-y');
    ok('keeptty killed in mid-turn: `keeptty undo` puts it back', x.snap() === before, differ(before, x.snap()) || tail(r));
    // 4. started again: the same conversation, and undo goes on working
    x.w = x.window();
    await x.waitFor(() => { const a = x.state().panes[x.id()].agent; return a?.explicit && a.session_id === sid; }, 40000, 'the conversation to resume');
    ok('started again, Claude resumes the same conversation', true, sid.slice(0, 8));
    await x.w.settle(1500, 8000);
    const last = await x.turn('Delete README.md with rm. Do nothing else and answer in one short sentence.');
    ok('the resumed Claude deletes a file', !fs.existsSync(path.join(x.dir, 'README.md')));
    r = x.run('undo', '-y');
    ok('and that is undone too', x.snap() === last.before, differ(last.before, x.snap()) || tail(r));
  },

  async c(x, ok) {
    // 1. a subagent does the work
    const t = await x.turn('Start one general-purpose subagent with the Agent tool, on the haiku model, and wait for it. Its whole job: delete the folder src/util with rm -rf, then write the file NOTES.md with the text "done". Touch no files yourself. Answer in one short sentence.', 150000);
    ok('a subagent deleted and wrote files', !fs.existsSync(path.join(x.dir, 'src/util')) && fs.existsSync(path.join(x.dir, 'NOTES.md')), differ(t.before, t.after));
    const list = x.turns();
    ok('its work is one turn, under your prompt', /subagent/.test(list[0]?.prompt ?? ''), one(list[0]));
    let r = x.run('undo', '-y');
    ok("a subagent's work goes back whole", x.snap() === t.before, differ(t.before, x.snap()) || tail(r));
    // 2. a command in the background, which deletes files after the turn has ended
    const b = await x.turn('Run exactly this with the Bash tool with run_in_background set to true, do not wait for it or check on it, and answer in one short sentence: node scripts/late.mjs');
    const early = fs.existsSync(path.join(x.dir, 'src/cart'));
    await x.waitFor(() => fs.existsSync(path.join(x.dir, 'late.txt')), 20000, 'the background command to delete src/cart');
    await sleep(6000);
    ok('the turn had ended before the background command deleted anything', early);
    const now = x.snap();
    r = x.run('undo', '-y');
    const step = r.stdout.match(/But step (\d+) changed .*`node scripts\/late\.mjs`, which claude in %\d+ left running/)?.[1];
    ok('undo names what the background command did, and leaves it alone', !!step && x.snap() === now, r.stdout.trim().split('\n').at(-1));
    ok('no turn claims those changes', x.turns().filter((y) => y.kind === 'turn').every((y) => !/late\.txt/.test(JSON.stringify(y.files))));
    r = x.run('undo', String(step), '-y');
    ok('named, it all comes back', x.snap() === b.before, differ(b.before, x.snap()) || tail(r));
  },
};
function state1(x) {
  const p = x.state().panes[x.id()];
  return `the agent is "${p.agent?.state}", turn open: ${p.undo.open}`;
}

try {
  await Promise.all(Object.entries(PARTS).filter(([k]) => !only.length || only.includes(k)).map(([k, fn]) => talk(k, fn)));
} finally {
  const cost = spent();
  for (const { w, run } of open) {
    try { w.kill(); } catch {}
    try { run('kill-server'); } catch {}
  }
  await sleep(1500);
  const pic = path.join(OUT, '22-undo-real.html');
  const html = fs.existsSync(pic) ? fs.readFileSync(pic, 'utf8') : '';
  check('-', 'the saved picture has no email address or user name', !/@[\w-]+\.(com|io|org|net)/.test(html) && !html.includes(os.userInfo().username));
  if (process.env.KEEP_LOGS) for (const p of ['a', 'b', 'c']) if (fs.existsSync(slug(path.join(WORK, p)))) fs.cpSync(slug(path.join(WORK, p)), path.join(process.env.KEEP_LOGS, `transcripts-${p}`), { recursive: true });
  if (process.env.KEEP_LOGS) fs.cpSync(T, process.env.KEEP_LOGS, { recursive: true, filter: (f) => !/\.sock$|keepttyd?\.sock/.test(f) && !fs.lstatSync(f).isSocket() });
  // Only what this run made: its project, its keeptty folder, and the transcripts of that project.
  for (const p of ['a', 'b', 'c']) fs.rmSync(slug(path.join(WORK, p)), { recursive: true, force: true });
  fs.rmSync(WORK, { recursive: true, force: true });
  fs.rmSync(T, { recursive: true, force: true });
  const real = results.filter((r) => r.ok !== null), pass = real.filter((r) => r.ok).length;
  console.log(`\n${pass}/${real.length} passed · ${cost.calls} API calls on ${cost.models.join(', ') || 'nothing'} · about $${cost.usd.toFixed(3)} at list prices · ${((Date.now() - t0) / 1000).toFixed(0)} s`);
  process.exit(pass === real.length ? 0 : 1);
}
