import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { ENTRY_POINT, loadSilt, resolveLibraryPath } from "../src/index.mjs";
import { checkPolicyIsEnforced, policy } from "../../testdata/policy.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..", "..", "..");

function findSiltCli() {
  const candidates = ["debug", "release"]
    .map((profile) => path.join(repoRoot, "target", profile, "silt"))
    .filter((bin) => fs.existsSync(bin))
    .map((bin) => ({ bin, mtimeMs: fs.statSync(bin).mtimeMs }))
    .sort((a, b) => b.mtimeMs - a.mtimeMs);
  return candidates[0]?.bin ?? null;
}

test("resolveLibraryPath finds locally built libsilt extension", () => {
  const libPath = resolveLibraryPath();
  assert.ok(fs.existsSync(libPath), `expected extension at ${libPath}`);
  assert.equal(ENTRY_POINT, "sqlite3_silt_init");
});

test("node:sqlite E2E: loadSilt, open, search, live-stock JOIN, reload, close", () => {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-node-e2e-"));
  try {
    const dbPath = path.join(tmpDir, "app.sqlite");
    const indexV1 = path.join(tmpDir, "catalog_v1.silt");
    const indexV2 = path.join(tmpDir, "catalog_v2.silt");
    const schemaPath = path.join(repoRoot, "docker", "examples", "schema.toml");

    const db = new DatabaseSync(dbPath, { allowExtension: true });
    db.exec(`
      CREATE TABLE items (
        id INTEGER PRIMARY KEY,
        title TEXT,
        brand_name TEXT,
        description TEXT,
        category_id INTEGER,
        brand_id INTEGER,
        price_yen INTEGER,
        sales_30d REAL,
        stock INTEGER,
        is_deleted INTEGER
      );
      INSERT INTO items VALUES
        (101, '陶器 マグカップ 300ml', 'ハリオ', '電子レンジ対応の定番マグカップ', 10, 1, 1800, 120.0, 0, 0),
        (102, '耐熱 ガラス まぐかっぷ 350ml', 'ハリオ', 'ホットもアイスも対応', 10, 1, 2200, 310.0, 15, 0),
        (103, 'ソニー WH-1000XM5 ヘッドホン', 'ソニー', 'ノイズキャンセリング対応', 20, 2, 49800, 980.0, 7, 0);
    `);

    execFileSync(siltBin, [
      "build",
      "--no-encrypt",
      "--config",
      schemaPath,
      "--source",
      dbPath,
      "--out",
      indexV1,
    ]);

    const silt = loadSilt(db);
    const opened = silt.open("node_catalog", indexV1);
    assert.equal(opened.status, "ok");
    assert.equal(opened.doc_count, 3);

    const info = silt.info("node_catalog");
    assert.equal(info.alias, "node_catalog");
    assert.equal(info.info.doc_count, 3);

    const res = silt.search("node_catalog", {
      q: "まぐかっぷ",
      facets: ["category_id", "brand_id"],
      limit: 10,
      explain: true,
    });
    assert.equal(res.total_hits, 2);
    assert.equal(res.hits.length, 2);
    assert.ok(res.hits[0].explain);

    // Hybrid live-stock JOIN excludes out-of-stock item 101 and returns 102.
    const joined = silt.queryJoin(
      "node_catalog",
      { q: "まぐかっぷ", limit: 20 },
      `SELECT h.rank, i.id, i.title, i.stock, h.score
       FROM silt_hits(?, ?) AS h
       JOIN items AS i ON i.id = h.doc_id
       WHERE i.stock > ? AND i.is_deleted = 0
       ORDER BY h.rank ASC`,
      [0],
    );
    assert.equal(joined.length, 1);
    assert.equal(joined[0].id, 102);
    assert.equal(joined[0].stock, 15);

    // Build v2 snapshot with a 4th item and hot-reload with zero downtime.
    db.exec(
      "INSERT INTO items VALUES (104, '軽量 チタン マグカップ 400ml', 'スノーピーク', 'アウトドア向け', 10, 3, 3900, 500.0, 9, 0);",
    );
    execFileSync(siltBin, [
      "build",
      "--no-encrypt",
      "--config",
      schemaPath,
      "--source",
      dbPath,
      "--out",
      indexV2,
    ]);

    const reloaded = silt.reload("node_catalog", indexV2);
    assert.equal(reloaded.status, "reloaded");
    assert.equal(reloaded.doc_count, 4);

    const hitsV2 = silt.hits("node_catalog", { q: "まぐかっぷ", limit: 10 });
    assert.equal(hitsV2.length, 3);

    // A policy limits every way to search, and hides the other attributes.
    const join = `SELECT h.doc_id FROM silt_hits(?, ?, ?) AS h
      JOIN items AS i ON i.id = h.doc_id WHERE i.stock > ? ORDER BY h.rank`;
    checkPolicyIsEnforced(
      {
        searchWithPolicy: (query, policy) => silt.searchWithPolicy("node_catalog", query, policy),
        hitsWithPolicy: (query, policy) => silt.hitsWithPolicy("node_catalog", query, policy),
        queryJoinWithPolicy: (query, policy) =>
          silt.queryJoinWithPolicy("node_catalog", query, policy, join, [0]),
      },
      { infoWithPolicy: (policy) => silt.infoWithPolicy("node_catalog", policy) },
    );
    const query = { q: "まぐかっぷ", limit: 10 };
    const restricted = silt.searchWithPolicy("node_catalog", query, policy);
    assert.deepEqual(restricted, silt.search("node_catalog", query));
    assert.equal(restricted.total_hits, 3);
    assert.deepEqual(
      silt.hitsWithPolicy("node_catalog", query, policy),
      silt.hits("node_catalog", query),
    );
    const inStock = silt.queryJoinWithPolicy("node_catalog", query, policy, join, [0]);
    assert.deepEqual(inStock.map((row) => row.doc_id).sort(), [102, 104]);
    const publicInfo = silt.infoWithPolicy("node_catalog", policy);
    assert.deepEqual(publicInfo.info.text_fields.map((field) => field.name), ["title"]);
    assert.equal(publicInfo.policy.max_limit, 50);
    for (const sql of [join.replace("?, ?, ?", "?, ?"), "SELECT ?, ?, ?"]) {
      assert.throws(
        () => silt.queryJoinWithPolicy("node_catalog", query, policy, sql),
        /silt_hits\(\?, \?, \?\)/,
      );
    }

    // Default encrypted .silt (XChaCha20-Poly1305 + HKDF-SHA256) via openEncrypted + reloadWithPassphrase
    const indexEnc = path.join(tmpDir, "catalog_enc.silt");
    execFileSync(siltBin, [
      "build",
      "--config",
      schemaPath,
      "--source",
      dbPath,
      "--out",
      indexEnc,
    ]);
    const keyHex = fs.readFileSync(`${indexEnc}.key`, "utf8").trim();
    const encOpen = silt.openEncrypted("node_enc", indexEnc, keyHex);
    assert.equal(encOpen.status, "ok");
    assert.equal(encOpen.encrypted, true);
    assert.equal(encOpen.doc_count, 4);
    assert.equal(silt.search("node_enc", { q: "まぐかっぷ" }).total_hits, 3);

    const indexPass = path.join(tmpDir, "catalog_pass.silt");
    execFileSync(siltBin, [
      "build",
      "--config",
      schemaPath,
      "--source",
      dbPath,
      "--passphrase",
      "node-sdk-passphrase-2026",
      "--out",
      indexPass,
    ]);
    const passReload = silt.reloadWithPassphrase("node_enc", indexPass, "node-sdk-passphrase-2026");
    assert.equal(passReload.status, "reloaded");
    assert.equal(passReload.encrypted, true);
    assert.equal(silt.close("node_enc"), true);

    assert.equal(silt.close("node_catalog"), true);
    assert.equal(silt.close("node_catalog"), false);
    db.close();
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
