/**
 * Runnable Node.js + SQLite (`node:sqlite`, zero native extension loading) + `silt-wasm` demo
 * over a large synthetic Japanese + English catalog (default: 50,000 docs).
 *
 * Run:
 *   just example-wasm-node           # 50,000 docs (default)
 *   just example-wasm-node 100k      # 100,000 docs
 * or:
 *   node examples/wasm/node-sqlite-demo.mjs 100k
 */

import fs from "node:fs";
import { performance } from "node:perf_hooks";
import { DatabaseSync } from "node:sqlite";

import {
  SiltWasm,
  extensionVersion,
  initSiltWasm,
  registerWithSqliteSync,
} from "../../sdks/wasm/src/index.mjs";
import {
  CATEGORIES,
  dbPath,
  prepareFixtures,
  siltPath,
  wasmPath,
} from "./prepare.mjs";

function printHeader(title) {
  console.log(`\n=== ${title} ===`);
}

async function main() {
  const preset = process.argv[2] ?? process.env.PRESET ?? "50k";
  const meta = prepareFixtures(preset);

  // 1) Initialize silt-wasm from the compiled .wasm binary
  await initSiltWasm(fs.readFileSync(wasmPath));
  const silt = new SiltWasm();

  try {
    const tOpen = performance.now();
    const opened = silt.openBytes("catalog", fs.readFileSync(siltPath));
    const openMs = performance.now() - tOpen;

    console.log(
      `Loaded silt-wasm v${extensionVersion()} | preset=${meta.preset} | ` +
        `docs=${opened.doc_count.toLocaleString("en-US")} | terms=${opened.term_count.toLocaleString("en-US")} | ` +
        `.silt=${(meta.silt_bytes / (1024 * 1024)).toFixed(2)} MB | open=${openMs.toFixed(2)} ms`,
    );

    // 2) Open live SQLite database WITHOUT native allowExtension
    const db = new DatabaseSync(dbPath);
    try {
      const adapter = registerWithSqliteSync(db, silt);

      // Demo A: Japanese kana folding + 3 Roaring Bitmap facets + price range
      printHeader('1. Japanese Kana Folding + Filter + 3 Facets: q="まぐかっぷ 陶器"');
      const tA = performance.now();
      const resA = adapter.search("catalog", {
        q: "まぐかっぷ 陶器",
        filter: { category_id: [10], price_yen: { gte: 500, lte: 5000 } },
        facets: ["category_id", "brand_id", "color_id"],
        limit: 10,
      });
      const msA = performance.now() - tA;
      console.log(`Total hits: ${resA.total_hits.toLocaleString("en-US")} (${msA.toFixed(2)} ms)`);
      for (const hit of resA.hits.slice(0, 5)) {
        console.log(`  doc_id=${hit.external_id}  score=${hit.score.toFixed(4)}`);
      }
      const catSummary = (resA.facets.category_id ?? [])
        .map((b) => `${CATEGORIES[b.value] ?? b.value}(${b.count})`)
        .join(", ");
      console.log(`Category facets: ${catSummary}`);

      // Demo B: Typo tolerance & exact model number search
      printHeader('2. Typo Tolerance ("mabcook") & Model Number ("WH-1000XM5")');
      for (const q of ["mabcook", "WH-1000XM5"]) {
        const tB = performance.now();
        const res = adapter.search("catalog", { q, limit: 3, explain: true });
        const msB = performance.now() - tB;
        console.log(`Query "${q}" -> ${res.total_hits.toLocaleString("en-US")} hit(s) (${msB.toFixed(2)} ms):`);
        for (const hit of res.hits) {
          const matched = (hit.explain?.terms ?? [])
            .map((t) => `${t.matched_term}[${t.match_kind}]`)
            .join(", ");
          console.log(
            `  doc_id=${hit.external_id}  score=${hit.score.toFixed(4)}  matched={${matched}}`,
          );
        }
      }

      // Demo C: Hybrid Live-Stock JOIN (SQLite `items` table x `silt_hits` CTE)
      printHeader('3. SQLite Hybrid Live-Stock JOIN (stock > 0): q="まぐかっぷ"');
      const joinSql = `
        SELECT h.rank, i.id, i.title, i.brand_name, i.price_yen, i.stock, h.score, h.pinned
        FROM silt_hits AS h
        JOIN items AS i ON i.id = h.doc_id
        WHERE i.stock > ? AND i.is_deleted = 0
        ORDER BY h.rank ASC
        LIMIT 5
      `;
      const tC = performance.now();
      const inStock = adapter.queryJoin(
        "catalog",
        { q: "まぐかっぷ", filter: { category_id: [10] }, limit: 100 },
        joinSql,
        [0],
      );
      const msC = performance.now() - tC;
      console.log(`Top 5 in-stock items (${msC.toFixed(2)} ms via Wasm + SQLite json_each JOIN):`);
      for (const row of inStock) {
        console.log(
          `  #${row.rank} [id=${row.id}] ${row.title} (${row.brand_name}) ¥${row.price_yen} | stock=${row.stock} | score=${Number(row.score).toFixed(4)}`,
        );
      }

      // Demo D: Real-time SQLite UPDATE immediately reflected without rebuilding .silt
      if (inStock.length > 0) {
        const topId = Number(inStock[0].id);
        printHeader(`4. Live SQLite UPDATE (mark top hit id=${topId} out-of-stock)`);
        db.exec("BEGIN");
        try {
          db.prepare("UPDATE items SET stock = 0 WHERE id = ?").run(topId);
          const afterUpdate = adapter.queryJoin(
            "catalog",
            { q: "まぐかっぷ", filter: { category_id: [10] }, limit: 100 },
            joinSql,
            [0],
          );
          console.log(`New #1 in-stock item (id=${topId} excluded immediately):`);
          for (const row of afterUpdate.slice(0, 3)) {
            console.log(
              `  #${row.rank} [id=${row.id}] ${row.title} | stock=${row.stock} | score=${Number(row.score).toFixed(4)}`,
            );
          }
        } finally {
          db.exec("ROLLBACK");
        }
      }
    } finally {
      db.close();
    }
  } finally {
    silt.free();
  }
}

main().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
