/**
 * Zero-dependency static server for the Silt WebAssembly browser demo.
 *
 * Run:
 *   just example-wasm-browser
 * or:
 *   node examples/wasm/browser/server.mjs
 */

import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { dataDir, dbPath, prepareFixtures, repoRoot, siltPath } from "../prepare.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const sdkDir = path.join(repoRoot, "sdks", "wasm");
const port = Number(process.env.PORT ?? 4173);
const host = process.env.HOST ?? "127.0.0.1";

const MIME_TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".wasm": "application/wasm",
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

if (!fs.existsSync(siltPath) || !fs.existsSync(dbPath)) {
  prepareFixtures();
}

const server = http.createServer((req, res) => {
  const url = new URL(req.url ?? "/", `http://${host}:${port}`);
  const pathname = decodeURIComponent(url.pathname);

  let filePath = null;
  if (pathname === "/" || pathname === "/index.html") {
    filePath = path.join(__dirname, "index.html");
  } else if (pathname.startsWith("/silt-wasm/")) {
    filePath = resolveSafe(sdkDir, pathname.slice("/silt-wasm/".length));
  } else if (pathname.startsWith("/data/")) {
    filePath = resolveSafe(dataDir, pathname.slice("/data/".length));
  }

  if (!filePath || !fs.existsSync(filePath) || !fs.statSync(filePath).isFile()) {
    res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
    res.end("Not Found");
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
  console.log(`Silt WebAssembly browser demo running at:`);
  console.log(`  http://${host}:${port}`);
  console.log(`Press Ctrl+C to stop.`);
});
