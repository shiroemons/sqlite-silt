/**
 * Runnable Node.js + SQLite (`node:sqlite`, zero native extension loading) + `silt-wasm` demo.
 *
 * Run:
 *   just example-wasm-node
 * or:
 *   node examples/wasm/node-sqlite-demo.mjs
 */

import fs from "node:fs";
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
  if (!fs.existsSync(siltPath) || !fs.existsSync(dbPath)) {
    prepareFixtures();
  }

  // 1) Initialize silt-wasm from the compiled .wasm binary
  await initSiltWasm(fs.readFileSync(wasmPath));
  const silt = new SiltWasm();

  try {
    const opened = silt.openBytes("catalog", fs.readFileSync(siltPath));
    console.log(
      `Loaded silt-wasm v${extensionVersion()} | alias="${opened.alias}" | docs=${opened.doc_count} | terms=${opened.term_count}`,
    );

    // 2) Open live SQLite database WITHOUT native allowExtension
    const db = new DatabaseSync(dbPath);
    try {
      const adapter = registerWithSqliteSync(db, silt);

      // Demo A: Japanese kana folding + facet counts (pure Wasm)
      printHeader('1. Japanese Kana Folding + Facets: q="まぐかっぷ"');
      const resA = adapter.search("catalog", {
        q: "まぐかっぷ",
        facets: ["category_id", "brand_id"],
        limit: 10,
      });
      console.log(`Total hits: ${resA.total_hits}`);
      for (const hit of resA.hits) {
        console.log(`  doc_id=${hit.external_id}  score=${hit.score.toFixed(4)}`);
      }
      const catSummary = (resA.facets.category_id ?? [])
        .map((b) => `${CATEGORIES[b.value] ?? b.value}(${b.count})`)
        .join(", ");
      console.log(`Category facets: ${catSummary}`);

      // Demo B: Typo tolerance & exact model number search
      printHeader('2. Typo Tolerance ("mabcook") & Model Number ("WH-1000XM5")');
      for (const q of ["mabcook", "WH-1000XM5"]) {
        const res = adapter.search("catalog", { q, limit: 5, explain: true });
        console.log(`Query "${q}" -> ${res.total_hits} hit(s):`);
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
        LIMIT 10
      `;
      const inStock = adapter.queryJoin("catalog", { q: "まぐかっぷ", limit: 20 }, joinSql, [0]);
      console.log("(Item 101 has stock=0 in SQLite, so it is excluded live without rebuilding .silt)");
      for (const row of inStock) {
        console.log(
          `  #${row.rank} [id=${row.id}] ${row.title} (${row.brand_name}) ¥${row.price_yen} | stock=${row.stock} | score=${Number(row.score).toFixed(4)}`,
        );
      }

      // Demo D: Merchandising (pin + boost) + real-time SQLite stock mutation
      printHeader("4. Live SQLite UPDATE + Pinning (pin id=104, mark id=102 out-of-stock in SQLite)");
      db.exec("BEGIN");
      try {
        db.prepare("UPDATE items SET stock = 0 WHERE id = ?").run(102);
        const afterUpdate = adapter.queryJoin(
          "catalog",
          { q: "まぐかっぷ", pin: [104], boost: { sales_30d: 0.2 }, limit: 20 },
          joinSql,
          [0],
        );
        for (const row of afterUpdate) {
          console.log(
            `  #${row.rank} [id=${row.id}] ${row.title} | stock=${row.stock} | pinned=${Boolean(row.pinned)}`,
          );
        }
      } finally {
        // Roll back so the sample DB file stays clean for repeated runs
        db.exec("ROLLBACK");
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
