// Keyless with the real store, the macOS login Keychain: adds ONE item with a FAKE value
// (service "keeptty-keyless", account "keeptty-selftest-fake"), checks that keeptty's relay reads
// it, and removes it again. Nothing else in your Keychain is read or changed.
//
//   node e2e/keyless-keychain.mjs
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const OUT = path.join(HERE, 'out');
const NAME = 'keeptty-selftest-fake';
const FAKE = `sk-proj-FAKEKEYCHAINTEST${Math.random().toString(36).slice(2)}${Date.now()}`;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
const check = (name, ok, detail = '') => {
  results.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`);
};
const T = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-kc-')));
const HOME = path.join(T, 'home');
fs.mkdirSync(HOME);
fs.writeFileSync(path.join(HOME, '.zshrc'), `PS1='$ '\nunsetopt PROMPT_SP\n`);
// Your real HOME: macOS finds the login Keychain through it. A minimal zsh config.
const env = { HOME: os.homedir(), ZDOTDIR: HOME, SHELL: '/bin/zsh', PATH: '/usr/bin:/bin', TERM: 'xterm-256color', LANG: 'en_US.UTF-8', KEEPTTY_HOME: path.join(T, 'keeptty'), KEEPTTY_NO_NOTIFY: '1', KEEPTTY_NO_CAFFEINATE: '1', KEEPTTY_USAGE: '0' };
const keeptty = (...a) => execFileSync(BIN, a, { env, encoding: 'utf8', timeout: 20000 }).trim();
// Metadata only (no -w): never prints the value.
const itemExists = () => spawnSync('security', ['find-generic-password', '-s', 'keeptty-keyless', '-a', NAME], { encoding: 'utf8' }).status === 0;

try {
  const add = spawnSync(BIN, ['keyless', 'add', NAME, '--host', 'api.fake-openai.test', '--env', 'SELFTEST_KEY'], { env, input: `${FAKE}\n`, encoding: 'utf8', timeout: 20000 });
  check('keeptty keyless add stores the key in the login Keychain', add.status === 0 && /login Keychain/.test(add.stdout) && itemExists(), add.stderr.trim());
  check('no file in keeptty’s folder holds it', !fs.readdirSync(path.join(env.KEEPTTY_HOME, 'keyless')).some((f) => fs.readFileSync(path.join(env.KEEPTTY_HOME, 'keyless', f)).includes(FAKE)));
  const id = keeptty('new', '-s', 'kc', '--keyless', '-c', T);
  await sleep(1500);
  fs.writeFileSync(path.join(T, 'leak.txt'), `${FAKE}\n`);
  keeptty('send', '-t', id, '-l', `cat ${T}/leak.txt`);
  keeptty('send', '-t', id, 'Enter');
  let screen = '';
  for (let i = 0; i < 40; i++) {
    await sleep(150);
    screen = keeptty('capture', '-t', id);
    if (screen.includes(`[keyless:${NAME}]`)) break;
  }
  check('the relay read it from the Keychain (a printed copy is masked in the pane)', screen.includes(`[keyless:${NAME}]`) && !screen.includes(FAKE));
} catch (e) {
  check('no crash in the test itself', false, String(e?.stack || e));
} finally {
  try {
    keeptty('kill-server');
  } catch {}
  spawnSync(BIN, ['keyless', 'rm', NAME], { env, encoding: 'utf8' });
  check('keeptty keyless rm removes the item from the Keychain', !itemExists());
  if (itemExists()) spawnSync('security', ['delete-generic-password', '-s', 'keeptty-keyless', '-a', NAME]);
  fs.rmSync(T, { recursive: true, force: true });
  const pass = results.filter((r) => r.ok).length;
  console.log(`\n${pass}/${results.length} passed`);
  const resFile = path.join(OUT, 'RESULTS.md');
  const prev = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').replace(/\n## Keyless with the macOS Keychain[\s\S]*?(?=\n## |$)/g, '') : '';
  fs.writeFileSync(
    resFile,
    prev.trimEnd() +
      '\n' +
      ['', '## Keyless with the macOS Keychain (one FAKE item, removed after)', '', `${new Date().toISOString()} · ${pass}/${results.length} passed`, '', '| | Check | Detail |', '|---|---|---|', ...results.map((r) => `| ${r.ok ? '✅' : '❌'} | ${r.name} | ${String(r.detail).replace(/\|/g, '\\|')} |`), ''].join('\n'),
  );
  process.exit(pass === results.length ? 0 : 1);
}
