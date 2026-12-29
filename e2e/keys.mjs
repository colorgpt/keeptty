// The keys after Ctrl-b where keeptty has more than tmux, or something of its own (what is the
// same as in tmux is compared with the real tmux in tmux-keys.mjs): the window list with what
// each agent is doing, narrowing by typing, help, prompts, menus, suspend, settings.
//
//   node e2e/keys.mjs            all of it, several parts at a time
//   node e2e/keys.mjs list help  only these parts
//
// A fake Claude stands in (no API calls). Everything lives in a temp folder.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { openWindow } from './window.mjs';
import { T, keepttyDriver, pool, press } from './tmux-keys.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BIN = process.env.KEEPTTY_BIN || path.resolve(HERE, '../target/release/keeptty');
const OUT = path.join(HERE, 'out');
const HOME = path.join(T, 'home');
const FAKE = path.join(T, 'fakebin');
fs.mkdirSync(FAKE, { recursive: true });
fs.copyFileSync(path.join(HERE, 'fake-claude.mjs'), path.join(FAKE, 'claude'));
fs.chmodSync(path.join(FAKE, 'claude'), 0o755);
const PATH = `${FAKE}:${path.dirname(process.execPath)}:/usr/bin:/bin:/usr/sbin:/sbin`;
fs.writeFileSync(path.join(HOME, '.zshrc'), `export PATH="${PATH}"\nPS1='$ '\nunsetopt PROMPT_SP\n`);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const results = [];
/** A part of the test: its own server, windows and checks. */
function part(name, config, fn, more = {}) {
  return {
    name,
    async run() {
      const k = keepttyDriver(config, { PATH, ...more });
      const wins = [];
      const check = (what, ok, detail = '') => {
        results.push(!!ok);
        console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}: ${what}${detail && !ok ? `\n        ${String(detail).split('\n').join('\n        ')}` : ''}`);
      };
      const open = async (size) => {
        const w = k.open(size);
        wins.push(w);
        await w.waitFor(/\$ /, 8000);
        return w;
      };
      const until = async (pred, ms = 6000) => {
        const t0 = Date.now();
        for (;;) {
          try {
            const j = k.json();
            if (pred(j)) return j;
            if (Date.now() - t0 > ms) return j;
          } catch {}
          if (Date.now() - t0 > ms) return k.json();
          await sleep(80);
        }
      };
      /** Waits until `pred` holds, and says whether it did: a slow machine may need a moment more. */
      const soon = async (pred, ms = 4000) => {
        for (const t0 = Date.now(); ; await sleep(40)) {
          try {
            if (pred()) return true;
          } catch {}
          if (Date.now() - t0 > ms) return false;
        }
      };
      const over = () => k.json().over[0];
      /** What is open over the panes, once `pred` holds for it (or as it is after 4 s). */
      const shown = async (pred) => {
        await soon(() => pred(over()));
        return over();
      };
      try {
        await fn({ ...k, check, open, until, soon, shown, over, now: () => where(k.json()) });
      } catch (e) {
        check('no exception', false, e.stack);
      } finally {
        wins.forEach((w) => w.kill());
        k.run('kill-server');
      }
    },
  };
}
/** Where the first attached window is: "session:window.pane". */
function where(j, i = 0) {
  const s = j.sessions.find((x) => x.name === j.attached[i]);
  return `${s.name}:${s.active}.%${s.windows[s.active].active}`;
}
const active = (j) => {
  const s = j.sessions.find((x) => x.name === j.attached[0]);
  return s.windows[s.active].active;
};
const last = (s) => s.trimEnd().split('\n').at(-1);

const parts = [
  part('list', '', async ({ run, json, open, until, soon, shown, over, now, check, text }) => {
    const w = await open({ cols: 130, rows: 40 });
    const proj = path.join(HOME, 'shop-api');
    const docs = path.join(HOME, 'shop-docs');
    for (const d of [proj, docs]) fs.mkdirSync(d, { recursive: true });
    // main: 0 a shell, 1 Claude asking, 2 Claude working. two: 0 Claude done.
    run('new-window', '-c', proj);
    run('new-window', '-c', docs);
    run('new', '-s', 'two', '-c', proj);
    let j = json();
    const [, w1, w2] = j.sessions[0].windows.map((x) => x.active);
    const other = j.sessions[1].windows[0].active;
    for (const p of [w1, w2, other]) run('send', '-t', `%${p}`, 'claude', 'Enter');
    await until((s) => [w1, w2, other].every((p) => s.panes[p].agent?.session_id));
    run('send', '-t', `%${w1}`, 'ask', 'Enter');
    run('send', '-t', `%${w2}`, 'work', 'Enter');
    run('send', '-t', `%${other}`, 'turn tidy the tests', 'Enter');
    await sleep(300);
    run('send', '-t', `%${other}`, 'done', 'Enter');
    await until((s) => s.panes[w1].agent?.state === 'blocked' && s.panes[w2].agent?.state === 'working' && s.panes[other].agent?.state === 'done');
    await press(w, 'C-b 0');
    await until((s) => s.sessions[0].active === 0);

    await press(w, 'C-b w');
    let o = await shown((x) => x?.rows.length === 6);
    check('Ctrl-b w lists every window of every session', o?.rows.length === 6 && o.sel === 1, JSON.stringify(o, null, 1));
    check('the agent that waits says what it asks', /● claude needs you \d+s: .*permission/.test(o.rows[2]), o.rows[2]);
    check('the others say what they do', /… claude working \d+s/.test(o.rows[3]) && /✓ claude done \d+s/.test(o.rows[5]), o.rows.join('\n'));
    check('a session says how many wait in it', /1 needs you.*1 working/.test(o.rows[0]) && /1 done/.test(o.rows[4]), o.rows.join('\n'));
    check('it shows on the screen', (await w.waitFor(/claude needs you/, 2000)) && (await w.waitFor(/shop-api/, 4000)) && (await w.waitFor(/\(5\)/, 4000)), w.text());
    await press(w, 'Down');
    check('under the list: what the chosen window shows right now', await w.waitFor(/[├─] %\d+[\s\S]*fake claude args/, 4000), w.text());
    fs.mkdirSync(OUT, { recursive: true });
    w.saveHtml(path.join(OUT, 'keys-list.html'), 'keeptty: Ctrl-b w, every window with what its agent is doing', [new RegExp(os.userInfo().username, 'i')]);
    await press(w, 'Esc ~100');
    check('Esc closes it and changes nothing', (await soon(() => !over())) && now() === `main:0.%${j.sessions[0].windows[0].active}`);

    w.proc.write('\x02');
    await sleep(60);
    w.proc.write('\x17');
    await sleep(150);
    check('Ctrl may still be held: Ctrl-b Ctrl-w', await soon(() => over()?.what === 'Windows'));
    for (const c of 'needs') w.proc.write(c);
    await until((j) => j.over[0]?.typed === 'needs');
    o = over();
    check('typing narrows it', o.typed === 'needs' && o.rows.length === 1 && o.sel === 0, JSON.stringify(o));
    check('…and shows what was typed', (await w.waitFor(/windows needs▏/, 4000)), w.text().split('\n')[0]);
    await press(w, 'Enter ~150');
    check('Enter goes there', await soon(() => now() === `main:1.%${w1}`), now());
    check('the letters never reach a program', !/needs$/m.test(text(j.sessions[0].windows[0].active)));

    await press(w, 'C-b w');
    for (const c of 'shop two') w.proc.write(c);
    await until((j) => j.over[0]?.typed === 'shop two');
    check('every word counts: folder and session', over().rows.length === 1 && /^two/.test(over().rows[0]), over().rows.join('\n'));
    await press(w, 'C-w C-w ~50');
    check('Ctrl-w takes back a word', await soon(() => over().typed === ''), over()?.typed);
    await press(w, 'z z z ~100');
    check('nothing matches: it says so', (await soon(() => over().rows.length === 0)) && (await w.waitFor(/nothing matches/, 4000)));
    await press(w, 'Enter BSpace BSpace BSpace ~50 t w o ~50 Enter ~150');
    check('a window of another session: that session shows', await soon(() => now() === `two:0.%${other}`), now());

    await press(w, 'C-b w');
    w.proc.write('\x1b[200~needs\nyou\x1b[201~');
    check('pasted text narrows too', await soon(() => over().typed === 'needs you' && over().rows.length === 1), JSON.stringify(over()));
    await press(w, 'Esc ~100');
    await soon(() => !over());
    check('…and never reaches the pane', !/needs you/.test(text(other)), text(other));

    await press(w, 'C-b w Up Up');
    o = await shown((x) => /^2: .*claude working/.test(x?.rows[x.sel]));
    const at = o.rows[o.sel];
    // A window above the chosen one closes by itself.
    run('kill-pane', '-t', `%${w1}`);
    o = await shown((x) => x?.rows.length === 5);
    check('a window closes while the list is open: the choice stays on its line', /^2: .*claude working/.test(at) && o.rows.length === 5 && /^1: .*claude working/.test(o.rows[o.sel]), `${at}\n${o.rows.join('\n')} sel ${o.sel}`);
    await press(w, 'Home Down Down C-x ~100');
    check('Ctrl-x asks before it closes a window', (await w.waitFor(/close window 1:.*\? \(claude is running\) \(y\/n\)/, 4000)), last(w.text()));
    await press(w, 'n ~50');
    check('…n keeps it', over()?.rows.length === 5);
    await press(w, 'C-x y ~250');
    check('…y closes it, and the list stays open', await soon(() => over()?.rows.length === 4 && !json().panes[w2]), JSON.stringify(over()));
    await press(w, 'Esc ~50');

    // Panes, and the mouse.
    await press(w, 'C-b % ~200 C-b w ~50 Right ~50');
    o = await shown((x) => x?.rows.length === 6);
    check('→ shows the panes of a window', o.rows.length === 6 && /0: /.test(o.rows[4]), o.rows.join('\n'));
    await press(w, 'Down Enter ~150');
    check('…and Enter goes to one', await soon(() => !over() && now() === `two:0.%${other}`), now());
    // How long it takes to show, ten times over a few seconds: nothing may hold the server up.
    const listed = () => /windows type to narrow[\s\S]*0: zsh/.test(w.text());
    const took = [];
    for (let i = 0; i < 10; i++) {
      if (i) {
        w.proc.write('\x1b');
        for (let t = Date.now(); listed() && Date.now() - t < 4000; ) await sleep(5);
        await sleep(100);
      }
      const t0 = Date.now();
      w.proc.write('\x02w');
      while (!listed() && Date.now() - t0 < 4000) await sleep(3);
      took.push(Date.now() - t0);
    }
    console.log(`      the list took ${took.join(' ')} ms to show`);
    check('the list shows at once', Math.max(...took) < 1000 && took.sort((a, b) => a - b)[4] < 150, `${took.join(' ')} ms\n${w.text()}`);
    const line = w.text().split('\n').findIndex((l) => /0: zsh/.test(l));
    w.proc.write(`\x1b[<0;20;${line + 1}M\x1b[<0;20;${line + 1}m`);
    check('a click chooses a line', await soon(() => over()?.sel === 1), `line ${line} ${JSON.stringify(over())}\n${w.text()}`);
    w.proc.write(`\x1b[<0;20;${line + 1}M\x1b[<0;20;${line + 1}m`);
    check('a click on the chosen line goes there', await soon(() => !over() && now().startsWith('main:0')), now());

    await press(w, 'C-b f ~50 "tidy the" Enter ~200');
    o = await shown((x) => x?.rows.length === 1);
    check('Ctrl-b f finds a window by the text on its screen', o?.rows.length === 1 && /two/.test(o.rows[0]), JSON.stringify(o));
    await press(w, 'Enter ~150');
    check('…and goes there', await soon(() => now().startsWith('two:0')), now());
    await press(w, 'C-b f ~50 "no such text at all" Enter ~200');
    check('…or says that there is none', (await w.waitFor(/no window has/, 4000)) && !over(), last(w.text()));

    w.proc.resize(44, 9);
    w.term.resize(44, 9);
    await sleep(200);
    await press(w, 'C-b w ~100');
    w.saveHtml(path.join(OUT, 'keys-narrow.html'), 'keeptty: the window list in a tiny window', [new RegExp(os.userInfo().username, 'i')]);
    await press(w, 'Down Down Down Down Up ~100 C-b ? PPage NPage ~100 Esc C-b < Down ~100 Esc C-b > Up ~100 Esc C-b q ~100 C-b : x Esc');
    check('a tiny window can do it all', !w.exited && json().clients === 1);
  }),

  part('help', '', async ({ open, soon, shown, over, check, now, run, json }) => {
    const w = await open();
    await press(w, 'C-b ? ~50');
    const all = await shown((x) => x?.kind === 'text');
    check('Ctrl-b ? lists every key', all?.kind === 'text' && all.lines > 60, JSON.stringify(all));
    check('…under headings', (await w.waitFor(/Agents/, 4000)) && (await w.waitFor(/Windows/, 4000)), w.text());
    w.saveHtml(path.join(OUT, 'keys-help.html'), 'keeptty: Ctrl-b ?, every key');
    await press(w, 'NPage ~50');
    check('…and scrolls', await soon(() => over().top > 10));
    await press(w, 's p l i t ~50');
    check('typing narrows it', (await soon(() => over().typed === 'split' && over().lines < 5)) && (await w.waitFor(/side by side/, 4000)), w.text());
    await press(w, 'Esc ~50');
    check('Esc closes it', await soon(() => !over()));
    await press(w, 'C-b ? ~50');
    await soon(over);
    await press(w, 'q ~50');
    check('q too', await soon(() => !over()));
    await press(w, 'C-b ? ~50');
    await soon(over);
    await press(w, 'C-b c ~200');
    check('Ctrl-b works while it is open', await soon(() => !over() && json().sessions[0].windows.length === 2));
    await press(w, 'C-b M-9 ~50');
    check('an unknown key says so', (await w.waitFor(/unknown key after C-b/, 4000)), last(w.text()));
    await press(w, 'C-b S-Up ~50');
    check('Shift-arrows say why there is nothing to do', (await w.waitFor(/always fits/, 4000)), last(w.text()));
    await press(w, 'C-b i ~50');
    check('Ctrl-b i says where you are', (await w.waitFor(/\[main\] 1:zsh, current pane 0 - \(\d\d:\d\d \d\d-\w+-\d\d\)/, 4000)), last(w.text()));
    await press(w, 'C-b ~ ~50'.replace(' ~ ', ' \u007e '));
    check('Ctrl-b ~ lists what it told you', await soon(() => over()?.title === 'messages, newest first' && over().lines >= 3), JSON.stringify(over()));
    await press(w, 'Esc');
    check('the list goes to nobody else', !/unknown/.test(run('capture', '-t', now().split('.')[1])));
  }),

  part('command line', '', async ({ open, soon, over, check, json, now, text, run }) => {
    const w = await open();
    await press(w, 'C-b : s p l Tab ~50');
    check('Tab completes', (await w.waitFor(/:split-window ▏/, 4000)), last(w.text()));
    await press(w, '- h Enter ~250');
    check('Enter runs it', await soon(() => json().sessions[0].windows[0].panes.length === 2));
    await press(w, 'C-b : Up ~50');
    check('↑ brings back the last one', (await w.waitFor(/:split-window -h▏/, 4000)), last(w.text()));
    await press(w, 'Left Left BSpace ~50 Esc');
    await press(w, 'C-b : s w a Tab ~50');
    check('several match: it lists them', (await w.waitFor(/swap-pane  swap-window|:swap-▏/, 4000)), last(w.text()));
    await press(w, 'Esc C-b : "frobnicate now" Enter ~50');
    check('an unknown command says so', (await w.waitFor(/unknown command: frobnicate/, 4000)), last(w.text()));
    await press(w, 'C-b : "bind-key x kill-pane" Enter ~50');
    check('bind-key points to the settings', (await w.waitFor(/C-b C opens it/, 4000)), last(w.text()));
    await press(w, 'C-b : "set -g status off" Enter ~50');
    check('an option that does nothing says so', (await w.waitFor(/no `status` option/, 4000)), last(w.text()));
    await press(w, 'C-b : "list-panes" Enter ~50');
    check('a longer answer opens a box', await soon(() => over()?.kind === 'text' && over().lines === 2), JSON.stringify(over()));
    await press(w, 'Esc C-b : "inbox" Enter ~50');
    check("the keeptty command's commands work too", (await w.waitFor(/No agent is waiting/, 4000)), last(w.text()));
    await press(w, 'C-b : "kill-server" Enter ~50');
    check('kill-server asks first', (await w.waitFor(/close every session and stop keeptty\?/, 4000)), last(w.text()));
    await press(w, 'n ~50');
    check('…and n keeps everything', json().sessions.length === 1);
    await press(w, 'C-b :');
    w.proc.write('\x1b[200~rename-window a\nb\n\x1b[201~');
    await sleep(100);
    check('a pasted line break is not Enter', (await w.waitFor(/:rename-window a b▏/, 4000)), last(w.text()));
    await press(w, 'Enter ~100');
    check('…it waits for yours', await soon(() => json().sessions[0].windows[0].name === 'a'), JSON.stringify(json().sessions[0].windows[0].name));
    await press(w, 'C-b , C-u Enter ~50');
    check('an empty name goes back to the automatic one', await soon(() => json().sessions[0].windows[0].name === 'zsh'));
    const id = now().split('%')[1];
    check('nothing typed there reached the shell', !/split|frob|rename/.test(text(id)), text(id));
    await press(w, 'C-b $ C-u "a.b:c" Enter ~100');
    check('a session name keeps clear of tmux targets', await soon(() => json().sessions[0].name === 'a_b_c'), json().sessions[0].name);
    await press(w, 'C-b : "new-window -c ~/ ; rename-window here" Enter ~300');
    check('~/ is your home folder', await soon(() => json().sessions[0].windows[1].name === 'here' && json().panes[json().sessions[0].windows[1].active].cwd.replace(/\/$/, '') === HOME));
    check('no key press got lost', run('ls').includes('2 windows'));
  }),

  part('menus', '', async ({ open, soon, shown, over, check, json, until }) => {
    const w = await open();
    await press(w, 'C-b % ~150 C-b c C-b c ~200 C-b 0 C-b < ~50');
    let o = await shown((x) => x?.kind === 'menu');
    check('Ctrl-b < is a menu for the window', o?.kind === 'menu' && o.items.includes('move it to the right') && (await w.waitFor(/rename it/, 4000)), JSON.stringify(o));
    const first = o.sel;
    await press(w, 'Down Up ~50');
    check('arrows move', over().sel === first);
    await press(w, 'X ~50');
    check('closing asks first', (await w.waitFor(/close window 0:zsh\? \(2 panes\) \(y\/n\)/, 4000)), last(w.text()));
    await press(w, 'n C-b > ~50');
    o = await shown((x) => x?.kind === 'menu' && x.items.includes('fill the window'));
    check('Ctrl-b > is a menu for the pane', o?.kind === 'menu' && o.items.includes('fill the window'), JSON.stringify(o));
    w.saveHtml(path.join(OUT, 'keys-menu.html'), 'keeptty: Ctrl-b >, a menu for the pane');
    await w.waitFor(/fill the window/, 4000);
    const y = w.text().split('\n').findIndex((l) => /fill the window/.test(l));
    const x = w.text().split('\n')[y].indexOf('fill');
    w.proc.write(`\x1b[<0;${x + 1};${y + 1}M\x1b[<0;${x + 1};${y + 1}m`);
    check('a click runs a line', await soon(() => json().sessions[0].windows[0].zoomed && !over()));
    await press(w, 'C-b z C-b > ~50');
    await soon(over);
    w.proc.write('\x1b[<0;2;2M\x1b[<0;2;2m');
    check('a click beside it closes it', await soon(() => !over()));

    const id = active(json());
    const pid = json().panes[id].shell_pid;
    w.proc.write('sleep 500\r');
    await until((j) => j.panes[id].fg?.name === 'sleep');
    await press(w, 'C-b > R ~50 y ~300');
    const j = await until((s) => !s.panes[id]?.fg && s.panes[id]?.shell_pid !== pid);
    check('starting a pane again: same place, new shell', j.panes[id] && j.panes[id].shell_pid !== pid && !j.panes[id].fg && j.sessions[0].windows[0].panes.includes(id), JSON.stringify(j.panes[id]?.fg));
    w.proc.write('echo it-works\r');
    check('…that works', await w.waitFor(/^.*it-works[\s\S]*it-works/m, 4000), w.text());
    await press(w, 'C-b q ~50');
    check('Ctrl-b q shows the numbers', await soon(() => over()?.kind === 'numbers'));
    check('…for a second', await soon(() => !over()));
    await press(w, 'C-b q ~50');
    await soon(over);
    w.proc.write('echo passed-on\r');
    check('…and any other key goes to the program', await w.waitFor(/passed-on/, 2000));
  }),

  part('suspend', '', async ({ env, check, json, until, run }) => {
    const zsh = openWindow({ cols: 100, rows: 30, env, cwd: HOME, command: '/bin/zsh', args: ['-i'] });
    try {
      await zsh.waitFor(/\$ /, 5000);
      zsh.proc.write(`'${BIN}' attach -t main\r`);
      check('keeptty runs from a shell', await zsh.waitFor(/\[main\]/, 8000));
      await zsh.waitFor(/\$ /, 5000);
      await press(zsh, '"echo inside-keeptty" Enter ~200 C-b C-z');
      check('Ctrl-b C-z goes back to the shell', (await zsh.waitFor(/suspended/, 15000)) && !/\[main\]/.test(zsh.text()), zsh.text());
      await press(zsh, '"echo back-in-the-shell" Enter');
      check('…which works as usual', await zsh.waitFor(/back-in-the-shell\n.*back-in-the-shell|\nback-in-the-shell/, 3000), zsh.text());
      const id = active(json());
      run('send', '-t', `%${id}`, 'echo while-you-were-out', 'Enter');
      await sleep(300);
      check('nothing is drawn over the shell meanwhile', !/while-you-were-out/.test(zsh.text()), zsh.text());
      zsh.proc.resize(90, 26);
      zsh.term.resize(90, 26);
      await sleep(200);
      zsh.proc.write('fg\r');
      check('fg brings it back, with what happened since', (await zsh.waitFor(/\[main\]/, 15000)) && (await zsh.waitFor(/while-you-were-out/, 5000)), zsh.text());
      const j = await until((s) => s.sessions[0].cols === 90);
      check('…at the size the window has now', j.sessions[0].cols === 90 && j.sessions[0].rows === 25, `${j.sessions[0].cols}x${j.sessions[0].rows}`);
      await press(zsh, '"echo typed-after" Enter');
      check('…and typing works', await zsh.waitFor(/\ntyped-after/, 3000), zsh.text());
      await press(zsh, 'C-b C-z');
      const again = await zsh.waitFor(/suspended[\s\S]*suspended/, 15000); // the first one is still there
      zsh.proc.write('fg\r');
      check('a second time too', again && (await zsh.waitFor(/\[main\]/, 4000)));
      await press(zsh, 'C-b d');
      check('detach still ends it', await zsh.waitFor(/keeptty: detached/, 4000), zsh.text());
      check('the shell gets its terminal back', (zsh.proc.write('stty -a\r'), await zsh.waitFor(/\sicanon\s/, 4000)) && /\sisig\s/.test(zsh.text()), zsh.text());
    } finally {
      zsh.kill();
    }
  }),

  part('two windows', '', async ({ open, soon, shown, check, json, until }) => {
    const w1 = await open();
    const w2 = await open({ args: ['attach', '-t', 'other'] });
    await until((j) => j.clients === 2);
    await press(w1, 'C-b w ~50');
    check('a list opens only where you asked', (await soon(() => json().over.length === 1)) && (await w1.waitFor(/ windows type to narrow/, 4000)) && !/windows/.test(w2.text().split('\n')[0]));
    await press(w1, 'Esc C-b D ~50');
    const o = await shown((x) => x?.what === 'Clients' && x.rows.length === 2);
    check('Ctrl-b D lists the terminals attached', o.what === 'Clients' && o.rows.length === 2 && /\(this one\)/.test(o.rows[0]) && /(ttys?|pts\/)\d+/.test(o.rows[0]), JSON.stringify(o));
    await press(w1, 'Esc C-b ) ~150');
    let j = await until((s) => s.attached.filter((x) => x === 'other').length === 2);
    check('Ctrl-b ) moves only this window', j.attached.filter((s) => s === 'other').length === 2, j.attached.join(' '));
    await press(w1, 'C-b L ~150');
    j = await until((s) => s.attached.includes('main') && s.attached.includes('other'));
    check('Ctrl-b L goes back', j.attached.includes('main') && j.attached.includes('other'), j.attached.join(' '));
    await press(w1, 'C-b D ~50 Down Enter');
    check('Enter in the list detaches the other one', (await w2.waitFor(/detached/, 3000)) && !w1.exited && (await soon(() => json().clients === 1)));
    await press(w1, 'C-b d');
    check('Ctrl-b d detaches this one', (await w1.waitFor(/detached/, 3000)) && (await soon(() => json().clients === 0)) && json().sessions.length === 2);
  }),

  part('settings', '[bind]\nv = "split-window -h"\nC-Up = "new-window"\nx = ""\nN = "new-window -c {home}"\n'.replace('{home}', HOME), async ({ env, open, soon, check, json, over, until }) => {
    const w = await open();
    await press(w, 'C-b v ~200');
    check('[bind] takes tmux commands', await soon(() => json().sessions[0].windows[0].panes.length === 2 && json().sessions[0].windows[0].rects[1][1] > 10));
    await press(w, 'C-b C-Up ~200 C-b N ~200');
    check('…and any key', await soon(() => json().sessions[0].windows.length === 3));
    await press(w, 'C-b x ~50 y ~100');
    check('"" makes a key do nothing', json().sessions[0].windows.length === 3 && !/y\/n/.test(w.text()));
    await press(w, 'C-b ? ~50');
    check('your keys are in the help', (await w.waitFor(/Yours \(config\.toml\)[\s\S]*split-window -h/, 4000)), w.text());
    await press(w, 'Esc C-b t ~100 q ~50');
    check("keeptty's keys: Ctrl-b t is time travel", await soon(() => !over()));
    // The editor: first a mistake, then a good file.
    await press(w, 'C-b C');
    const back = await w.waitFor(/Enter: back to the file/, 5000);
    check('Ctrl-b C opens the settings; a mistake is shown', back && (await w.waitFor(/tmux_kees/, 4000)), w.text());
    w.proc.write('\r');
    const j = await until((s) => s.sessions[0].windows.length === 3);
    check('…fixed, the window closes by itself', j.sessions[0].windows.length === 3 && fs.readFileSync(env.KEEPTTY_CONFIG, 'utf8').includes('tmux_keys = true'), w.text());
    await press(w, 'C-b t ~50');
    check('…and the settings work at once: Ctrl-b t is the clock', await soon(() => over()?.kind === 'clock'), JSON.stringify(over()));
    await press(w, 'Esc C-b / c ~50');
    check('Ctrl-b / says what a key does', (await w.waitFor(/c: new window \(new-window\)/, 4000)), last(w.text()));
    await press(w, 'C-b T ~100');
    check('time travel is still there, on T', await soon(() => Object.values(json().panes).some((p) => p.travel_at)), last(w.text()));
    await press(w, 'q C-b F ~50');
    check('…and search on F', (await w.waitFor(/search all history/, 4000)), last(w.text()));
    await press(w, 'Esc C-b w ~50 / z s h ~50');
    check('in the list, / starts narrowing', await soon(() => over()?.typed === 'zsh'), JSON.stringify(over()));
    await press(w, 'Esc C-b g ~50');
    check('g goes to the waiting agent', (await w.waitFor(/no agent is waiting/, 4000)), last(w.text()));
    w.saveHtml(path.join(OUT, 'keys-settings.html'), 'keeptty with tmux_keys = true');
  }, { EDITOR: path.join(T, 'editor') }),

  part('terminals', '', async ({ open, soon, over, check, json, run, until, text }) => {
    const w = await open();
    const id = active(json());
    // A program that asks for key releases: they must not cancel the prefix or the list.
    run('send', '-t', `%${id}`, `printf '\\033[=3;1u'; cat -v`, 'Enter');
    await until((j) => j.panes[id].fg?.name === 'cat');
    for (const t of ['\x1b[98;5u', '\x1b[98;5:3u', '\x1b[57442;1:3u', 'w', '\x1b[119;1:3u']) {
      w.proc.write(t);
      await sleep(40);
    }
    await soon(over);
    await sleep(100);
    check('letting a key go changes nothing', over()?.kind === 'list' && over().typed === '', JSON.stringify(over()));
    w.proc.write('\x1b[1;1:1A');
    w.proc.write('\x1b[1;1:3A');
    await soon(() => over()?.sel === 0);
    await sleep(80);
    check('…nor in the list', over()?.sel === 0, JSON.stringify(over()));
    await press(w, 'Esc ~100');
    w.proc.write('\x1b[97;1:3u');
    await soon(() => /97;1:3u/.test(text(id)));
    check('the program still gets its own', /97;1:3u/.test(text(id)) && !/119/.test(text(id)), text(id));
    run('send', '-t', `%${id}`, 'C-c');
    await until((j) => !j.panes[id].fg);
    run('send', '-t', `%${id}`, `printf '\\033[=0;1u'; clear`, 'Enter');
    await sleep(200);

    // Copying fills the buffers, so Ctrl-b ] pastes it.
    w.proc.write('echo from-the-mouse\r');
    await w.waitFor(/\nfrom-the-mouse/, 3000);
    const y = w.text().split('\n').findIndex((l) => /^from-the-mouse/.test(l)) + 1;
    w.proc.write(`\x1b[<0;1;${y}M\x1b[<32;8;${y}M\x1b[<32;14;${y}M\x1b[<0;14;${y}m`);
    await until((j) => j.buffers.length === 1);
    await press(w, 'C-b ] ~150');
    check('text copied with the mouse can be pasted with Ctrl-b ]', await soon(() => /\$ from-the-mouse$/m.test(text(id))), text(id));
    await press(w, 'C-u');
    run('send', '-t', `%${id}`, `printf '\\033]52;c;${Buffer.from('from-a-program').toString('base64')}\\007'`, 'Enter');
    await until((j) => j.buffers.length === 2);
    await press(w, 'C-b = ~50');
    check('what a program copied is in the list', await soon(() => /from-a-program/.test(over()?.rows[0]) && /from-the-mouse/.test(over().rows[1])), JSON.stringify(over()));
    await press(w, 'DC ~50');
    check('Del forgets one', await soon(() => over()?.rows.length === 1 && json().buffers.length === 1));
    await press(w, 'Esc');

    // Bells.
    await press(w, 'C-b c ~200');
    run('send', '-t', `%${id}`, `printf '\\a'`, 'Enter');
    check('a window that rings gets a mark', await w.waitFor(/0:zsh!/, 3000), last(w.text()));
    await press(w, 'C-b w ~50');
    check('…in the list too', await soon(() => /0: zsh!/.test(over()?.rows[1])), JSON.stringify(over()));
    await press(w, 'Esc C-b M-n ~100');
    check('…until you go there', await soon(() => !json().sessions[0].windows[0].bell && json().sessions[0].active === 0 && !/0:zsh!/.test(w.text())));
    await press(w, 'C-b M-n ~50');
    check('nothing else rings: it says so', (await w.waitFor(/no other window is waiting/, 4000)), last(w.text()));
  }),
];
// The settings part's "editor": writes a mistake the first time, a good file the second.
fs.writeFileSync(
  path.join(T, 'editor'),
  `#!/bin/sh\nif grep -q tmux_kees "$1"; then sed -i.bak 's/tmux_kees/tmux_keys/' "$1"; else { echo 'tmux_kees = true'; cat "$1"; } > "$1.new" && mv "$1.new" "$1"; fi\n`,
  { mode: 0o755 },
);

const only = process.argv.slice(2);
const t0 = Date.now();
await pool(parts.filter((p) => !only.length || only.includes(p.name)).map((p) => () => p.run()), 5);
const bad = results.filter((r) => !r).length;
console.log(`\n${results.length - bad}/${results.length} passed (${((Date.now() - t0) / 1000).toFixed(0)}s)`);
if (process.env.KEEP) console.log(T);
else fs.rmSync(T, { recursive: true, force: true });
process.exit(bad ? 1 : 0);
