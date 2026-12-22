// A local fake API for Keyless tests and the demo. It answers for any host name keeptty's
// relay sends it (api.fake-openai.test, api.other.test, evil.fake.test), records what
// arrived (so a test can see which key reached which host), and echoes it back (so a
// test can see that a real key in a reply gets masked). FAKE keys only.
import fs from 'node:fs';
import https from 'node:https';
import path from 'node:path';

export function startFakeApi({ certDir, logFile }) {
  const reqs = [];
  const srv = https.createServer(
    { cert: fs.readFileSync(path.join(certDir, 'server.pem')), key: fs.readFileSync(path.join(certDir, 'server-key.pem')) },
    (req, res) => {
      const u = new URL(req.url, 'https://fake');
      const got = {
        host: (req.headers.host || '').replace(/:\d+$/, ''),
        method: req.method,
        path: u.pathname,
        authorization: req.headers.authorization || null,
        x_api_key: req.headers['x-api-key'] || null,
        query_key: u.searchParams.get('key'),
        accept_encoding: req.headers['accept-encoding'] || null,
      };
      let body = '';
      req.on('data', (d) => (body += d));
      req.on('end', () => {
        got.body = body;
        reqs.push(got);
        if (logFile) fs.appendFileSync(logFile, JSON.stringify(got) + '\n');
        const sent = got.authorization || got.x_api_key || got.query_key || '';
        if (u.pathname === '/v1/echo') {
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ host: got.host, you_sent: sent }) + '\n');
        } else if (u.pathname === '/v1/stream') {
          // A streamed reply (like a model's tokens) that splits the key across writes.
          res.writeHead(200, { 'content-type': 'text/event-stream' });
          const s = `data: {"you_sent":"${sent}"}\n\n`;
          const a = Math.floor(s.length / 3);
          res.write(s.slice(0, a));
          setTimeout(() => {
            res.write(s.slice(a, 2 * a));
            setTimeout(() => res.end(s.slice(2 * a)), 60);
          }, 60);
        } else if (u.pathname === '/v1/header-leak') {
          res.writeHead(200, { 'x-debug-auth': sent, 'content-type': 'text/plain' });
          res.end('ok\n');
        } else {
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end('{"ok":true}\n');
        }
      });
    },
  );
  return new Promise((resolve) =>
    srv.listen(0, '127.0.0.1', () => resolve({ port: srv.address().port, reqs, close: () => srv.close() })),
  );
}
