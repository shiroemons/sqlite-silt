import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  SiltSingleIndex,
  SiltWasm,
  buildHitsJoinSql,
  extensionVersion,
  initSiltWasm,
  registerWithSqlJs,
  registerWithSqliteSync,
  registerWithSqliteWasm,
  searchAndJoinAsync,
  searchAndJoinWithPolicyAsync,
} from "../src/index.mjs";
import { checkPolicyIsEnforced, policy, refusedPolicyTexts } from "../../testdata/policy.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..", "..", "..");
const wasmFilePath = path.resolve(__dirname, "..", "pkg", "silt_wasm_bg.wasm");

function findSiltCli() {
  const candidates = ["debug", "release"]
    .map((profile) => path.join(repoRoot, "target", profile, "silt"))
    .filter((bin) => fs.existsSync(bin))
    .map((bin) => ({ bin, mtimeMs: fs.statSync(bin).mtimeMs }))
    .sort((a, b) => b.mtimeMs - a.mtimeMs);
  return candidates[0]?.bin ?? null;
}

/**
 * Builds v1 and v2 `.silt` snapshots and populates a live SQLite DB for hybrid JOIN tests.
 */
function createTestFixtures() {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-wasm-e2e-"));
  const dbPath = path.join(tmpDir, "app.sqlite");
  const indexV1Path = path.join(tmpDir, "catalog_v1.silt");
  const indexV2Path = path.join(tmpDir, "catalog_v2.silt");
  const indexEncPath = path.join(tmpDir, "catalog_enc.silt");
  const indexPassPath = path.join(tmpDir, "catalog_pass.silt");
  const schemaPath = path.join(repoRoot, "docker", "examples", "schema.toml");

  // Note: allowExtension is intentionally false — pure JS/Wasm bridge with zero native .so/.dylib!
  const db = new DatabaseSync(dbPath);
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
    indexV1Path,
  ]);
  const bytesV1 = fs.readFileSync(indexV1Path);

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
    indexV2Path,
  ]);
  const bytesV2 = fs.readFileSync(indexV2Path);

  execFileSync(siltBin, [
    "build",
    "--config",
    schemaPath,
    "--source",
    dbPath,
    "--out",
    indexEncPath,
  ]);
  const bytesEnc = fs.readFileSync(indexEncPath);
  const keyHex = fs.readFileSync(`${indexEncPath}.key`, "utf8").trim();
  const keyBytes = Uint8Array.from(Buffer.from(keyHex, "hex"));

  execFileSync(siltBin, [
    "build",
    "--config",
    schemaPath,
    "--source",
    dbPath,
    "--passphrase",
    "wasm-passphrase-2026",
    "--out",
    indexPassPath,
  ]);
  const bytesPass = fs.readFileSync(indexPassPath);

  return {
    db,
    bytesV1,
    bytesV2,
    bytesEnc,
    keyBytes,
    bytesPass,
    cleanup() {
      db.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    },
  };
}

/** Has the interface of a `@sqlite.org/sqlite-wasm` database. */
function asOfficialWasm(db) {
  return {
    createFunction({ name, arity, xFunc }) {
      const fn = (...args) => xFunc(null, ...args);
      db.function(name, Object.defineProperty(fn, "length", { value: arity }));
    },
    selectObjects(sql, bind = []) {
      return db.prepare(sql).all(...bind);
    },
  };
}

/** Has the interface of a `sql.js` database, which keeps only one function per name. */
function asSqlJs(db) {
  const names = new Set();
  return {
    create_function(name, fn) {
      assert.ok(!names.has(name), `${name} would replace the first function`);
      names.add(name);
      db.function(name, fn);
    },
    prepare(sql) {
      const stmt = db.prepare(sql);
      let rows = [];
      let idx = -1;
      return {
        bind(params = []) {
          rows = stmt.all(...params);
          idx = -1;
          return true;
        },
        step() {
          idx += 1;
          return idx < rows.length;
        },
        getAsObject() {
          return rows[idx];
        },
        free() {
          rows = [];
          return true;
        },
      };
    },
  };
}

test("silt-wasm E2E: SiltSingleIndex, SiltWasm registry, and SQLite hybrid JOIN adapters", async () => {
  assert.ok(
    fs.existsSync(wasmFilePath),
    `expected built wasm artifact at ${wasmFilePath} (run \`just build-wasm\`)`,
  );
  await initSiltWasm(fs.readFileSync(wasmFilePath));
  assert.match(extensionVersion(), /^\d+\.\d+\.\d+/);

  const fixtures = createTestFixtures();
  try {
    // 1) SiltSingleIndex: direct bytes load, checksum verification, Japanese folding, facets, explain.
    const single = SiltSingleIndex.fromBytes(fixtures.bytesV1);
    try {
      assert.equal(single.docCount, 3);
      assert.ok(single.termCount > 0);
      single.verifyPayload();

      const meta = single.info();
      assert.equal(meta.doc_count, 3);

      const res = single.search({
        q: "まぐかっぷ",
        facets: ["category_id", "brand_id"],
        limit: 10,
        explain: true,
      });
      assert.equal(res.total_hits, 2);
      assert.equal(res.hits.length, 2);
      assert.ok(res.hits[0].explain);
      assert.ok(Array.isArray(res.facets.category_id));

      const logged = single.search({ q: "ﾏｸﾞｶｯﾌﾟ", limit: 10, click_analytics: true, log_record: true });
      assert.deepEqual(logged.log_record, {
        event: "search",
        query: "ﾏｸﾞｶｯﾌﾟ",
        query_normalized: "まぐかっぷ",
        query_id: logged.query_id,
        total_hits: 2,
        hit_ids: logged.hits.map((hit) => String(hit.external_id)),
        offset: 0,
        limit: 10,
        silt_version: extensionVersion(),
      });
      assert.equal("log_record" in res, false);

      const hitRows = single.hits({ q: "WH-1000XM5", limit: 5 });
      assert.equal(hitRows.length, 1);
      assert.equal(hitRows[0].rank, 1);
      assert.equal(hitRows[0].doc_id, 103);
      assert.equal(hitRows[0].pinned, false);

      assert.throws(() => SiltSingleIndex.fromBytes(new Uint8Array([1, 2, 3, 4])));
    } finally {
      single.free();
    }

    // 2) SiltWasm multi-index registry + live SQLite hybrid JOIN (node:sqlite without native extensions).
    const silt = new SiltWasm();
    try {
      const opened = silt.openBytes("wasm_catalog", fixtures.bytesV1);
      assert.equal(opened.status, "ok");
      assert.equal(opened.doc_count, 3);
      assert.equal(silt.has("wasm_catalog"), true);
      assert.deepEqual(silt.aliases(), ["wasm_catalog"]);
      silt.verifyPayload("wasm_catalog");

      // Invalid reload must preserve active snapshot.
      assert.throws(() => silt.reloadBytes("wasm_catalog", new Uint8Array([0, 0, 0, 0])));
      assert.equal(silt.info("wasm_catalog").info.doc_count, 3);

      // Register scalar functions on DatabaseSync (pure JS/Wasm bridge).
      const syncAdapter = registerWithSqliteSync(fixtures.db, silt);
      const inStockV1 = syncAdapter.queryJoin(
        "wasm_catalog",
        { q: "まぐかっぷ", limit: 20 },
        `SELECT h.rank, i.id, i.title, i.stock, h.score, h.pinned
         FROM silt_hits AS h
         JOIN items AS i ON i.id = h.doc_id
         WHERE i.stock > ? AND i.is_deleted = 0
         ORDER BY h.rank ASC`,
        [0],
      );
      // Item 101 has stock = 0, so only 102 is returned from v1 snapshot.
      assert.equal(inStockV1.length, 1);
      assert.equal(inStockV1[0].id, 102);
      assert.equal(inStockV1[0].stock, 15);

      // Verify SQL scalar `silt_search` and `silt_info` directly inside SQLite.
      const scalarRow = fixtures.db
        .prepare("SELECT silt_search('wasm_catalog', ?) AS res")
        .get(JSON.stringify({ q: "まぐかっぷ", limit: 5 }));
      const scalarParsed = JSON.parse(String(scalarRow.res));
      assert.equal(scalarParsed.total_hits, 2);

      // Hot-reload to v2 (adds item 104 with stock = 9).
      const reloaded = silt.reloadBytes("wasm_catalog", fixtures.bytesV2);
      assert.equal(reloaded.status, "reloaded");
      assert.equal(reloaded.replaced, true);
      assert.equal(reloaded.doc_count, 4);

      const inStockV2 = syncAdapter.queryJoin(
        "wasm_catalog",
        { q: "まぐかっぷ", pin: [104], limit: 20 },
        `SELECT h.rank, i.id, i.title, i.stock, h.pinned
         FROM silt_hits AS h
         JOIN items AS i ON i.id = h.doc_id
         WHERE i.stock > ? AND i.is_deleted = 0
         ORDER BY h.rank ASC`,
        [0],
      );
      assert.equal(inStockV2.length, 2);
      assert.equal(inStockV2[0].id, 104);
      assert.equal(inStockV2[0].pinned, 1);
      assert.equal(inStockV2[1].id, 102);

      // 3) Verify @sqlite.org/sqlite-wasm (`oo1.DB`) adapter interface against live SQLite.
      const officialAdapter = registerWithSqliteWasm(asOfficialWasm(fixtures.db), silt);
      const officialRows = officialAdapter.queryJoin(
        "wasm_catalog",
        { q: "まぐかっぷ", limit: 20 },
        `SELECT h.rank, i.id, i.stock FROM silt_hits AS h JOIN items AS i ON i.id = h.doc_id WHERE i.stock > ? ORDER BY h.rank ASC`,
        [0],
      );
      assert.equal(officialRows.length, 2);

      // 4) Verify sql.js (`Database`) adapter interface against live SQLite.
      const sqlJsAdapter = registerWithSqlJs(asSqlJs(fixtures.db), silt);
      const sqlJsRows = sqlJsAdapter.queryJoin(
        "wasm_catalog",
        { q: "まぐかっぷ", limit: 20 },
        `SELECT h.rank, i.id, i.stock FROM silt_hits AS h JOIN items AS i ON i.id = h.doc_id WHERE i.stock > ? ORDER BY h.rank ASC`,
        [0],
      );
      assert.equal(sqlJsRows.length, 2);

      // 5) Verify driver-agnostic async helper (wa-sqlite / Worker SQLite — no custom SQL function needed!).
      const asyncRows = await searchAndJoinAsync(
        silt,
        "wasm_catalog",
        { q: "WH-1000XM5", limit: 5 },
        `SELECT h.rank, i.id, i.title FROM silt_hits AS h JOIN items AS i ON i.id = h.doc_id ORDER BY h.rank ASC`,
        async (sql, params) => fixtures.db.prepare(sql).all(...params),
      );
      assert.equal(asyncRows.length, 1);
      assert.equal(asyncRows[0].id, 103);

      // 6) Verify buildHitsJoinSql identifier validation.
      assert.throws(() => buildHitsJoinSql("SELECT 1", { cteName: "bad; DROP TABLE items" }));

      // 7) Verify encrypted .silt decryption in Wasm (HKDF-SHA256 32-byte key + Argon2id passphrase)
      assert.throws(() => silt.openBytes("wasm_enc", fixtures.bytesEnc));
      const encOpen = silt.openBytesWithKey("wasm_enc", fixtures.bytesEnc, fixtures.keyBytes);
      assert.equal(encOpen.status, "ok");
      assert.equal(encOpen.encrypted, true);
      assert.equal(silt.search("wasm_enc", { q: "まぐかっぷ" }).total_hits, 3);

      const passReload = silt.reloadBytesWithPassphrase(
        "wasm_enc",
        fixtures.bytesPass,
        "wasm-passphrase-2026",
      );
      assert.equal(passReload.status, "reloaded");
      assert.equal(passReload.encrypted, true);
      assert.equal(silt.close("wasm_enc"), true);

      const singleEnc = SiltSingleIndex.fromBytesWithKey(fixtures.bytesEnc, fixtures.keyBytes);
      assert.equal(singleEnc.isEncrypted, true);
      assert.equal(singleEnc.search({ q: "まぐかっぷ" }).total_hits, 3);
      singleEnc.free();

      assert.equal(silt.close("wasm_catalog"), true);
      assert.equal(silt.close("wasm_catalog"), false);
      assert.throws(() => silt.search("wasm_catalog", { q: "まぐかっぷ" }));
    } finally {
      silt.free();
    }
  } finally {
    fixtures.cleanup();
  }
});

test("policies limit every way to search", async () => {
  await initSiltWasm(fs.readFileSync(wasmFilePath));
  const fixtures = createTestFixtures();
  const single = SiltSingleIndex.fromBytes(fixtures.bytesV2);
  const silt = new SiltWasm();
  const databases = [];
  try {
    silt.openBytes("catalog", fixtures.bytesV2);
    checkPolicyIsEnforced(
      {
        "SiltSingleIndex.searchWithPolicy": (query, policy) => single.searchWithPolicy(query, policy),
        "SiltSingleIndex.hitsWithPolicy": (query, policy) => single.hitsWithPolicy(query, policy),
        "SiltWasm.searchWithPolicy": (query, policy) =>
          silt.searchWithPolicy("catalog", query, policy),
        "SiltWasm.hitsWithPolicy": (query, policy) => silt.hitsWithPolicy("catalog", query, policy),
      },
      {
        "SiltSingleIndex.infoWithPolicy": (policy) => single.infoWithPolicy(policy),
        "SiltWasm.infoWithPolicy": (policy) => silt.infoWithPolicy("catalog", policy),
      },
    );

    const query = { q: "まぐかっぷ", limit: 10 };
    const expected = silt.search("catalog", query);
    assert.equal(expected.total_hits, 3);
    assert.deepEqual(silt.searchWithPolicy("catalog", query, policy), expected);
    assert.deepEqual(single.searchWithPolicy(query, policy), expected);
    const hits = silt.hits("catalog", query);
    assert.deepEqual(silt.hitsWithPolicy("catalog", query, policy), hits);
    assert.deepEqual(single.hitsWithPolicy(query, policy), hits);

    const { policy: resolved, ...publicInfo } = single.infoWithPolicy(policy);
    assert.equal(resolved.max_limit, 50);
    assert.deepEqual(resolved.allowed_attributes, ["title"]);
    assert.deepEqual(publicInfo.text_fields.map((field) => field.name), ["title"]);
    const described = silt.infoWithPolicy("catalog", policy);
    assert.deepEqual(described, {
      alias: "catalog",
      extension_version: extensionVersion(),
      info: publicInfo,
      policy: resolved,
    });

    const select = "SELECT doc_id FROM silt_hits WHERE doc_id > ? ORDER BY rank";
    const ids = hits.map((hit) => ({ doc_id: hit.doc_id }));
    for (const [name, register] of [
      ["registerWithSqliteSync", registerWithSqliteSync],
      ["registerWithSqliteWasm", (db) => registerWithSqliteWasm(asOfficialWasm(db), silt)],
      ["registerWithSqlJs", (db) => registerWithSqlJs(asSqlJs(db), silt)],
    ]) {
      const db = new DatabaseSync(":memory:");
      databases.push(db);
      const adapter = register(db, silt);
      const sql = (text, ...params) => Object.values(db.prepare(`SELECT ${text}`).get(...params))[0];
      checkPolicyIsEnforced({
        [`${name} searchWithPolicy`]: (query, policy) =>
          adapter.searchWithPolicy("catalog", query, policy),
        [`${name} hitsWithPolicy`]: (query, policy) =>
          adapter.hitsWithPolicy("catalog", query, policy),
        [`${name} queryJoinWithPolicy`]: (query, policy) =>
          adapter.queryJoinWithPolicy("catalog", query, policy, select, [0]),
      });
      const joined = adapter.queryJoinWithPolicy("catalog", query, policy, select, [0]);
      assert.deepEqual(joined.map((row) => ({ ...row })), ids);

      const queryJson = JSON.stringify(query);
      const policyJson = JSON.stringify(policy);
      assert.deepEqual(JSON.parse(sql("silt_search('catalog', ?)", queryJson)), expected);
      const found = sql("silt_search('catalog', ?, ?)", queryJson, policyJson);
      assert.deepEqual(JSON.parse(found), expected);
      assert.deepEqual(JSON.parse(sql("silt_info('catalog', ?)", policyJson)), described);
      for (const text of [null, ...refusedPolicyTexts]) {
        for (const [call, params] of [
          ["silt_search('catalog', ?, ?)", [queryJson, text]],
          ["silt_hits_json('catalog', ?, ?)", [queryJson, text]],
          ["silt_info('catalog', ?)", [text]],
        ]) {
          assert.throws(() => sql(call, ...params), /expected a JSON object/, `${name} ${call} ${text}`);
        }
      }
      for (const call of ["silt_search('catalog')", "silt_info()", "silt_close('catalog', 1)"]) {
        assert.throws(() => sql(call), /wrong number of arguments/, `${name} ${call}`);
      }
    }

    const runQuery = async (_sql, _params, hits) => hits;
    const join = (query, policy) =>
      searchAndJoinWithPolicyAsync(silt, "catalog", query, policy, select, runQuery);
    assert.deepEqual(await join(query, policy), hits);
    await assert.rejects(join({ q: "" }, policy), /empty browse-all queries are disabled/);
    await assert.rejects(join(query, undefined), TypeError);
    assert.throws(() => buildHitsJoinSql(select, { mode: "polcy" }), /Invalid mode/);
  } finally {
    for (const db of databases) db.close();
    single.free();
    silt.free();
    fixtures.cleanup();
  }
});
