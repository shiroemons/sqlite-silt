/**
 * Zero-dependency static + SQLite fallback server for the Silt WebAssembly browser demo.
 *
 * Defaults to 10,000 synthetic Japanese + English products (`10k`), and scales to `50k` / `100k`
 * via CLI argument or `PRESET` environment variable.
 *
 * Run:
 *   just example-wasm-browser         # 10,000 docs (default, ~1.1 MB .silt + ~5 MB .sqlite)
 *   just example-wasm-browser 50k     # 50,000 docs
 *   just example-wasm-browser 100k    # 100,000 docs
 */

import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";

import { dataDir, dbPath, prepareFixtures, repoRoot } from "../prepare.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const sdkDir = path.join(repoRoot, "sdks", "wasm");
const preset = process.argv[2] ?? process.env.PRESET ?? "10k";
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

function sendJson(res, status, payload) {
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    "Cache-Control": "no-store",
  });
  res.end(JSON.stringify(payload));
}

const meta = prepareFixtures(preset);
const liveDb = new DatabaseSync(dbPath);

const server = http.createServer((req, res) => {
  const url = new URL(req.url ?? "/", `http://${host}:${port}`);
  const pathname = decodeURIComponent(url.pathname);

  // Hydrate top-K item metadata from SQLite (used when offline or for very large datasets).
  if (pathname === "/api/items" && req.method === "GET") {
    const rawIds = url.searchParams.get("ids") ?? "";
    const ids = rawIds
      .split(",")
      .map((s) => Number(s.trim()))
      .filter((n) => Number.isSafeInteger(n))
      .slice(0, 100);
    if (ids.length === 0) {
      return sendJson(res, 200, { items: [] });
    }
    const placeholders = ids.map(() => "?").join(",");
    const rows = liveDb
      .prepare(
        `SELECT id, title, brand_name, description, category_id, brand_id, price_yen, stock
         FROM items WHERE id IN (${placeholders}) AND is_deleted = 0`,
      )
      .all(...ids);
    return sendJson(res, 200, { items: rows });
  }

  // Live stock toggle endpoint for server-hydrated mode.
  if (pathname === "/api/stock" && req.method === "POST") {
    let body = "";
    req.on("data", (chunk) => {
      body += chunk;
      if (body.length > 4096) req.destroy();
    });
    req.on("end", () => {
      try {
        const { id, stock } = JSON.parse(body);
        if (!Number.isSafeInteger(id) || !Number.isSafeInteger(stock) || stock < 0) {
          return sendJson(res, 400, { error: "invalid id or stock" });
        }
        liveDb.prepare("UPDATE items SET stock = ? WHERE id = ?").run(stock, id);
        return sendJson(res, 200, { id, stock });
      } catch (err) {
        return sendJson(res, 400, { error: String(err) });
      }
    });
    return;
  }

  // Baseline SQLite LIKE full-scan timing for side-by-side latency comparison in the UI.
  if (pathname === "/api/like-bench" && req.method === "GET") {
    const q = (url.searchParams.get("q") ?? "").trim();
    if (!q) {
      return sendJson(res, 200, { elapsed_ms: null, matched: 0 });
    }
    const token = q.split(/\s+/)[0] ?? q;
    const likePattern = `%${token}%`;
    const t0 = performance.now();
    const row = liveDb
      .prepare(
        `SELECT COUNT(*) AS cnt FROM items
         WHERE is_deleted = 0 AND (title LIKE ? OR description LIKE ?)`,
      )
      .get(likePattern, likePattern);
    const elapsedMs = performance.now() - t0;
    return sendJson(res, 200, { elapsed_ms: elapsedMs, matched: Number(row?.cnt ?? 0) });
  }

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

process.on("SIGINT", () => {
  liveDb.close();
  process.exit(0);
});

server.listen(port, host, () => {
  console.log(`Silt WebAssembly browser demo (${meta.doc_count.toLocaleString("en-US")} docs, preset=${meta.preset})`);
  console.log(`  URL       : http://${host}:${port}`);
  console.log(`  .silt     : ${(meta.silt_bytes / (1024 * 1024)).toFixed(2)} MB`);
  console.log(`  app.sqlite: ${(meta.sqlite_bytes / (1024 * 1024)).toFixed(2)} MB`);
  console.log(`Press Ctrl+C to stop.`);
});
