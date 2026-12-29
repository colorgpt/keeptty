// A stand-in for the model's API on 127.0.0.1, for tests with a real Claude Code that cost
// nothing: a message that starts with "RUN: <command>" makes it call Bash once with that command, then say
// "All done.". Everything else gets "All done.".
import http from 'node:http';

export function fakeModel() {
  const calls = [];
  let n = 0;
  const texts = (c) => (typeof c === 'string' ? [c] : (c ?? []).filter((b) => b.type === 'text').map((b) => b.text));
  const server = http.createServer((q, r) => {
    let body = '';
    q.on('data', (d) => (body += d));
    q.on('end', () => {
      const json = (o) => (r.writeHead(200, { 'content-type': 'application/json' }), r.end(JSON.stringify(o)));
      if (!q.url.startsWith('/v1/messages') || q.url.includes('count_tokens')) return json({ input_tokens: 10 });
      const j = JSON.parse(body);
      // What came after the model's last words: your message, notes, or a tool's result.
      const from = j.messages.findLastIndex((m) => m.role === 'assistant') + 1;
      const news = j.messages.slice(from);
      const did = news.some((m) => Array.isArray(m.content) && m.content.some((b) => b.type === 'tool_result'));
      const said = news.flatMap((m) => texts(m.content));
      const run = j.tools?.some((t) => t.name === 'Bash') && !did && said.map((t) => /^RUN: (.*)/.exec(t.trim())?.[1]).find(Boolean);
      if (j.tools?.length) calls.push({ said, did, run, body });
      const c = run ? { type: 'tool_use', id: `toolu_${Date.now()}_${++n}`, name: 'Bash', input: { command: run, description: 'as you asked' } } : { type: 'text', text: 'All done.' };
      const stop_reason = run ? 'tool_use' : 'end_turn';
      const msg = { id: `msg_${Date.now()}_${n}`, type: 'message', role: 'assistant', model: j.model, stop_sequence: null, usage: { input_tokens: 1, output_tokens: 1 } };
      if (!j.stream) return json({ ...msg, content: [c], stop_reason });
      r.writeHead(200, { 'content-type': 'text/event-stream' });
      const ev = (type, d) => r.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...d })}\n\n`);
      ev('message_start', { message: { ...msg, content: [], stop_reason: null } });
      ev('content_block_start', { index: 0, content_block: run ? { ...c, input: {} } : { type: 'text', text: '' } });
      ev('content_block_delta', { index: 0, delta: run ? { type: 'input_json_delta', partial_json: JSON.stringify(c.input) } : { type: 'text_delta', text: c.text } });
      ev('content_block_stop', { index: 0 });
      ev('message_delta', { delta: { stop_reason, stop_sequence: null }, usage: { output_tokens: 1 } });
      ev('message_stop', {});
      r.end();
    });
  });
  return new Promise((ok) => server.listen(0, '127.0.0.1', () => ok({ url: `http://127.0.0.1:${server.address().port}`, calls, close: () => server.close() })));
}
