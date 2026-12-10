// Runs the board locally: the Worker's own request handler behind node:http, with node:sqlite in
// place of D1 and the fonts read from ../src/fonts. Listens on 127.0.0.1 only.
//
//   node dev/server.js [--port 7764] [--db board.sqlite] [--seed full|one|empty]
//
// --db defaults to an in-memory database. --seed fills it with invented entries (dev/seed.js).
// ADMIN_TOKEN and RATE_SALT are read from the environment, as the Worker reads its secrets.

import http from 'node:http';
import { Readable } from 'node:stream';
import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { createApp } from '../src/app.js';
import { openDb } from './d1.js';
import { seed } from './seed.js';

const FONT_DIR = fileURLToPath(new URL('../../src/fonts/', import.meta.url));

// Stands in for the Workers static-assets binding over ../src/fonts.
export const fontAssets = {
  async fetch(request) {
    const name = new URL(request.url).pathname.slice(1);
    if (!/^[A-Za-z0-9._-]+$/.test(name)) return new Response('Not found', { status: 404 });
    try { return new Response(await readFile(FONT_DIR + name)); } catch { return new Response('Not found', { status: 404 }); }
  },
};

function arg(name, fallback) {
  const i = process.argv.indexOf(`--${name}`);
  return i > 0 && process.argv[i + 1] ? process.argv[i + 1] : fallback;
}

// A page that shows the board in a frame of a given width, for screenshots narrower than the
// browser window allows (headless Chrome will not go below 500 px). Development only.
function framePage(url) {
  const w = Math.max(320, Math.min(1600, Number(url.searchParams.get('w')) || 390));
  const h = Math.max(400, Math.min(20000, Number(url.searchParams.get('h')) || 3000));
  const top = Math.max(0, Number(url.searchParams.get('top')) || 0);
  const src = (url.searchParams.get('src') || '/').replace(/[^A-Za-z0-9/_?=&.#-]/g, '');
  return `<!DOCTYPE html><html><head><meta charset="utf-8"><title>${w}px</title>
<style>html,body{margin:0;background:#888;overflow:hidden}iframe{border:0;display:block;margin:-${top}px auto 0}</style></head>
<body><iframe src="${src}" width="${w}" height="${h + top}"></iframe></body></html>`;
}

export function startServer({ port = 7764, db = openDb(), env: extra = {} } = {}) {
  const app = createApp();
  const env = { DB: db, ASSETS: fontAssets, ADMIN_TOKEN: process.env.ADMIN_TOKEN, RATE_SALT: process.env.RATE_SALT, ...extra };
  const server = http.createServer(async (req, res) => {
    try {
      const host = /^[A-Za-z0-9.:[\]-]+$/.test(req.headers.host || '') ? req.headers.host : `127.0.0.1:${port}`;
      const url = new URL(req.url, `http://${host}`);
      if (url.pathname === '/__dev/frame') { res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }); res.end(framePage(url)); return; }
      const headers = new Headers();
      for (const [k, v] of Object.entries(req.headers)) {
        if (Array.isArray(v)) v.forEach(x => headers.append(k, x)); else if (v !== undefined) headers.set(k, v);
      }
      // As on Cloudflare, the client's address comes from the connection, never from the request.
      headers.set('cf-connecting-ip', req.socket.remoteAddress || 'unknown');
      const hasBody = req.method !== 'GET' && req.method !== 'HEAD';
      const request = new Request(url, { method: req.method, headers, body: hasBody ? Readable.toWeb(req) : undefined, duplex: 'half' });
      const response = await app.fetch(request, env, { waitUntil() {} });
      res.writeHead(response.status, Object.fromEntries(response.headers));
      if (response.body) for await (const chunk of response.body) res.write(chunk);
      res.end();
    } catch (e) {
      res.writeHead(500, { 'Content-Type': 'text/plain' });
      res.end('dev server error: ' + (e && e.message));
    }
  });
  return new Promise(resolve => server.listen(port, '127.0.0.1', () => resolve(server)));
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const port = Number(arg('port', process.env.PORT || 7764));
  const db = openDb(arg('db', ':memory:'));
  const kind = arg('seed', null);
  if (kind) {
    const n = await seed(db, kind);
    console.log(`seeded ${kind}: ${n} handles`);
  }
  await startServer({ port, db });
  console.log(`drawdown record board on http://127.0.0.1:${port}/`);
}
