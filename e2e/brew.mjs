// Updating with Homebrew: each version has a folder of its own, and `brew upgrade` deletes the
// old one while the server and your agents run. Isolated temp HOME; no Homebrew needed, no
// network, $0.
//
//   node e2e/brew.mjs            (after `cargo build --release`)
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const BIN = process.env.KEEPTTY_BIN || path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../target/release/keeptty');
const results = [];
const check = (name, ok, detail = '') => {
  results.push(!!ok);
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`);
};
const T = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-brew-')));
const HOME = path.join(T, 'home');
const PH = path.join(T, 'keeptty');
const PRE = path.join(T, 'brew');
for (const d of [HOME, `${PRE}/bin`, `${PRE}/opt`]) fs.mkdirSync(d, { recursive: true });
fs.writeFileSync(path.join(HOME, '.zshrc'), "PS1='$ '\n");
const env = { HOME, ZDOTDIR: HOME, SHELL: '/bin/zsh', PATH: `${PRE}/bin:/usr/bin:/bin:/usr/sbin:/sbin`, TERM: 'xterm-256color', LANG: 'en_US.UTF-8', KEEPTTY_HOME: PH, KEEPTTY_CONFIG: path.join(T, 'config.toml'), KEEPTTY_NO_NOTIFY: '1', KEEPTTY_NO_CAFFEINATE: '1', KEEPTTY_NO_PBCOPY: '1', KEEPTTY_USAGE: '0' };
const keeptty = (...args) => spawnSync(`${PRE}/bin/keeptty`, args, { env, encoding: 'utf8', timeout: 30000, cwd: HOME });
const state = () => JSON.parse(keeptty('json').stdout);
const link = (to, at) => {
  fs.rmSync(at, { force: true });
  fs.symlinkSync(to, at);
};
/** What `brew install` and `brew upgrade` do: a new folder, two links, and the old folder is gone. */
function brew(version, old) {
  fs.mkdirSync(`${PRE}/Cellar/keeptty/${version}/bin`, { recursive: true });
  fs.copyFileSync(BIN, `${PRE}/Cellar/keeptty/${version}/bin/keeptty`);
  link(`../Cellar/keeptty/${version}/bin/keeptty`, `${PRE}/bin/keeptty`);
  link(`../Cellar/keeptty/${version}`, `${PRE}/opt/keeptty`);
  if (old) fs.rmSync(`${PRE}/Cellar/keeptty/${old}`, { recursive: true });
}
/** Claude Code runs this at every step of a turn: badges, questions and undo hang on it. */
function hook() {
  const cmd = JSON.parse(fs.readFileSync(path.join(PH, 'claude-hooks.json'), 'utf8')).hooks.Stop[0].hooks[0].command;
  const r = spawnSync('/bin/sh', ['-c', cmd], { env: { ...env, KEEPTTY_PANE: `%${Object.keys(state().panes)[0]}` }, input: '{}', encoding: 'utf8', timeout: 10000 });
  return { ok: r.status === 0 && fs.existsSync(path.join(PH, 'bin/tmux')), detail: (r.stderr.trim() || cmd).split(T).join('') };
}

try {
  brew('1.0.0');
  const made = keeptty('new', '-d', '-s', 'work');
  const a = state();
  check('starts from brew\'s folder', made.status === 0 && a.pid > 0, made.stderr.trim());
  let h = hook();
  check('Claude\'s hooks and the tmux link work', h.ok, h.detail);

  brew('1.1.0', '1.0.0');
  if (process.platform === 'darwin') {
    // (Linux tells a program its real folder, so 1.0.0 must already know the lasting address there too.)
    h = hook();
    check('…after the first `brew upgrade`', h.ok, h.detail);
  }
  let up = keeptty('upgrade');
  check('`keeptty upgrade` moves the sessions', up.status === 0 && state().pid === a.pid, (up.stdout + up.stderr).trim().split('\n').pop());

  brew('1.2.0', '1.1.0');
  h = hook();
  check('Claude\'s hooks and the tmux link still work after a second `brew upgrade`', h.ok, h.detail);
  up = keeptty('upgrade');
  const b = state();
  check('`keeptty upgrade` moves them again; same server, same shells', up.status === 0 && b.pid === a.pid && Object.entries(a.panes).every(([k, p]) => b.panes[k]?.shell_pid === p.shell_pid), (up.stdout + up.stderr).trim().split('\n').pop());
  const written = ['claude-hooks.json'].map((f) => fs.readFileSync(path.join(PH, f), 'utf8')).join() + fs.readlinkSync(path.join(PH, 'bin/tmux'));
  check('nothing keeptty wrote down names one version\'s folder', !written.includes('Cellar'));
} catch (e) {
  check('no exceptions', false, String(e?.stack || e).split('\n').slice(0, 3).join(' | '));
} finally {
  keeptty('kill-server');
  const ok = results.every(Boolean);
  console.log(`\n${results.filter(Boolean).length}/${results.length} passed`);
  if (ok) fs.rmSync(T, { recursive: true, force: true });
  else console.log(`files kept in ${T}`);
  process.exit(ok ? 0 : 1);
}
