/**
 * Zero-dependency static preview server for `examples/sqlite-silt-demo/`.
 *
 * Ensures `data/` and `sdk/` assets are prepared, then serves the self-contained browser Wasm
 * playground at http://127.0.0.1:4175. Like Cloudflare, it gives requests for anything else to `worker.mjs`,
 * so the search log appears in the terminal.
 *
 * Usage:
 *   node examples/sqlite-silt-demo/server.mjs
 *   node examples/sqlite-silt-demo/server.mjs --force
 */

import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { demoDir, prepareDemo } from "./prepare.mjs";
import worker from "./worker.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const args = process.argv.slice(2);
const host = process.env.HOST ?? "127.0.0.1";
const port = Number(process.env.PORT ?? 4175);

const MIME_TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".wasm": "application/wasm",
  ".ico": "image/x-icon",
  ".gz": "application/octet-stream",
  ".silt": "application/octet-stream",
  ".sqlite": "application/octet-stream",
};

function resolveSafe(baseDir, relPath) {
  const normalized = path.normalize(relPath).replace(/^(\.\.(\/|\\|$))+/, "");
  const fullPath = path.resolve(baseDir, normalized);
  if (!fullPath.startsWith(path.resolve(baseDir))) {
    return null;
  }
  return fullPath;
}

/**
 * Answers a request with the Worker of the demo.
 * @param {http.IncomingMessage} req
 * @param {http.ServerResponse} res
 * @param {URL} url
 */
async function answerWithWorker(req, res, url) {
  const chunks = [];
  for await (const chunk of req) chunks.push(chunk);
  const hasBody = req.method !== "GET" && req.method !== "HEAD";
  const headers = new Headers();
  for (const name of ["origin", "content-type", "content-length"]) {
    const value = req.headers[name];
    if (typeof value === "string") headers.set(name, value);
  }
  const body = hasBody ? Buffer.concat(chunks) : undefined;
  const response = await worker.fetch(new Request(url, { method: req.method, headers, body }));
  res.writeHead(response.status, { "Content-Type": "application/json" });
  res.end(await response.text());
}

await prepareDemo({
  download: args.includes("--download"),
  force: args.includes("--force"),
});

const server = http.createServer((req, res) => {
  const url = new URL(req.url ?? "/", `http://${host}:${port}`);
  const pathname = decodeURIComponent(url.pathname);
  const rel = pathname === "/" ? "index.html" : pathname.replace(/^\/+/, "");
  const filePath = resolveSafe(__dirname, rel);

  if (!filePath || !fs.existsSync(filePath) || !fs.statSync(filePath).isFile()) {
    answerWithWorker(req, res, url).catch((err) => {
      console.error(err);
      res.destroy();
    });
    return;
  }

  const ext = path.extname(filePath).toLowerCase();
  res.writeHead(200, {
    "Content-Type": MIME_TYPES[ext] ?? "application/octet-stream",
    "Cache-Control": "no-store",
  });
  fs.createReadStream(filePath).pipe(res);
});

server.listen(port, host, () => {
  console.log("");
  console.log(`sqlite-silt Static Wasm Playground : http://${host}:${port}/`);
  console.log(`Static deploy directory            : ${demoDir}`);
  console.log("Press Ctrl+C to stop.");
  console.log("");
});
