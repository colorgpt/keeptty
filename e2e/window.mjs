// A scripted "app window" for the demo: runs `keeptty attach` inside a PTY and keeps what a
// terminal would show in a headless xterm, so we can check the screen and save a picture.
import { createRequire } from 'node:module';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const { Terminal } = require('@xterm/headless');
const pty = require('node-pty');
const HERE = path.dirname(fileURLToPath(import.meta.url));

export function openWindow({
  cols = 160,
  rows = 46,
  env,
  cwd = process.cwd(),
  // Which program to run; the tests pass the keeptty binary.
  command = process.execPath,
  args = ['attach'],
  // Lines the headless terminal keeps above the screen (its "native" scrollback).
  scrollback = 0,
}) {
  const term = new Terminal({ cols, rows, scrollback, allowProposedApi: true });
  const proc = pty.spawn(command, args, {
    name: 'xterm-256color',
    cols,
    rows,
    cwd,
    env,
  });
  let lastData = Date.now();
  let exited = false;
  proc.onData((d) => {
    term.write(d);
    lastData = Date.now();
  });
  proc.onExit(() => (exited = true));
  return {
    term,
    proc,
    get exited() {
      return exited;
    },
    // Every line, scrollback included.
    allText() {
      const b = term.buffer.active;
      const out = [];
      for (let y = 0; y < b.length; y++) out.push(b.getLine(y)?.translateToString(true) ?? '');
      return out.join('\n');
    },
    text() {
      const b = term.buffer.active;
      const out = [];
      for (let y = 0; y < rows; y++) out.push(b.getLine(b.viewportY + y)?.translateToString(true) ?? '');
      return out.join('\n');
    },
    async settle(quietMs = 800, maxMs = 15000) {
      const t0 = Date.now();
      while (Date.now() - t0 < maxMs) {
        await new Promise((r) => setTimeout(r, 100));
        if (Date.now() - lastData > quietMs) return;
      }
    },
    async waitFor(re, maxMs = 20000) {
      const t0 = Date.now();
      while (Date.now() - t0 < maxMs) {
        if (re.test(this.text())) return true;
        await new Promise((r) => setTimeout(r, 150));
      }
      return false;
    },
    kill(sig = 'SIGKILL') {
      try {
        process.kill(proc.pid, sig);
      } catch {}
    },
    saveHtml(file, caption, redact = []) {
      fs.mkdirSync(path.dirname(file), { recursive: true });
      fs.writeFileSync(file, toHtml(term, caption, redact));
    },
  };
}

// ---- headless screen -> HTML picture

const BASE16 = [
  '#1e1e1e', '#e05561', '#8cc265', '#d18f52', '#4aa5f0', '#c162de', '#42b3c2', '#d7dae0',
  '#5c6370', '#ff616e', '#a5e075', '#f0a45d', '#4dc4ff', '#de73ff', '#4cd1e0', '#ffffff',
];
function palette(n) {
  if (n < 16) return BASE16[n];
  if (n < 232) {
    const i = n - 16;
    const v = (x) => (x === 0 ? 0 : 55 + x * 40);
    return `rgb(${v(Math.floor(i / 36))},${v(Math.floor(i / 6) % 6)},${v(i % 6)})`;
  }
  const g = 8 + (n - 232) * 10;
  return `rgb(${g},${g},${g})`;
}
const rgb = (v) => `rgb(${(v >> 16) & 255},${(v >> 8) & 255},${v & 255})`;
const esc = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

function style(c) {
  let fg = c.isFgRGB() ? rgb(c.getFgColor()) : c.isFgPalette() ? palette(c.getFgColor()) : '#d7dae0';
  let bg = c.isBgRGB() ? rgb(c.getBgColor()) : c.isBgPalette() ? palette(c.getBgColor()) : null;
  if (c.isInverse()) [fg, bg] = [bg || '#1e1e1e', fg];
  let s = `color:${fg};`;
  if (bg) s += `background:${bg};`;
  if (c.isBold()) s += 'font-weight:700;';
  if (c.isItalic()) s += 'font-style:italic;';
  if (c.isDim()) s += 'opacity:.6;';
  if (c.isUnderline()) s += 'text-decoration:underline;';
  return s;
}

// Cells whose text matches one of the redact patterns (e.g. an email) are drawn as blocks.
function maskedCells(line, cell, cols, redact) {
  const masked = new Set();
  if (!line || !redact.length) return masked;
  let text = '';
  const owner = [];
  for (let x = 0; x < cols; x++) {
    const c = line.getCell(x, cell);
    if (!c || c.getWidth() === 0) continue;
    const ch = c.getChars() || ' ';
    for (let i = 0; i < ch.length; i++) owner.push(x);
    text += ch;
  }
  for (const re of redact)
    for (const m of text.matchAll(new RegExp(re.source, re.flags.includes('g') ? re.flags : re.flags + 'g')))
      for (let i = m.index; i < m.index + m[0].length; i++) masked.add(owner[i]);
  return masked;
}

function toHtml(term, caption, redact = []) {
  const b = term.buffer.active;
  const cell = b.getNullCell();
  let html = '';
  for (let y = 0; y < term.rows; y++) {
    const line = b.getLine(b.viewportY + y);
    const masked = maskedCells(line, cell, term.cols, redact);
    let cur = null;
    let run = '';
    const flush = () => {
      if (run) html += `<span style="${cur}">${esc(run)}</span>`;
      run = '';
    };
    for (let x = 0; x < term.cols; x++) {
      const c = line?.getCell(x, cell);
      if (!c) continue;
      if (c.getWidth() === 0) continue;
      const st = style(c);
      if (st !== cur) {
        flush();
        cur = st;
      }
      run += masked.has(x) ? '\u2592'.repeat(c.getWidth()) : c.getChars() || ' ';
    }
    flush();
    html += '\n';
  }
  return `<!DOCTYPE html><html><head><meta charset="utf-8"><title>${esc(caption)}</title>
<style>body{margin:0;background:#111;color:#ccc;font:14px -apple-system,system-ui,sans-serif;padding:16px}
.cap{margin:0 0 8px}.win{display:inline-block;background:#1e1e1e;border-radius:8px;padding:10px 12px;box-shadow:0 4px 24px #000a}
pre{margin:0;font:12px/1.25 "SF Mono",Menlo,monospace;white-space:pre}</style></head>
<body><p class="cap">${esc(caption)}</p><div class="win"><pre>${html}</pre></div></body></html>`;
}
