// End-to-end test of undo in Claude Code without keeptty around it: the plugin's own hook.sh,
// run the way Claude Code runs it, with its JSON on stdin. No Claude and no key, so $0. (The
// same with a real Claude Code: real-addon.mjs.)
//
//   node e2e/undo-addon.mjs            (after `cargo build --release`)
//
// Checks:
//  1. a turn with rm, sed, new files: Claude Code is told what was deleted; /keeptty:undo puts
//     everything back exactly and never reaches the model; /keeptty:redo; the other commands
//  2. Claude hears once, with your next message, which files are different now
//  3. your own later edits stay
//  4. the first tool waits for the copy, at most ~4 s; a turn that ends before its copy is done
//  5. Claude killed in a turn, Esc in an old Claude Code, a quit in a turn, going on by itself
//  6. two Claudes in one folder; a Claude started by another one's command
//  7. inside keeptty the server records the turns, once; the commands work there too
//  8. no keeptty, an old keeptty, a folder undo doesn't cover, `undo.keep = false`
//  9. copies are encrypted; many hooks at once; how long a hook takes
// 10. `keeptty undo on` and `off`
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const PLUGIN = path.resolve(HERE, '../claude-plugin');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
function check(name, ok, detail = '') {
  results.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${String(detail).replace(/\s+/g, ' ').slice(0, 400)})` : ''}`);
}
async function until(f, ms = 8000) {
  for (const t0 = Date.now(); Date.now() - t0 < ms; await sleep(30)) {
    const v = await f();
    if (v) return v;
  }
  return null;
}

const T = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-addon-')));
const HOME = path.join(T, 'home');
const KH = path.join(T, 'keeptty');
const BINDIR = path.join(T, 'bin');
for (const d of [HOME, BINDIR]) fs.mkdirSync(d, { recursive: true });
fs.symlinkSync(BIN, path.join(BINDIR, 'keeptty'));
const base = {
  HOME,
  SHELL: '/bin/sh',
  PATH: `${BINDIR}:${path.dirname(process.execPath)}:/usr/bin:/bin:/usr/sbin:/sbin`,
  LANG: 'en_US.UTF-8',
  KEEPTTY_HOME: KH,
  KEEPTTY_CONFIG: path.join(T, 'config.toml'),
  KEEPTTY_NO_NOTIFY: '1',
  KEEPTTY_NO_CAFFEINATE: '1',
};
const cli = (cwd, ...args) => {
  const r = spawnSync(BIN, args, { env: base, cwd, encoding: 'utf8', timeout: 30000, stdio: ['ignore', 'pipe', 'pipe'] });
  return { code: r.status, out: r.stdout + r.stderr };
};
const sh = (cwd, cmd) => spawnSync('/bin/sh', ['-c', cmd], { cwd, env: base, encoding: 'utf8' });

/** Everything in a folder but .git: path, kind or mode, content. */
function tree(dir) {
  const out = [];
  const go = (d) => {
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
      const p = path.join(d, e.name);
      const rel = path.relative(dir, p);
      if (rel === '.git') continue;
      if (e.isDirectory()) out.push([rel, 'dir']), go(p);
      else if (e.isSymbolicLink()) out.push([rel, 'link', fs.readlinkSync(p)]);
      else out.push([rel, fs.statSync(p).mode & 0o777, fs.readFileSync(p, 'hex')]);
    }
  };
  go(dir);
  return JSON.stringify(out.sort((a, b) => (a[0] < b[0] ? -1 : 1)));
}

/** A project: some sources, a secret, a script, a link; a git repository unless told not to. */
function project(name, git = true) {
  const d = path.join(T, name);
  fs.mkdirSync(path.join(d, 'src/deep'), { recursive: true });
  for (let i = 0; i < 6; i++) fs.writeFileSync(path.join(d, `src/f${i}.ts`), `export const f${i} = ${i};\n`);
  fs.writeFileSync(path.join(d, 'src/deep/a.ts'), 'deep\n');
  fs.writeFileSync(path.join(d, 'README.md'), '# hello\nline two\n');
  fs.writeFileSync(path.join(d, '.env.local'), 'TOKEN=very-secret-value-123\n');
  fs.writeFileSync(path.join(d, 'run.sh'), '#!/bin/sh\necho hi\n', { mode: 0o755 });
  fs.symlinkSync('README.md', path.join(d, 'link'));
  if (git) {
    fs.writeFileSync(path.join(d, '.gitignore'), '.env.local\n');
    sh(d, 'git init -q && git add -A && git -c user.name=t -c user.email=t@example.com commit -qm one');
  }
  return d;
}

// Stands in for Claude Code: a process of its own that runs hooks as Claude does (`sh -c` with
// JSON on stdin), so that "is this Claude still alive?" is a real question.
const FAKE = path.join(T, 'claude.mjs');
fs.writeFileSync(
  FAKE,
  `import { spawn } from 'node:child_process';
import readline from 'node:readline';
readline.createInterface({ input: process.stdin }).on('line', (l) => {
  const { id, cmd, input, env } = JSON.parse(l);
  const t0 = Date.now();
  const c = spawn('/bin/sh', ['-c', cmd], { env: { ...process.env, ...env } });
  let out = '', err = '';
  c.stdout.on('data', (d) => (out += d));
  c.stderr.on('data', (d) => (err += d));
  c.on('close', (code) => console.log(JSON.stringify({ id, code, out, err, ms: Date.now() - t0 })));
  c.stdin.on('error', () => {});
  c.stdin.end(input);
}).on('close', () => process.exit(0));
`,
);
const HOOKS = Object.assign({}, ...['hooks.json', 'interrupt.json'].map((f) => JSON.parse(fs.readFileSync(path.join(PLUGIN, 'hooks', f), 'utf8')).hooks));
const claudes = [];
class Claude {
  constructor(cwd, { env = {}, sid = crypto.randomUUID(), plugin = PLUGIN } = {}) {
    Object.assign(this, { cwd, sid, plugin, n: 0, wait: new Map(), dir: cwd });
    this.envFile = path.join(T, `env-${sid}`);
    this.p = spawn(process.execPath, [FAKE], { cwd, env: { ...base, CLAUDE_PLUGIN_ROOT: plugin, CLAUDE_PROJECT_DIR: cwd, CLAUDE_CODE_ENTRYPOINT: 'cli', ...env }, stdio: ['pipe', 'pipe', 'inherit'] });
    this.p.stdin.on('error', () => {});
    let buf = '';
    this.p.stdout.on('data', (d) => {
      buf += d;
      for (let i; (i = buf.indexOf('\n')) >= 0; buf = buf.slice(i + 1)) {
        const m = JSON.parse(buf.slice(0, i));
        this.wait.get(m.id)?.(m);
      }
    });
    claudes.push(this);
  }
  /** Runs an event's hook if its matcher takes this tool. */
  hook(event, data = {}) {
    const h = HOOKS[event][0];
    if (h.matcher && !new RegExp(h.matcher).test(data.tool_name)) return Promise.resolve(null);
    const id = ++this.n;
    const input = JSON.stringify({ session_id: this.sid, cwd: this.dir, hook_event_name: event, ...data });
    const cmd = h.hooks[0].command.replaceAll('${CLAUDE_PLUGIN_ROOT}', this.plugin);
    this.p.stdin.write(JSON.stringify({ id, cmd, input, env: event === 'SessionStart' ? { CLAUDE_ENV_FILE: this.envFile } : {} }) + '\n');
    return new Promise((r) => this.wait.set(id, (m) => r({ ...m, json: m.out.trim() ? JSON.parse(m.out) : null })));
  }
  start(source = 'startup') {
    return this.hook('SessionStart', { source });
  }
  prompt(prompt) {
    return this.hook('UserPromptSubmit', { prompt });
  }
  tool(tool_name, tool_input = {}) {
    return this.hook('PreToolUse', { tool_name, tool_input });
  }
  stop() {
    return this.hook('Stop');
  }
  /** Claude runs a shell command: its hook first. */
  async bash(cmd, input = {}) {
    const h = await this.tool('Bash', { command: cmd, ...input });
    sh(this.dir, cmd);
    return h;
  }
  async turn(prompt, ...cmds) {
    await this.prompt(prompt);
    for (const c of cmds) await this.bash(c);
    return this.stop();
  }
  /** What /keeptty:... answers, or null if it went to the model. */
  async say(cmd) {
    const r = await this.prompt(cmd);
    return r.json?.decision === 'block' && r.json.hookSpecificOutput?.suppressOriginalPrompt ? r.json.reason : null;
  }
  kill(sig = 'SIGKILL') {
    return new Promise((r) => (this.p.once('exit', r), this.p.kill(sig)));
  }
}
const steps = (dir) => JSON.parse(cli(dir, 'undo', 'list', '--json', '-n', '100').out).turns;
/** Holds a project's store for a while, as a slow copy would. */
function hold(dir, ms) {
  const id = fs.readdirSync(path.join(KH, 'undo')).find((d) => steps(dir) && JSON.parse(cli(dir, 'undo', 'status', '--json').out).some((p) => p.root === dir) && holds.get(dir) === d) ?? holds.get(dir);
  const p = spawn('perl', ['-e', 'use Fcntl ":flock"; open(F, ">>", $ARGV[0]) or die; flock(F, LOCK_EX); $|=1; print "held\n"; select(undef,undef,undef,$ARGV[1]/1000);', path.join(KH, 'undo', id, 'lock'), String(ms)]);
  return new Promise((r) => p.stdout.once('data', () => r(p)));
}
/** Which folder of the store belongs to which project: the new one after its first copy. */
const holds = new Map();
async function first(c, dir) {
  const before = new Set(fs.existsSync(path.join(KH, 'undo')) ? fs.readdirSync(path.join(KH, 'undo')) : []);
  const r = await c.start();
  await until(() => fs.existsSync(path.join(KH, 'undo')) && fs.readdirSync(path.join(KH, 'undo')).some((d) => !before.has(d)));
  const d = fs.readdirSync(path.join(KH, 'undo')).find((x) => !before.has(x));
  if (d) holds.set(dir, d);
  await until(() => cli(dir, 'undo', 'list').code === 0);
  return r;
}

async function main() {
  // ---------- 1, 2: a destructive turn ----------
  const P = project('proj');
  const a = new Claude(P);
  const s = await first(a, P);
  check('the first start says that undo is on', /Undo is on\..*\/keeptty:undo/.test(s.json?.systemMessage), s.out + s.err);
  check('what Claude runs knows its conversation', fs.readFileSync(a.envFile, 'utf8') === `export KEEPTTY_UNDO_IN='${a.sid}'\n`);
  const t0 = tree(P);
  const p1 = await a.prompt('clean up the old files');
  check('your message goes to Claude as it is', p1.code === 0 && !p1.out && !p1.err, p1.out + p1.err);
  await a.bash('rm -rf src/deep src/f1.ts .env.local; printf "changed\\n" >> README.md; mkdir new; echo n > new/x.txt; chmod 644 run.sh; rm link');
  await a.tool('Edit', { file_path: path.join(P, 'src/f2.ts') });
  fs.writeFileSync(path.join(P, 'src/f2.ts'), 'edited\n');
  const e1 = await a.stop();
  const t1 = tree(P);
  check('the end of the turn says what it deleted', /^This turn deleted 4 files \(.*, …\)\. \/keeptty:undo brings them back\.$/.test(e1.json?.systemMessage), e1.out + e1.err);
  const git0 = sh(P, 'git status --porcelain=v2 --branch; git rev-parse HEAD; git stash list').stdout;
  const u = await a.say('/keeptty:undo');
  check('/keeptty:undo puts everything back exactly', u && tree(P) === t0, u);
  check('its answer: the turn, the files, how to take it back', /“clean up the old files”/.test(u) && /deleted \.env\.local/.test(u) && /added +new\/x\.txt/.test(u) && /\/keeptty:redo takes this back\. Claude hears about it with your next message\./.test(u) && !/\x1b/.test(u), u);
  check('git itself never changed', sh(P, 'git rev-parse HEAD; git stash list').stdout === git0.split('\n').slice(-2).join('\n') || sh(P, 'git status --porcelain').stdout === '', sh(P, 'git status --porcelain').stdout);
  const p2 = await a.prompt('and now?');
  const ctx = p2.json?.hookSpecificOutput?.additionalContext ?? '';
  check('Claude hears with your next message what is different now', /Undid the turn “clean up the old files”/.test(ctx) && /\.env\.local/.test(ctx) && /Removed: .*new\/x\.txt/.test(ctx) && !p2.json.decision, ctx);
  await a.stop();
  check('and only once', !(await a.prompt('thanks')).out);
  check('a turn that deletes nothing says nothing', !(await a.stop()).out);
  const re = await a.say('/keeptty:redo');
  check('/keeptty:redo', /^Redone: 8 files are as the turn left them\.\n\/keeptty:undo takes this back\./.test(re) && tree(P) === t1, re);
  check('and undo again', (await a.say('/keeptty:undo')) && tree(P) === t0);
  const none = await a.say('/keeptty:undo');
  check('nothing left to undo', /Nothing to undo in this conversation/.test(none), none);

  const list = await a.say('/keeptty:undo list');
  const n1 = list?.match(/#(\d+) .*clean up the old files/)?.[1];
  check('/keeptty:undo list', n1 && new RegExp(`claude ${a.sid.slice(0, 4)}`).test(list) && /undo +.*of step/.test(list), list);
  const show = await a.say(`/keeptty:undo show ${n1} README.md`);
  check('/keeptty:undo show, one file', /README\.md \(changed\)/.test(show) && /\+ changed/.test(show) && !/f1\.ts/.test(show), show);
  await a.say('/keeptty:redo');
  const one = await a.say(`/keeptty:undo ${n1} '.env.local' src/deep`);
  check('/keeptty:undo N with files', /TOKEN/.test(sh(P, 'cat .env.local').stdout) && fs.existsSync(path.join(P, 'src/deep/a.ts')) && !fs.existsSync(path.join(P, 'src/f1.ts')), one);
  await a.say(`/keeptty:undo ${n1}`);
  check('and the rest of it', tree(P) === t0);
  const saved = await a.say('/keeptty:undo save before the big one');
  const sn = saved?.match(/step (\d+)/)?.[1];
  sh(P, 'rm README.md');
  check('/keeptty:undo save, and back to it', sn && (await a.say(`/keeptty:undo ${sn}`)) && tree(P) === t0, saved);
  const help = await a.say('/keeptty:undo help');
  check('/keeptty:undo help', /\/keeptty:undo --since 12/.test(help) && !/\/\/keeptty/.test(help), help);
  const forget = await a.say('/keeptty:undo forget');
  check('forget only in a terminal', /In a terminal: keeptty undo forget/.test(forget) && steps(P).length > 0, forget);
  check('a wrong number', /isn't a step number/.test(await a.say('/keeptty:undo abc')) && /there is no step 999/.test(await a.say('/keeptty:undo 999')));
  const more = await a.say('/keeptty:undo\nand fix the tests');
  check('more lines after it: nothing is done, and it says why', /on its own/.test(more) && tree(P) === t0, more);
  check('VS Code puts the open file in front', /list|claude/.test((await a.say('<ide_opened_file>x opened /p/a.ts</ide_opened_file>\n/keeptty:undo list')) ?? ''));
  check('a message about the command goes to Claude', (await a.say('what does /keeptty:undo do?')) === null);
  await a.stop();

  // ---------- 3: your own edits ----------
  await a.turn('change two files', 'echo one >> src/f3.ts; echo two >> src/f4.ts; rm src/f5.ts');
  fs.appendFileSync(path.join(P, 'src/f4.ts'), 'mine\n');
  const own = await a.say('/keeptty:undo');
  check('your own later edit stays, and undo says so', fs.readFileSync(path.join(P, 'src/f4.ts'), 'utf8').endsWith('two\nmine\n') && !/one/.test(fs.readFileSync(path.join(P, 'src/f3.ts'), 'utf8')) && fs.existsSync(path.join(P, 'src/f5.ts')) && /Left alone:[\s\S]*src\/f4\.ts[\s\S]*changed again after this/.test(own), own);
  sh(P, 'git checkout -q -- .');

  // ---------- 4: slow copies ----------
  const t4 = tree(P);
  let h = await hold(P, 1500);
  const p4 = await a.prompt('slow one');
  const b4 = await a.bash('rm -rf src');
  check("your message isn't held up; the first tool waits for the copy", p4.ms < 700 && b4.ms > 700 && b4.ms < 3500, `${p4.ms} ms, ${b4.ms} ms`);
  const b5 = await a.bash('echo x > x.txt');
  check('the next tool waits for nothing', b5.ms < 500, `${b5.ms} ms`);
  await a.stop();
  check('and all of it can be undone', (await a.say('/keeptty:undo')) && tree(P) === t4);
  h = await hold(P, 6500);
  await a.prompt('very slow one');
  const b6 = await a.tool('Bash', { command: 'true' });
  check('never longer than about 4 s', b6.ms > 3000 && b6.ms < 5200, `${b6.ms} ms`);
  const e6 = await a.stop();
  check('a turn that ends before its copy: Claude goes on at once', e6.ms < 700 && !e6.out, `${e6.ms} ms`);
  fs.writeFileSync(path.join(P, 'after.txt'), 'mine\n');
  await until(() => h.exitCode !== null, 9000);
  await sleep(300);
  await a.turn('next', 'rm src/f0.ts');
  const l4 = steps(P);
  check('and no turn is left open', l4.every((t) => t.end || t.kind !== 'turn'), l4.filter((t) => !t.end).map((t) => t.prompt));
  await a.say('/keeptty:undo');
  check("nor takes your file", fs.existsSync(path.join(P, 'after.txt')) && fs.existsSync(path.join(P, 'src/f0.ts')));

  // ---------- 5: turns without an end ----------
  const Q = project('crash');
  const c = new Claude(Q);
  await first(c, Q);
  const q0 = tree(Q);
  await c.prompt('this one is killed');
  await c.bash('rm -rf src; echo half > half.txt');
  await c.kill();
  const k = cli(Q, 'undo', '-y');
  check('Claude killed in a turn: `keeptty undo` in a terminal', k.code === 0 && tree(Q) === q0 && /it was cut off/.test(k.out), k.out);
  const back = new Claude(Q, { sid: c.sid });
  const r5 = await back.start('resume');
  check('the greeting comes once', !r5.out, r5.out);
  const n5 = await back.prompt('go on');
  check('and that Claude, resumed, hears of the undo', /this one is killed/.test(n5.json?.hookSpecificOutput?.additionalContext), n5.out);
  await back.bash('rm README.md');
  const esc = await back.say('/keeptty:undo');
  check('Esc in a Claude Code that has no hook for it: undo still means that turn', tree(Q) === q0 && /“go on”/.test(esc), esc);
  await back.prompt('interrupted');
  await back.bash('rm run.sh');
  await back.hook('Interrupt');
  fs.writeFileSync(path.join(Q, 'mine.txt'), 'x');
  const esc2 = await back.say('/keeptty:undo');
  check('Esc in a newer one: what you do after it is not in the turn', fs.existsSync(path.join(Q, 'run.sh')) && fs.existsSync(path.join(Q, 'mine.txt')) && !/cut off/.test(esc2), esc2);
  sh(Q, 'rm mine.txt');
  await back.prompt('quits in a turn');
  await back.bash('rm run.sh');
  const end = await back.hook('SessionEnd', { reason: 'other' });
  check('quitting in a turn takes no time', end.ms < 600, `${end.ms} ms`);
  await back.kill('SIGTERM');
  check('and ends the turn', await until(() => steps(Q).find((t) => t.prompt === 'quits in a turn')?.end));
  cli(Q, 'undo', '-y');
  const g = new Claude(Q);
  await g.start();
  await g.turn('start a build', 'echo built > out.txt');
  await g.bash('rm run.sh'); // an agent in the background goes on, with no message of yours
  await g.stop();
  check('Claude going on by itself is recorded too', (await g.say('/keeptty:undo')) && fs.existsSync(path.join(Q, 'run.sh')), steps(Q).slice(0, 3).map((t) => `${t.kind} ${t.prompt} ${t.files.length}`));

  // ---------- 6: more than one Claude ----------
  const R = project('two');
  const r0 = tree(R);
  const x = new Claude(R);
  await first(x, R);
  const y = new Claude(R);
  await y.start();
  await x.turn('x works', 'rm src/f0.ts');
  await y.turn('y works', 'rm src/f1.ts');
  const ux = await x.say('/keeptty:undo');
  check("undo means this conversation's turn, not the newest", /“x works”/.test(ux) && fs.existsSync(path.join(R, 'src/f0.ts')) && !fs.existsSync(path.join(R, 'src/f1.ts')), ux);
  const nx = await x.say('/keeptty:undo');
  check('and points to the others', /Nothing to undo in this conversation/.test(nx) && /\/keeptty:undo list/.test(nx), nx);
  await y.say('/keeptty:undo');
  check('both back', tree(R) === r0);
  await x.prompt('x edits');
  await x.tool('Write', { file_path: path.join(R, 'x.txt') });
  fs.writeFileSync(path.join(R, 'x.txt'), 'x');
  await y.prompt('y deletes');
  await y.bash('rm src/f2.ts');
  await y.stop();
  const uy = await y.say('/keeptty:undo');
  check('both at work: only what is certainly not the other one’s', fs.existsSync(path.join(R, 'x.txt')) && new RegExp(`claude ${x.sid.slice(0, 4)}`).test(uy), uy);
  const term = cli(R, 'undo', 'show');
  check('a terminal hears that one is at work', new RegExp(`claude ${x.sid.slice(0, 4)} is working in this folder right now`).test(cli(R, 'undo', '--all').out + cli(R, 'redo').out), term.out);
  await x.stop();
  sh(R, 'git checkout -q -- . && rm -f x.txt');
  const outer = new Claude(R);
  await outer.start();
  await outer.prompt('ask another claude');
  await outer.tool('Bash', { command: 'claude -p "delete it"' });
  const inner = new Claude(R, { env: { KEEPTTY_UNDO_IN: outer.sid, CLAUDE_CODE_ENTRYPOINT: 'sdk-cli' } });
  await inner.start();
  await inner.turn('delete it', 'rm src/f3.ts');
  await inner.kill('SIGTERM');
  await outer.stop();
  const ls = steps(R);
  check("a Claude started by Claude's command is part of that turn", !ls.some((t) => t.prompt === 'delete it') && (await outer.say('/keeptty:undo')) && fs.existsSync(path.join(R, 'src/f3.ts')), ls.slice(0, 2).map((t) => t.prompt));
  const later = new Claude(R, { env: { KEEPTTY_UNDO_IN: outer.sid } });
  await later.start();
  await later.turn('on its own', 'rm src/f3.ts');
  check('but not when that turn is over', steps(R).some((t) => t.prompt === 'on its own'));
  await later.say('/keeptty:undo');

  // Without git: `cd src` doesn't make `src` a project.
  const N = project('nogit', false);
  const n = new Claude(N);
  await first(n, N);
  const n0 = tree(N);
  n.dir = path.join(N, 'src');
  await n.turn('from a subfolder', 'rm ../README.md f1.ts');
  const un = await n.say('/keeptty:undo');
  check('from a subfolder, without git', tree(N) === n0, un);

  // ---------- 7: inside keeptty ----------
  const V = project('pane');
  const mk = spawnSync(BIN, ['new', '-d', '-s', 'one'], { env: base, cwd: V, encoding: 'utf8', timeout: 20000 });
  const pid = Number(fs.readFileSync(path.join(KH, 'keepttyd.pid'), 'utf8'));
  try {
    const pane = Object.keys(JSON.parse(cli(T, 'json').out).panes)[0];
    const v = new Claude(V, { env: { KEEPTTY_PANE: pane } });
    await v.start();
    const hook = (event, data = {}) => spawnSync(BIN, ['hook', event], { env: { ...base, KEEPTTY_PANE: pane }, cwd: V, encoding: 'utf8', input: JSON.stringify({ session_id: v.sid, cwd: V, ...data }) });
    const both = async (event, data) => (hook(event, data), v.hook(event, data));
    await both('SessionStart', { source: 'startup' });
    const v0 = tree(V);
    await both('UserPromptSubmit', { prompt: 'in a pane' });
    await both('PreToolUse', { tool_name: 'Bash', tool_input: { command: 'rm' } });
    sh(V, 'rm -rf src');
    await both('Stop');
    const vs = await until(() => {
      const l = steps(V).filter((t) => t.prompt === 'in a pane' && t.end);
      return l.length && l;
    });
    check('in a pane the server records the turn, once', vs?.length === 1 && vs[0].pane === Number(pane), JSON.stringify(vs?.map((t) => [t.pane, t.prompt])) + mk.stderr);
    hook('UserPromptSubmit', { prompt: '/keeptty:undo' });
    const vu = await v.say('/keeptty:undo');
    check('and /keeptty:undo works there', tree(V) === v0, vu);
    const st = JSON.parse(cli(T, 'json').out).panes[pane].agent?.state;
    check("without the pane saying that Claude is at work", st !== 'working', st);
    // A server that starts must leave a Claude outside alone that is in the middle of a turn.
    await g.prompt('long one');
    await g.bash('rm run.sh');
    process.kill(pid);
    await until(() => spawnSync('kill', ['-0', String(pid)]).status !== 0);
    spawnSync(BIN, ['new', '-d', '-s', 'two'], { env: base, cwd: V, encoding: 'utf8', timeout: 20000 });
    await sleep(700);
    const open = steps(Q).find((t) => t.prompt === 'long one');
    check("a server that starts doesn't end another Claude's turn", open && !open.end, JSON.stringify(open?.end));
    await g.stop();
    await g.say('/keeptty:undo');
  } finally {
    try {
      process.kill(Number(fs.readFileSync(path.join(KH, 'keepttyd.pid'), 'utf8')));
    } catch {}
  }

  // ---------- 8: when it can't work ----------
  const W = project('without');
  const bare = { PATH: '/usr/bin:/bin' };
  const w = new Claude(W, { env: bare });
  const w1 = await w.start();
  const w2 = await w.prompt('hi');
  const w3 = await w.tool('Bash', { command: 'true' });
  check('no keeptty: says how to get it, once, and is silent after that', /needs the keeptty program.*install\.sh/.test(w1.json?.systemMessage) && [w2, w3].every((r) => r.code === 0 && !r.out && !r.err), w1.out + w2.out + w2.err);
  const old = path.join(T, 'old');
  fs.mkdirSync(old);
  fs.writeFileSync(path.join(old, 'keeptty'), '#!/bin/sh\necho "\\"hook\\" isn\'t a step number"\nexit 1\n', { mode: 0o755 });
  const o = new Claude(W, { env: { PATH: `${old}:/usr/bin:/bin` } });
  const o1 = await o.start();
  check('an old keeptty: says to update it', /too old for the add-on/.test(o1.json?.systemMessage), o1.out);
  const hm = new Claude(HOME);
  const h1 = await hm.start();
  await hm.prompt('hi');
  const h2 = await hm.stop();
  const h3 = await hm.say('/keeptty:undo');
  check('your home folder: said once, and /keeptty:undo says why', /^keeptty: /.test(h1.json?.systemMessage) && !h2.out && /Nothing to undo here/.test(h3), `${h1.out} ${h3}`);
  fs.writeFileSync(base.KEEPTTY_CONFIG, '[undo]\nkeep = false\n');
  const off = new Claude(W);
  const f1 = await off.start();
  await off.turn('nothing is kept', 'rm README.md');
  await sleep(300);
  check('`undo.keep = false` keeps nothing', !f1.out && !JSON.parse(cli(T, 'undo', 'status', '--json').out).some((p) => p.root === W));
  fs.writeFileSync(base.KEEPTTY_CONFIG, '');

  // ---------- 9: private, many at once, fast ----------
  const plain = [];
  const go = (d) => {
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
      const f = path.join(d, e.name);
      if (e.isDirectory()) go(f);
      else if (e.isFile()) {
        const b = fs.readFileSync(f);
        for (const s of ['very-secret-value-123', 'clean up the old files', 'export const f1']) if (b.includes(s)) plain.push(`${path.relative(KH, f)}: ${s}`);
      }
    }
  };
  go(path.join(KH, 'undo'));
  go(path.join(KH, 'undo-claude'));
  check("files and messages aren't readable in the copies", !plain.length, plain.join(', '));
  const st9 = fs.statSync(path.join(KH, 'undo-claude'));
  const loose = fs.readdirSync(path.join(KH, 'undo-claude')).filter((f) => fs.statSync(path.join(KH, 'undo-claude', f)).mode & 0o077);
  check('and nobody else on this computer can read the notes', !(st9.mode & 0o077) && !loose.length, loose.join(' '));
  const m = new Claude(R);
  await m.start();
  await m.prompt('many at once');
  await Promise.all(Array.from({ length: 24 }, (_, i) => m.tool('Write', { file_path: path.join(R, `w${i}.txt`) })));
  const note = JSON.parse(fs.readFileSync(path.join(KH, 'undo-claude', `${m.sid}.json`), 'utf8'));
  check('24 tools at once: none is lost', note.touched.length === 24, note.touched.length);
  await m.stop();
  const ms = { prompt: [], tool: [], stop: [] };
  for (let i = 0; i < 8; i++) {
    ms.prompt.push((await m.prompt(`speed ${i}`)).ms);
    await m.bash(`echo ${i} > s.txt`);
    ms.tool.push((await m.tool('Bash', { command: 'true' })).ms);
    ms.stop.push((await m.stop()).ms);
  }
  const mid = (v) => v.sort((p, q) => p - q)[v.length >> 1];
  check('a hook takes no time you would notice', mid(ms.prompt) < 250 && mid(ms.tool) < 150 && mid(ms.stop) < 400, `prompt ${mid(ms.prompt)} ms, tool ${mid(ms.tool)} ms, stop ${mid(ms.stop)} ms`);
  check('tools that only read have no hook at all', (await m.tool('Read')) === null && (await m.tool('Grep')) === null && (await m.tool('mcp__db__write')) !== null && (await m.tool('BashOutput')) !== null);

  // ---------- 10: on and off ----------
  const log = path.join(T, 'claude.log');
  const cl = path.join(T, 'withclaude');
  fs.mkdirSync(cl);
  fs.writeFileSync(path.join(cl, 'claude'), `#!/bin/sh\necho "$*" >> '${log}'\n[ -f '${T}/fail' ] && [ "$2" = install ] && { echo "no network"; exit 1; }\nexit 0\n`, { mode: 0o755 });
  const withC = (...args) => {
    const r = spawnSync(BIN, args, { env: { ...base, PATH: `${cl}:/usr/bin:/bin` }, cwd: T, encoding: 'utf8' });
    return { code: r.status, out: r.stdout + r.stderr };
  };
  const on = withC('undo', 'on');
  const D = path.join(KH, 'claude-plugin');
  check('`keeptty undo on` gives Claude Code the plugin', on.code === 0 && /Undo is on in Claude Code/.test(on.out) && fs.readFileSync(log, 'utf8').endsWith(`plugin marketplace add ${D}\nplugin install keeptty@keeptty\n`), on.out + fs.readFileSync(log, 'utf8'));
  const same = (d, rel = '') => fs.readdirSync(path.join(PLUGIN, rel), { withFileTypes: true }).every((e) => {
    const f = path.join(rel, e.name);
    if (e.isDirectory()) return same(d, f);
    return /icon\.png|LICENSE/.test(e.name) || (fs.existsSync(path.join(d, f)) && fs.readFileSync(path.join(d, f), 'utf8') === fs.readFileSync(path.join(PLUGIN, f), 'utf8') && (fs.statSync(path.join(d, f)).mode & 0o111) === (fs.statSync(path.join(PLUGIN, f)).mode & 0o111));
  });
  check('all of it', same(path.join(D, 'keeptty')) && JSON.parse(fs.readFileSync(path.join(D, '.claude-plugin/marketplace.json'), 'utf8')).plugins[0].source === './keeptty');
  const far = new Claude(W, { env: bare, plugin: path.join(D, 'keeptty') });
  const fr = await far.start();
  check('which knows this keeptty, wherever it is', !/Install/.test(fr.out) && /Undo is on/.test(fr.json?.systemMessage), fr.out);
  fs.writeFileSync(path.join(T, 'fail'), '');
  const bad = withC('undo', 'on');
  check('when Claude Code refuses it, its words and the way by hand', bad.code === 1 && /no network/.test(bad.out) && /\/plugin marketplace add colorgpt\/keeptty/.test(bad.out), bad.out);
  const offR = withC('undo', 'off');
  check('`keeptty undo off`', offR.code === 0 && /uninstall keeptty@keeptty\nplugin marketplace remove keeptty\n$/.test(fs.readFileSync(log, 'utf8')) && !fs.existsSync(D), offR.out);
  // (Only where there is none: keeptty also looks in the usual folders, and this test must
  // never run a real one.)
  const real = [...base.PATH.split(':'), '/opt/homebrew/bin', '/usr/local/bin'].some((d) => fs.existsSync(path.join(d, 'claude')));
  if (!real) {
    const nc = cli(T, 'undo', 'on');
    check('no Claude Code: how to do it by hand', nc.code === 1 && /Couldn't find the `claude` command/.test(nc.out) && /\/plugin install keeptty@keeptty/.test(nc.out), nc.out);
  }
  const logged = path.join(KH, 'undo-claude/log');
  check('no hook had a problem', !fs.existsSync(logged), fs.existsSync(logged) ? fs.readFileSync(logged, 'utf8') : '');
}

let bad = null;
try {
  await main();
} catch (e) {
  bad = e;
  console.error(e);
}
for (const c of claudes) c.p.kill('SIGKILL');
const failed = results.filter((r) => !r.ok);
console.log(`\n${results.length - failed.length}/${results.length} checks passed`);
await sleep(200);
if (!failed.length && !bad) fs.rmSync(T, { recursive: true, force: true });
else console.log(`left for a look: ${T}`);
process.exit(failed.length || bad ? 1 : 0);
