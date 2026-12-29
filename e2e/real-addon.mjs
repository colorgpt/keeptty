// Undo in the REAL Claude Code, without keeptty around it, for $0: the model is a stand-in on
// this computer (fake-model.mjs), and Claude Code gets a throwaway home, settings folder and key.
//
//   node e2e/real-addon.mjs [path/to/claude ...]      (after `cargo build --release`)
//
// `keeptty undo on` adds the plugin with Claude Code's own commands; then one conversation in
// print mode: a turn that deletes files, /keeptty:undo, the next message, /keeptty:redo.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { fakeModel } from './fake-model.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const given = process.argv.slice(2);
const results = [];

async function one(claude) {
  const T = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-ra-')));
  const [HOME, CFG, P, KH, B] = ['home', 'claude', 'proj', 'keeptty', 'bin'].map((d) => path.join(T, d));
  for (const d of [HOME, CFG, path.join(P, 'src'), B]) fs.mkdirSync(d, { recursive: true });
  for (let i = 0; i < 5; i++) fs.writeFileSync(path.join(P, `src/f${i}.ts`), `export const f${i} = ${i};\n`);
  fs.writeFileSync(path.join(P, 'README.md'), 'hello\n');
  fs.symlinkSync(fs.realpathSync(claude), path.join(B, 'claude'));
  fs.symlinkSync(BIN, path.join(B, 'keeptty'));
  const api = await fakeModel();
  const env = {
    HOME, SHELL: '/bin/sh', LANG: 'en_US.UTF-8', TMPDIR: os.tmpdir(),
    PATH: `${B}:${path.dirname(process.execPath)}:/usr/bin:/bin:/usr/sbin:/sbin`,
    CLAUDE_CONFIG_DIR: CFG, KEEPTTY_HOME: KH, KEEPTTY_CONFIG: path.join(T, 'config.toml'),
    ANTHROPIC_BASE_URL: api.url, ANTHROPIC_API_KEY: 'not-a-key',
    DISABLE_AUTOUPDATER: '1', CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
  };
  const run = (cmd, ...args) => new Promise((ok) => {
    const t0 = Date.now();
    const c = spawn(cmd, args, { env, cwd: P, stdio: ['ignore', 'pipe', 'pipe'] });
    const t = setTimeout(() => c.kill('SIGKILL'), 60000);
    let out = '';
    c.stdout.on('data', (d) => (out += d));
    c.stderr.on('data', (d) => (out += d));
    c.on('close', (code) => (clearTimeout(t), ok({ code, out, ms: Date.now() - t0 })));
  });
  const v = (await run(path.join(B, 'claude'), '--version')).out.trim().split(' ')[0];
  const check = (name, ok, detail = '') => {
    results.push(!!ok);
    console.log(`${ok ? 'PASS' : 'FAIL'}  ${v}  ${name}${detail ? `  (${String(detail).replace(/\s+/g, ' ').slice(0, 500)})` : ''}`);
  };
  const tree = () => fs.readdirSync(P, { recursive: true }).sort().map((f) => (fs.statSync(path.join(P, f)).isFile() ? `${f}:${fs.readFileSync(path.join(P, f), 'utf8')}` : f)).join('|');
  const sid = crypto.randomUUID();
  let asked = 0;
  const say = (text) => run('claude', '-p', text, ...(asked++ ? ['--resume', sid] : ['--session-id', sid]), '--allowedTools', 'Bash', '--debug-file', path.join(T, 'debug.txt'));
  const p = (cmd) => run(path.join(B, cmd[0]), ...cmd.slice(1));

  const on = await p(['keeptty', 'undo', 'on']);
  check('`keeptty undo on`', on.code === 0 && /Undo is on in Claude Code/.test(on.out), on.out);
  const l = await p(['claude', 'plugin', 'list']);
  check('Claude Code lists it as enabled', /keeptty@keeptty/.test(l.out) && /enabled/.test(l.out), l.out);
  const ok = await p(['claude', 'plugin', 'validate', path.resolve(HERE, '../claude-plugin')]);
  check('and finds nothing wrong with it', ok.code === 0 && /passed/i.test(ok.out), ok.out);

  const t0 = tree();
  const a = await say('RUN: rm -rf src && echo two >> README.md && echo in=$KEEPTTY_UNDO_IN');
  const t1 = tree();
  check('a turn that deletes files', a.code === 0 && t1 !== t0 && !/f1\.ts/.test(t1), a.out);
  check('what Claude runs knows its conversation', api.calls.some((c) => c.did && c.body.includes(`in=${sid}`)));
  const before = api.calls.length;
  const u = await say('/keeptty:undo');
  check('/keeptty:undo puts it back', tree() === t0, u.out || '(this version prints nothing for a hook’s answer in print mode)');
  check('without asking the model', api.calls.length === before);
  await say('what now?');
  const heard = api.calls.slice(before).some((c) => c.body.includes('Undid the turn') && c.body.includes('src/f1.ts'));
  check('Claude hears of it with the next message', heard);
  const n = api.calls.length;
  await say('/keeptty:redo');
  check('/keeptty:redo', tree() === t1 && api.calls.length === n);
  const list = await p(['keeptty', 'undo', 'list']);
  check('the same steps in a terminal', /claude [0-9a-f]{4} .*“RUN: rm -rf src/.test(list.out), list.out);
  check('one step per turn', list.out.split('\n').filter((x) => /claude /.test(x)).length === 1);
  const off = await p(['keeptty', 'undo', 'off']);
  const l2 = await p(['claude', 'plugin', 'list']);
  check('`keeptty undo off`', off.code === 0 && !/keeptty@keeptty/.test(l2.out), off.out + l2.out);
  const log = path.join(KH, 'undo-claude/log');
  check('no hook had a problem', !fs.existsSync(log), fs.existsSync(log) ? fs.readFileSync(log, 'utf8') : '');
  api.close();
  return T;
}

const which = (process.env.PATH ?? '').split(':').map((d) => path.join(d, 'claude')).find((f) => fs.existsSync(f));
const all = given.length ? given : which ? [which] : [];
if (!all.length) {
  console.log('SKIP: no claude here');
  process.exit(0);
}
const dirs = await Promise.all(all.map((c) => one(c).catch((e) => (results.push(false), console.error(e), null))));
const good = results.every(Boolean);
console.log(`\n${results.filter(Boolean).length}/${results.length} checks passed`);
for (const d of dirs) if (d && good && !process.env.KEEP) fs.rmSync(d, { recursive: true, force: true });
  else if (d) console.log(`left for a look: ${d}`);
process.exit(good ? 0 : 1);
