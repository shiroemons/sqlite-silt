/**
 * Runnable Bun (`bun:sqlite`) + native Silt SQLite extension (`libsilt.{dylib,so}`) example.
 *
 * Run:
 *   just example-bun
 * or:
 *   bun examples/js/bun-demo.mjs
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { Database } from "bun:sqlite";

import { loadSilt } from "../../sdks/js/src/index.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..", "..");

// On macOS, Apple's system libsqlite3 disables loadExtension; use Homebrew's sqlite if available.
if (process.platform === "darwin") {
  for (const candidate of [
    process.env.SQLITE_LIB_PATH,
    "/opt/homebrew/opt/sqlite/lib/libsqlite3.dylib",
    "/usr/local/opt/sqlite/lib/libsqlite3.dylib",
  ]) {
    if (candidate && fs.existsSync(candidate)) {
      Database.setCustomSQLite(candidate);
      break;
    }
  }
}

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
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-bun-example-"));

  try {
    const dbPath = path.join(tmpDir, "app.sqlite");
    const indexPath = path.join(tmpDir, "catalog.silt");
    const schemaPath = path.join(repoRoot, "docker", "examples", "schema.toml");

    const db = new Database(dbPath);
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

    execFileSync(siltBin, ["build", "--no-encrypt", "--config", schemaPath, "--source", dbPath, "--out", indexPath]);

    const silt = loadSilt(db);
    const opened = silt.open("catalog", indexPath);
    console.log(
      `Opened native libsilt v${opened.extension_version} in Bun | docs=${opened.doc_count} | terms=${opened.term_count}`,
    );

    const res = silt.search("catalog", {
      q: "まぐかっぷ",
      facets: ["category_id"],
      limit: 10,
    });
    console.log(`total_hits=${res.total_hits}`, "facets=", JSON.stringify(res.facets));

    const inStock = silt.queryJoin(
      "catalog",
      { q: "まぐかっぷ", limit: 20 },
      `SELECT h.rank, i.id, i.title, i.brand_name, i.price_yen, i.stock
       FROM silt_hits(?, ?) AS h
       JOIN items AS i ON i.id = h.doc_id
       WHERE i.stock > ? AND i.is_deleted = 0
       ORDER BY h.rank ASC`,
      [0],
    );
    console.log("\n=== Hybrid live-stock JOIN (stock > 0) ===");
    for (const row of inStock) {
      console.log(
        `  #${row.rank} [id=${row.id}] ${row.title} (${row.brand_name}) ¥${row.price_yen} | stock=${row.stock}`,
      );
    }

    silt.close("catalog");
    db.close();
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main();
