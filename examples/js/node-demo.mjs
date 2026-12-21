/**
 * Runnable Node.js + native Silt SQLite extension (`libsilt.{dylib,so}`) example.
 *
 * Uses Node.js 22/24/26 built-in `node:sqlite` (`DatabaseSync` with `{ allowExtension: true }`)
 * and `@shiroemons/silt` (`sdks/js`). Zero `npm install` required.
 *
 * Run:
 *   just example-node
 * or:
 *   node examples/js/node-demo.mjs
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";

import { loadSilt } from "../../sdks/js/src/index.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..", "..");

function findSiltCli() {
  for (const profile of ["release", "debug"]) {
    const bin = path.join(repoRoot, "target", profile, "silt");
    if (fs.existsSync(bin)) return bin;
  }
  throw new Error("silt CLI not found. Run `cargo build -p silt-cli -p silt-sqlite` first.");
}

function loadSampleItems() {
  const raw = fs.readFileSync(path.join(repoRoot, "examples", "data", "catalog.jsonl"), "utf8");
  return raw
    .split("\n")
    .filter((line) => line.trim().length > 0)
    .map((line) => JSON.parse(line));
}

function main() {
  const siltBin = findSiltCli();
  const items = loadSampleItems();
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-node-example-"));

  try {
    const dbPath = path.join(tmpDir, "app.sqlite");
    const indexV1 = path.join(tmpDir, "catalog_v1.silt");
    const indexV2 = path.join(tmpDir, "catalog_v2.silt");
    const schemaPath = path.join(repoRoot, "docker", "examples", "schema.toml");

    const db = new DatabaseSync(dbPath, { allowExtension: true });
    db.exec(`
      CREATE TABLE items (
        id INTEGER PRIMARY KEY,
        title TEXT NOT NULL,
        brand_name TEXT NOT NULL,
        description TEXT NOT NULL,
        category_id INTEGER NOT NULL,
        brand_id INTEGER NOT NULL,
        price_yen INTEGER NOT NULL,
        sales_30d REAL NOT NULL,
        stock INTEGER NOT NULL,
        is_deleted INTEGER NOT NULL DEFAULT 0
      );
    `);

    const insert = db.prepare(`
      INSERT INTO items (
        id, title, brand_name, description,
        category_id, brand_id, price_yen, sales_30d, stock, is_deleted
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    `);
    for (const item of items) {
      insert.run(
        item.id,
        item.title,
        item.brand_name,
        item.description,
        item.category_id,
        item.brand_id,
        item.price_yen,
        item.sales_30d,
        item.stock,
        item.is_deleted,
      );
    }

    execFileSync(siltBin, ["build", "--no-encrypt", "--config", schemaPath, "--source", dbPath, "--out", indexV1]);

    const silt = loadSilt(db);
    const opened = silt.open("catalog", indexV1);
    console.log(
      `Opened native libsilt v${opened.extension_version} via mmap | docs=${opened.doc_count} | terms=${opened.term_count}`,
    );

    console.log('\n=== 1. Japanese kana folding + facets: q="まぐかっぷ" ===');
    const searchRes = silt.search("catalog", {
      q: "まぐかっぷ",
      facets: ["category_id", "brand_id"],
      limit: 10,
    });
    console.log(`total_hits=${searchRes.total_hits}`, "facets=", JSON.stringify(searchRes.facets));

    console.log('\n=== 2. Typo tolerance ("mabcook") with score explain ===');
    const typoRes = silt.search("catalog", { q: "mabcook", limit: 5, explain: true });
    for (const hit of typoRes.hits) {
      const terms = (hit.explain?.terms ?? [])
        .map((t) => `${t.matched_term}[${t.match_kind}]`)
        .join(", ");
      console.log(`  doc_id=${hit.external_id}  score=${hit.score.toFixed(4)}  matched={${terms}}`);
    }

    console.log('\n=== 3. Hybrid live-stock JOIN via silt_hits() (stock > 0) ===');
    const joinSql = `
      SELECT h.rank, i.id, i.title, i.brand_name, i.price_yen, i.stock, h.score, h.pinned
      FROM silt_hits(?, ?) AS h
      JOIN items AS i ON i.id = h.doc_id
      WHERE i.stock > ? AND i.is_deleted = 0
      ORDER BY h.rank ASC
      LIMIT 10
    `;
    const inStock = silt.queryJoin("catalog", { q: "まぐかっぷ", limit: 20 }, joinSql, [0]);
    for (const row of inStock) {
      console.log(
        `  #${row.rank} [id=${row.id}] ${row.title} (${row.brand_name}) ¥${row.price_yen} | stock=${row.stock}`,
      );
    }

    console.log("\n=== 4. Zero-downtime hot reload (add item 113 and call silt_reload) ===");
    insert.run(
      113,
      "ホーロー マグカップ 380ml",
      "ハリオ",
      "直火にも使えるレトロなホーロー製マグカップ。",
      10,
      1,
      2400,
      210.0,
      15,
      0,
    );
    execFileSync(siltBin, ["build", "--no-encrypt", "--config", schemaPath, "--source", dbPath, "--out", indexV2]);
    const reloaded = silt.reload("catalog", indexV2);
    console.log(`Reloaded: status=${reloaded.status} doc_count=${reloaded.doc_count}`);

    const afterReload = silt.queryJoin(
      "catalog",
      { q: "まぐかっぷ", pin: [113], limit: 20 },
      joinSql,
      [0],
    );
    for (const row of afterReload) {
      console.log(
        `  #${row.rank} [id=${row.id}] ${row.title} | stock=${row.stock} | pinned=${Boolean(row.pinned)}`,
      );
    }

    silt.close("catalog");
    db.close();
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main();
