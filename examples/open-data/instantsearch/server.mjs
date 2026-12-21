/**
 * Zero-dependency launcher for the Silt + Algolia InstantSearch Open Data demo.
 *
 * Prepares the selected open dataset (bundled sample, full GeoNames Japan TSV, or
 * full Japan Post UTF-8 CSV), starts `silt serve`, and serves the InstantSearch UI on
 * http://127.0.0.1:4174 (proxying `/1/indexes/*` to `silt serve` and also exposing
 * `/data/index.silt` + `/sdk/wasm/*` for zero-server browser Wasm mode).
 *
 * Usage:
 *   node examples/open-data/instantsearch/server.mjs
 *   node examples/open-data/instantsearch/server.mjs --dataset geonames-jp
 *   node examples/open-data/instantsearch/server.mjs --dataset japan-post
 */

import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
  findSiltCli,
  prepareGeoNamesJapan,
  prepareJapanPost,
  repoRoot,
} from "../prepare.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const args = process.argv.slice(2);
const datasetIdx = args.indexOf("--dataset");
const dataset = datasetIdx >= 0 ? args[datasetIdx + 1] : (process.env.DATASET ?? "sample");
const force = args.includes("--force");

const host = process.env.HOST ?? "127.0.0.1";
const uiPort = Number(process.env.PORT ?? 4174);
const apiPort = Number(process.env.SILT_PORT ?? 7701);

const MIME_TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".wasm": "application/wasm",
  ".silt": "application/octet-stream",
};

function resolveSafe(baseDir, relPath) {
  const normalized = path.normalize(relPath).replace(/^(\.\.(\/|\\|$))+/, "");
  const fullPath = path.resolve(baseDir, normalized);
  if (!fullPath.startsWith(path.resolve(baseDir))) {
    return null;
  }
  return fullPath;
}

async function waitForHealth(url, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`${url}/health`);
      if (res.ok) return;
    } catch {
      // retry until silt serve is listening
    }
    await new Promise((r) => setTimeout(r, 50));
  }
  throw new Error(`Timed out waiting for silt serve at ${url}`);
}

const prepared =
  dataset === "geonames-jp"
    ? await prepareGeoNamesJapan({ download: true, force })
    : dataset === "japan-post"
      ? await prepareJapanPost({ force })
      : await prepareGeoNamesJapan({ download: false, force });

const siltBin = findSiltCli();
const apiOrigin = `http://${host}:${apiPort}`;
const wasmArtifact = path.join(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");
const wasmAvailable = fs.existsSync(wasmArtifact);

const siltProc = spawn(
  siltBin,
  ["serve", prepared.indexPath, "--alias", prepared.alias, "--host", host, "--port", String(apiPort)],
  { stdio: "inherit" },
);

siltProc.on("exit", (code) => {
  if (code !== null && code !== 0) {
    console.error(`silt serve exited with code ${code}`);
    process.exit(code);
  }
});

await waitForHealth(apiOrigin);

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url ?? "/", `http://${host}:${uiPort}`);
  const pathname = decodeURIComponent(url.pathname);

  if (pathname === "/api/meta" && req.method === "GET") {
    res.writeHead(200, { "Content-Type": "application/json; charset=utf-8" });
    res.end(
      JSON.stringify({
        dataset: prepared.dataset,
        alias: prepared.alias,
        title: prepared.title,
        attribution: prepared.attribution,
        wasmAvailable,
        apiOrigin,
      }),
    );
    return;
  }

  // Proxy Algolia InstantSearch endpoints & native Silt API to `silt serve`
  if (pathname.startsWith("/1/indexes/") || pathname.startsWith("/indexes/") || pathname === "/health") {
    try {
      const chunks = [];
      for await (const chunk of req) {
        chunks.push(chunk);
      }
      const body = chunks.length > 0 ? Buffer.concat(chunks) : undefined;
      const upstream = await fetch(`${apiOrigin}${url.pathname}${url.search}`, {
        method: req.method,
        headers: { "Content-Type": req.headers["content-type"] ?? "application/json" },
        body: req.method === "GET" || req.method === "HEAD" ? undefined : body,
      });
      const respBuf = Buffer.from(await upstream.arrayBuffer());
      res.writeHead(upstream.status, {
        "Content-Type": upstream.headers.get("content-type") ?? "application/json; charset=utf-8",
      });
      res.end(respBuf);
    } catch (err) {
      res.writeHead(502, { "Content-Type": "application/json; charset=utf-8" });
      res.end(JSON.stringify({ error: `Proxy to silt serve failed: ${String(err)}` }));
    }
    return;
  }

  // Serve `.silt` snapshot for optional browser Wasm mode
  if (pathname === "/data/index.silt") {
    res.writeHead(200, { "Content-Type": "application/octet-stream" });
    fs.createReadStream(prepared.indexPath).pipe(res);
    return;
  }

  // Serve `@shiroemons/silt-instantsearch` and `@shiroemons/silt-wasm` ES modules
  let filePath = null;
  if (pathname === "/" || pathname === "/index.html") {
    filePath = path.join(__dirname, "index.html");
  } else if (pathname.startsWith("/sdk/instantsearch/")) {
    filePath = resolveSafe(
      path.join(repoRoot, "sdks", "instantsearch"),
      pathname.slice("/sdk/instantsearch/".length),
    );
  } else if (pathname.startsWith("/sdk/wasm/")) {
    filePath = resolveSafe(path.join(repoRoot, "sdks", "wasm"), pathname.slice("/sdk/wasm/".length));
  }

  if (!filePath || !fs.existsSync(filePath) || fs.statSync(filePath).isDirectory()) {
    res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
    res.end("Not found");
    return;
  }

  const ext = path.extname(filePath).toLowerCase();
  res.writeHead(200, { "Content-Type": MIME_TYPES[ext] ?? "application/octet-stream" });
  fs.createReadStream(filePath).pipe(res);
});

server.listen(uiPort, host, () => {
  console.log("");
  console.log(`Silt + Algolia InstantSearch UI : http://${host}:${uiPort}/`);
  console.log(`Direct Silt / Algolia HTTP API  : ${apiOrigin}/1/indexes/*/queries`);
  console.log(`Dataset                         : ${prepared.title}`);
  console.log(`Browser Wasm Toggle             : ${wasmAvailable ? "Enabled" : "Run `just build-wasm` to enable"}`);
  console.log("");
});

function shutdown() {
  server.close();
  siltProc.kill("SIGTERM");
  process.exit(0);
}

process.on("SIGINT", shutdown);
process.on("SIGTERM", shutdown);
