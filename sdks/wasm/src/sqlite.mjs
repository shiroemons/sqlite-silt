/**
 * SQLite Wasm integration adapters for `@shiroemons/silt-wasm`.
 *
 * Because WebAssembly SQLite distributions (`@sqlite.org/sqlite-wasm`, `sql.js`, `wa-sqlite`)
 * cannot `dlopen` native `.so`/`.dylib` extensions, these adapters bridge `SiltWasm` into SQLite
 * via JS-registered SQL scalar functions (`silt_search`, `silt_hits_json`, `silt_info`,
 * `silt_close`) and standard SQLite JSON1 `json_each(...)` CTEs for hybrid live-table JOINs.
 */

const VALID_IDENT = /^[A-Za-z_][A-Za-z0-9_]*$/;

/**
 * Default SQL CTE expanding `silt_hits_json(?, ?)` into `(rank, doc_id, score, pinned)` rows,
 * matching the native `silt_hits(alias, query_json)` virtual table schema.
 */
export const SILT_HITS_CTE_SQL = `WITH silt_hits AS (
  SELECT
    CAST(json_extract(value, '$.rank') AS INTEGER) AS rank,
    CAST(json_extract(value, '$.doc_id') AS INTEGER) AS doc_id,
    CAST(json_extract(value, '$.score') AS REAL) AS score,
    CAST(json_extract(value, '$.pinned') AS INTEGER) AS pinned
  FROM json_each(silt_hits_json(?, ?))
)`;

/**
 * Parameter-bound SQL CTE expanding a precomputed hits JSON array (`?`) into
 * `(rank, doc_id, score, pinned)` rows. Requires no custom SQLite function registration,
 * making it ideal for async Worker-backed SQLite (`wa-sqlite`, sqlite-wasm worker1 promiser, D1).
 */
export const SILT_HITS_PARAM_CTE_SQL = `WITH silt_hits AS (
  SELECT
    CAST(json_extract(value, '$.rank') AS INTEGER) AS rank,
    CAST(json_extract(value, '$.doc_id') AS INTEGER) AS doc_id,
    CAST(json_extract(value, '$.score') AS REAL) AS score,
    CAST(json_extract(value, '$.pinned') AS INTEGER) AS pinned
  FROM json_each(?)
)`;

/**
 * Prepends a `silt_hits` CTE to a `SELECT ... FROM silt_hits JOIN ...` query.
 *
 * @param {string} selectSql SQL `SELECT` referencing the CTE (default name `silt_hits`)
 * @param {{ mode?: "function" | "param", cteName?: string }} [options]
 * @returns {string}
 */
export function buildHitsJoinSql(selectSql, options = {}) {
  const mode = options.mode ?? "function";
  const cteName = options.cteName ?? "silt_hits";
  if (!VALID_IDENT.test(cteName)) {
    throw new TypeError(`Invalid CTE identifier: ${cteName}`);
  }
  const sourceExpr = mode === "param" ? "json_each(?)" : "json_each(silt_hits_json(?, ?))";
  return `WITH ${cteName} AS (
  SELECT
    CAST(json_extract(value, '$.rank') AS INTEGER) AS rank,
    CAST(json_extract(value, '$.doc_id') AS INTEGER) AS doc_id,
    CAST(json_extract(value, '$.score') AS REAL) AS score,
    CAST(json_extract(value, '$.pinned') AS INTEGER) AS pinned
  FROM ${sourceExpr}
)
${selectSql}`;
}

/**
 * Validates that `silt` implements the `SiltWasm` raw callback interface.
 * @param {any} silt
 */
function assertSiltWasm(silt) {
  if (
    !silt ||
    typeof silt.searchRaw !== "function" ||
    typeof silt.hitsRaw !== "function" ||
    typeof silt.infoRaw !== "function" ||
    typeof silt.close !== "function"
  ) {
    throw new TypeError("Expected a SiltWasm instance");
  }
}

/**
 * Registers Silt SQL scalar functions (`silt_search`, `silt_hits_json`, `silt_info`, `silt_close`)
 * on an official `@sqlite.org/sqlite-wasm` (`oo1.DB`) database and returns a typed query adapter.
 *
 * @param {import("./sqlite.d.ts").OfficialSqliteWasmDb} db
 * @param {import("./index.d.ts").SiltWasm} silt
 * @param {{ cteName?: string }} [options]
 * @returns {import("./sqlite.d.ts").SiltSqliteAdapter}
 */
export function registerWithSqliteWasm(db, silt, options = {}) {
  assertSiltWasm(silt);
  if (!db || typeof db.createFunction !== "function" || typeof db.selectObjects !== "function") {
    throw new TypeError(
      "registerWithSqliteWasm expects an @sqlite.org/sqlite-wasm oo1.DB with .createFunction() and .selectObjects()",
    );
  }

  db.createFunction({
    name: "silt_search",
    arity: 2,
    xFunc: (_ctx, alias, queryJson) => silt.searchRaw(String(alias), String(queryJson)),
  });
  db.createFunction({
    name: "silt_hits_json",
    arity: 2,
    xFunc: (_ctx, alias, queryJson) => silt.hitsRaw(String(alias), String(queryJson)),
  });
  db.createFunction({
    name: "silt_info",
    arity: 1,
    xFunc: (_ctx, alias) => silt.infoRaw(String(alias)),
  });
  db.createFunction({
    name: "silt_close",
    arity: 1,
    xFunc: (_ctx, alias) => (silt.close(String(alias)) ? 1 : 0),
  });

  const cteName = options.cteName ?? "silt_hits";
  return {
    silt,
    search(alias, query = {}) {
      return silt.search(alias, query);
    },
    hits(alias, query = {}) {
      return silt.hits(alias, query);
    },
    queryJoin(alias, query, selectSql, extraParams = []) {
      const sql = buildHitsJoinSql(selectSql, { mode: "function", cteName });
      const queryJson = JSON.stringify(query ?? {});
      return db.selectObjects(sql, [alias, queryJson, ...extraParams]);
    },
  };
}

/**
 * Registers Silt SQL scalar functions (`silt_search`, `silt_hits_json`, `silt_info`, `silt_close`)
 * on a `sql.js` (`Database`) instance and returns a typed query adapter.
 *
 * @param {import("./sqlite.d.ts").SqlJsDb} db
 * @param {import("./index.d.ts").SiltWasm} silt
 * @param {{ cteName?: string }} [options]
 * @returns {import("./sqlite.d.ts").SiltSqliteAdapter}
 */
export function registerWithSqlJs(db, silt, options = {}) {
  assertSiltWasm(silt);
  if (!db || typeof db.create_function !== "function" || typeof db.prepare !== "function") {
    throw new TypeError(
      "registerWithSqlJs expects a sql.js Database with .create_function() and .prepare()",
    );
  }

  db.create_function("silt_search", (alias, queryJson) =>
    silt.searchRaw(String(alias), String(queryJson)),
  );
  db.create_function("silt_hits_json", (alias, queryJson) =>
    silt.hitsRaw(String(alias), String(queryJson)),
  );
  db.create_function("silt_info", (alias) => silt.infoRaw(String(alias)));
  db.create_function("silt_close", (alias) => (silt.close(String(alias)) ? 1 : 0));

  const cteName = options.cteName ?? "silt_hits";
  return {
    silt,
    search(alias, query = {}) {
      return silt.search(alias, query);
    },
    hits(alias, query = {}) {
      return silt.hits(alias, query);
    },
    queryJoin(alias, query, selectSql, extraParams = []) {
      const sql = buildHitsJoinSql(selectSql, { mode: "function", cteName });
      const queryJson = JSON.stringify(query ?? {});
      const stmt = db.prepare(sql);
      try {
        stmt.bind([alias, queryJson, ...extraParams]);
        const rows = [];
        while (stmt.step()) {
          rows.push(stmt.getAsObject());
        }
        return rows;
      } finally {
        stmt.free();
      }
    },
  };
}

/**
 * Registers Silt SQL scalar functions (`silt_search`, `silt_hits_json`, `silt_info`, `silt_close`)
 * on a synchronous SQLite database supporting `.function(name, fn)` and `.prepare(sql).all(...)`
 * (such as Node.js built-in `node:sqlite` `DatabaseSync` or `better-sqlite3`).
 *
 * @param {import("./sqlite.d.ts").SqliteSyncFunctionDb} db
 * @param {import("./index.d.ts").SiltWasm} silt
 * @param {{ cteName?: string }} [options]
 * @returns {import("./sqlite.d.ts").SiltSqliteAdapter}
 */
export function registerWithSqliteSync(db, silt, options = {}) {
  assertSiltWasm(silt);
  if (!db || typeof db.function !== "function" || typeof db.prepare !== "function") {
    throw new TypeError(
      "registerWithSqliteSync expects a SQLite database with .function() and .prepare()",
    );
  }

  db.function("silt_search", (alias, queryJson) =>
    silt.searchRaw(String(alias), String(queryJson)),
  );
  db.function("silt_hits_json", (alias, queryJson) =>
    silt.hitsRaw(String(alias), String(queryJson)),
  );
  db.function("silt_info", (alias) => silt.infoRaw(String(alias)));
  db.function("silt_close", (alias) => (silt.close(String(alias)) ? 1 : 0));

  const cteName = options.cteName ?? "silt_hits";
  return {
    silt,
    search(alias, query = {}) {
      return silt.search(alias, query);
    },
    hits(alias, query = {}) {
      return silt.hits(alias, query);
    },
    queryJoin(alias, query, selectSql, extraParams = []) {
      const sql = buildHitsJoinSql(selectSql, { mode: "function", cteName });
      const queryJson = JSON.stringify(query ?? {});
      return db.prepare(sql).all(alias, queryJson, ...extraParams);
    },
  };
}

/**
 * Driver-agnostic async helper for `wa-sqlite`, `@sqlite.org/sqlite-wasm` Worker1 Promiser,
 * Cloudflare D1, or any async SQLite interface that cannot register synchronous JS callbacks.
 *
 * Executes Silt search in Wasm first, prepares a `WITH silt_hits AS (... FROM json_each(?))`
 * SQL query, and passes `(sql, params, hits)` to `runQuery`.
 *
 * @template [Row=Record<string, unknown>]
 * @param {import("./index.d.ts").SiltWasm} silt
 * @param {string} alias
 * @param {import("./index.d.ts").SiltQuery} query
 * @param {string} selectSql
 * @param {(sql: string, params: unknown[], hits: import("./index.d.ts").HitRow[]) => Promise<Row[]> | Row[]} runQuery
 * @param {{ extraParams?: unknown[], cteName?: string }} [options]
 * @returns {Promise<Row[]>}
 */
export async function searchAndJoinAsync(silt, alias, query, selectSql, runQuery, options = {}) {
  assertSiltWasm(silt);
  if (typeof runQuery !== "function") {
    throw new TypeError("searchAndJoinAsync requires a runQuery(sql, params, hits) callback");
  }
  const queryJson = JSON.stringify(query ?? {});
  const hitsJson = silt.hitsRaw(alias, queryJson);
  const hits = JSON.parse(hitsJson);
  const sql = buildHitsJoinSql(selectSql, {
    mode: "param",
    cteName: options.cteName ?? "silt_hits",
  });
  const params = [hitsJson, ...(options.extraParams ?? [])];
  return await runQuery(sql, params, hits);
}
