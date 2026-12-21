/**
 * Large-scale comparison benchmark:
 *   SQLite `LIKE '%...%'` full scan
 *     vs Native `libsilt` (plaintext `mmap` & XChaCha20-Poly1305 encrypted)
 *     vs WebAssembly `silt-wasm` (plaintext & XChaCha20-Poly1305 encrypted)
 *
 * Generates a deterministic Japanese + English catalog of the requested size (default: 100k docs)
 * using `silt sample`, then measures open/decrypt time, latency (p50 / p99), and live-stock hybrid
 * JOIN speed across all engines.
 *
 * Run:
 *   just example-scale          # 100,000 docs (default)
 *   just example-scale 50k      # 50,000 docs
 *   just example-scale 500k     # 500,000 docs
 *   just example-scale 1m       # 1,000,000 docs
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";

import { loadSilt } from "../sdks/js/src/index.mjs";
import {
  SiltWasm,
  initSiltWasm,
  registerWithSqliteSync,
} from "../sdks/wasm/src/index.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");
const wasmPath = path.join(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");

function findSiltCli() {
  for (const profile of ["release", "debug"]) {
    const bin = path.join(repoRoot, "target", profile, "silt");
    if (fs.existsSync(bin)) return bin;
  }
  throw new Error("silt CLI not found. Run `cargo build --release -p silt-cli` first.");
}

function fmtBytes(bytes) {
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}

function fmtMs(ms) {
  return `${ms.toFixed(2)} ms`;
}

function measure(fn, warmup = 5, iterations = 40) {
  let lastResult;
  for (let i = 0; i < warmup; i += 1) {
    lastResult = fn();
  }
  const samples = [];
  for (let i = 0; i < iterations; i += 1) {
    const t0 = performance.now();
    lastResult = fn();
    samples.push(performance.now() - t0);
  }
  samples.sort((a, b) => a - b);
  const p50 = samples[Math.floor(samples.length * 0.5)] ?? 0;
  const p99 = samples[Math.min(samples.length - 1, Math.floor(samples.length * 0.99))] ?? 0;
  return { p50, p99, lastResult };
}

async function main() {
  const preset = process.argv[2] ?? process.env.PRESET ?? "100k";
  const siltBin = findSiltCli();
  const hasWasm = fs.existsSync(wasmPath);

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), `silt-scale-${preset}-`));
  try {
    const dbPath = path.join(tmpDir, "app.sqlite");
    const indexPath = path.join(tmpDir, "catalog.silt");
    const encIndexPath = path.join(tmpDir, "catalog.enc.silt");
    const benchKeyHex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const benchKeyBytes = Uint8Array.from(Buffer.from(benchKeyHex, "hex"));

    console.log(`\nGenerating deterministic synthetic dataset: preset=${preset} ...`);
    const genOut = execFileSync(
      siltBin,
      ["sample", "--preset", preset, "--sqlite", dbPath, "--out", indexPath],
      { encoding: "utf8" },
    );
    const meta = JSON.parse(genOut);
    const genEncOut = execFileSync(
      siltBin,
      ["sample", "--preset", preset, "--out", encIndexPath, "--encrypt", "--key-hex", benchKeyHex],
      { encoding: "utf8" },
    );
    const encMeta = JSON.parse(genEncOut);
    console.log(
      `Ready: ${meta.doc_count.toLocaleString("en-US")} docs | ${meta.term_count.toLocaleString("en-US")} unique terms | ` +
        `SQLite=${fmtBytes(meta.sqlite_bytes)} | .silt(plain)=${fmtBytes(meta.silt_bytes)} | ` +
        `.silt(enc)=${fmtBytes(encMeta.silt_bytes)} (+${encMeta.silt_bytes - meta.silt_bytes} B) | build=${meta.elapsed_ms} ms\n`,
    );

    const qFilterFacets = {
      q: "まぐかっぷ 陶器",
      filter: { category_id: [10], price_yen: { gte: 500, lte: 5000 } },
      facets: ["category_id", "brand_id", "color_id"],
      limit: 20,
    };
    const qTypo = { q: "mabcook", limit: 20 };
    const qLiveJoin = { q: "まぐかっぷ", filter: { category_id: [10] }, limit: 100 };

    // 1) Baseline: plain SQLite LIKE full scan (live stock > 0)
    const plainDb = new DatabaseSync(dbPath, { readOnly: true });
    const likeStmt = plainDb.prepare(`
      SELECT id, title, price_yen, stock
      FROM items
      WHERE is_deleted = 0
        AND stock > 0
        AND category_id = 10
        AND (title LIKE '%マグカップ%' OR title LIKE '%まぐかっぷ%' OR description LIKE '%マグカップ%')
      ORDER BY sales_30d DESC
      LIMIT 20
    `);
    const likeFacetStmt = plainDb.prepare(`
      SELECT brand_id, COUNT(*) AS cnt
      FROM items
      WHERE is_deleted = 0
        AND category_id = 10
        AND price_yen BETWEEN 500 AND 5000
        AND (title LIKE '%陶器%' OR description LIKE '%陶器%')
        AND (title LIKE '%マグカップ%' OR title LIKE '%まぐかっぷ%')
      GROUP BY brand_id
      ORDER BY cnt DESC
    `);

    const likeIter = meta.doc_count >= 500_000 ? 5 : 15;
    const likeJoinStats = measure(() => likeStmt.all(), 2, likeIter);
    const likeFacetStats = measure(() => likeFacetStmt.all(), 2, likeIter);
    plainDb.close();

    // 2) Native libsilt (mmap) + node:sqlite
    const nativeDb = new DatabaseSync(dbPath, { allowExtension: true, readOnly: true });
    const nativeSilt = loadSilt(nativeDb);
    const tNativeOpen = performance.now();
    nativeSilt.open("catalog", indexPath);
    const nativeOpenMs = performance.now() - tNativeOpen;

    const nativeJoinSql = `
      SELECT h.rank, i.id, i.title, i.price_yen, i.stock, h.score
      FROM silt_hits(?, ?) AS h
      JOIN items AS i ON i.id = h.doc_id
      WHERE i.stock > ? AND i.is_deleted = 0
      ORDER BY h.rank ASC
      LIMIT 20
    `;
    const nativeFilterStats = measure(() => nativeSilt.search("catalog", qFilterFacets));
    const nativeTypoStats = measure(() => nativeSilt.search("catalog", qTypo));
    const nativeJoinStats = measure(() =>
      nativeSilt.queryJoin("catalog", qLiveJoin, nativeJoinSql, [0]),
    );
    nativeSilt.close("catalog");

    // 2b) Native libsilt (XChaCha20-Poly1305 encrypted, HKDF-SHA256) + node:sqlite
    const tNativeEncOpen = performance.now();
    nativeSilt.openEncrypted("catalog_enc", encIndexPath, benchKeyHex);
    const nativeEncOpenMs = performance.now() - tNativeEncOpen;

    const nativeEncFilterStats = measure(() => nativeSilt.search("catalog_enc", qFilterFacets));
    const nativeEncTypoStats = measure(() => nativeSilt.search("catalog_enc", qTypo));
    const nativeEncJoinStats = measure(() =>
      nativeSilt.queryJoin("catalog_enc", qLiveJoin, nativeJoinSql, [0]),
    );
    nativeSilt.close("catalog_enc");
    nativeDb.close();

    // 3) WebAssembly silt-wasm + node:sqlite (allowExtension: false)
    let wasmReport = null;
    let wasmEncReport = null;
    if (hasWasm && meta.silt_bytes <= 150 * 1024 * 1024) {
      await initSiltWasm(fs.readFileSync(wasmPath));
      const wasmSilt = new SiltWasm();
      const tWasmOpen = performance.now();
      wasmSilt.openBytes("catalog", fs.readFileSync(indexPath));
      const wasmOpenMs = performance.now() - tWasmOpen;

      const wasmDb = new DatabaseSync(dbPath, { readOnly: true });
      const wasmAdapter = registerWithSqliteSync(wasmDb, wasmSilt);
      const wasmJoinSql = `
        SELECT h.rank, i.id, i.title, i.price_yen, i.stock, h.score
        FROM silt_hits AS h
        JOIN items AS i ON i.id = h.doc_id
        WHERE i.stock > ? AND i.is_deleted = 0
        ORDER BY h.rank ASC
        LIMIT 20
      `;
      const wasmFilterStats = measure(() => wasmAdapter.search("catalog", qFilterFacets));
      const wasmTypoStats = measure(() => wasmAdapter.search("catalog", qTypo));
      const wasmJoinStats = measure(() =>
        wasmAdapter.queryJoin("catalog", qLiveJoin, wasmJoinSql, [0]),
      );

      wasmReport = {
        openMs: wasmOpenMs,
        filterStats: wasmFilterStats,
        typoStats: wasmTypoStats,
        joinStats: wasmJoinStats,
      };
      wasmSilt.close("catalog");

      const tWasmEncOpen = performance.now();
      wasmSilt.openBytesWithKey("catalog_enc", fs.readFileSync(encIndexPath), benchKeyBytes);
      const wasmEncOpenMs = performance.now() - tWasmEncOpen;
      const wasmEncFilterStats = measure(() => wasmAdapter.search("catalog_enc", qFilterFacets));
      const wasmEncTypoStats = measure(() => wasmAdapter.search("catalog_enc", qTypo));
      const wasmEncJoinStats = measure(() =>
        wasmAdapter.queryJoin("catalog_enc", qLiveJoin, wasmJoinSql, [0]),
      );
      wasmEncReport = {
        openMs: wasmEncOpenMs,
        filterStats: wasmEncFilterStats,
        typoStats: wasmEncTypoStats,
        joinStats: wasmEncJoinStats,
      };
      wasmSilt.close("catalog_enc");
      wasmSilt.free();
      wasmDb.close();
    }

    // Print summary table
    const rows = [
      {
        Engine: "SQLite LIKE (full scan)",
        Open: "-",
        "Filter+Facets p50": fmtMs(likeFacetStats.p50),
        "Filter+Facets p99": fmtMs(likeFacetStats.p99),
        "Typo (mabcook) p50": "N/A",
        "Live-Stock JOIN p50": fmtMs(likeJoinStats.p50),
        "Live-Stock JOIN p99": fmtMs(likeJoinStats.p99),
        Speedup: "1.0x",
      },
      {
        Engine: "Native libsilt (mmap)",
        Open: fmtMs(nativeOpenMs),
        "Filter+Facets p50": fmtMs(nativeFilterStats.p50),
        "Filter+Facets p99": fmtMs(nativeFilterStats.p99),
        "Typo (mabcook) p50": fmtMs(nativeTypoStats.p50),
        "Live-Stock JOIN p50": fmtMs(nativeJoinStats.p50),
        "Live-Stock JOIN p99": fmtMs(nativeJoinStats.p99),
        Speedup: `${(likeJoinStats.p50 / Math.max(0.01, nativeJoinStats.p50)).toFixed(1)}x`,
      },
      {
        Engine: "Native libsilt (XChaCha20 enc)",
        Open: fmtMs(nativeEncOpenMs),
        "Filter+Facets p50": fmtMs(nativeEncFilterStats.p50),
        "Filter+Facets p99": fmtMs(nativeEncFilterStats.p99),
        "Typo (mabcook) p50": fmtMs(nativeEncTypoStats.p50),
        "Live-Stock JOIN p50": fmtMs(nativeEncJoinStats.p50),
        "Live-Stock JOIN p99": fmtMs(nativeEncJoinStats.p99),
        Speedup: `${(likeJoinStats.p50 / Math.max(0.01, nativeEncJoinStats.p50)).toFixed(1)}x`,
      },
    ];

    if (wasmReport) {
      rows.push({
        Engine: "WebAssembly silt-wasm (plain)",
        Open: fmtMs(wasmReport.openMs),
        "Filter+Facets p50": fmtMs(wasmReport.filterStats.p50),
        "Filter+Facets p99": fmtMs(wasmReport.filterStats.p99),
        "Typo (mabcook) p50": fmtMs(wasmReport.typoStats.p50),
        "Live-Stock JOIN p50": fmtMs(wasmReport.joinStats.p50),
        "Live-Stock JOIN p99": fmtMs(wasmReport.joinStats.p99),
        Speedup: `${(likeJoinStats.p50 / Math.max(0.01, wasmReport.joinStats.p50)).toFixed(1)}x`,
      });
      if (wasmEncReport) {
        rows.push({
          Engine: "WebAssembly silt-wasm (enc)",
          Open: fmtMs(wasmEncReport.openMs),
          "Filter+Facets p50": fmtMs(wasmEncReport.filterStats.p50),
          "Filter+Facets p99": fmtMs(wasmEncReport.filterStats.p99),
          "Typo (mabcook) p50": fmtMs(wasmEncReport.typoStats.p50),
          "Live-Stock JOIN p50": fmtMs(wasmEncReport.joinStats.p50),
          "Live-Stock JOIN p99": fmtMs(wasmEncReport.joinStats.p99),
          Speedup: `${(likeJoinStats.p50 / Math.max(0.01, wasmEncReport.joinStats.p50)).toFixed(1)}x`,
        });
      }
    } else if (!hasWasm) {
      console.log("(Skipped Wasm comparison: run `just build-wasm` to include silt-wasm.)");
    }

    console.table(rows);
    console.log(
      `Sample top-3 live-stock JOIN hits (${meta.doc_count.toLocaleString("en-US")} docs):`,
    );
    for (const r of nativeJoinStats.lastResult.slice(0, 3)) {
      console.log(
        `  #${r.rank} [id=${r.id}] ${r.title} | ¥${r.price_yen} | stock=${r.stock} | score=${Number(r.score).toFixed(4)}`,
      );
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
