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

/** What a `silt_hits` CTE reads for each `mode` of `buildHitsJoinSql`. */
const HITS_SOURCES = {
  function: "silt_hits_json(?, ?)",
  policy: "silt_hits_json(?, ?, ?)",
  param: "?",
};

/**
 * Prepends a `silt_hits` CTE to a `SELECT ... FROM silt_hits JOIN ...` query.
 *
 * @param {string} selectSql SQL `SELECT` referencing the CTE (default name `silt_hits`)
 * @param {{ mode?: "function" | "policy" | "param", cteName?: string }} [options]
 * @returns {string}
 */
export function buildHitsJoinSql(selectSql, options = {}) {
  const mode = options.mode ?? "function";
  const cteName = options.cteName ?? "silt_hits";
  if (!VALID_IDENT.test(cteName)) {
    throw new TypeError(`Invalid CTE identifier: ${cteName}`);
  }
  const source = HITS_SOURCES[mode];
  if (!source) {
    throw new TypeError(`Invalid mode: ${mode}`);
  }
  return `WITH ${cteName} AS (
  SELECT
    CAST(json_extract(value, '$.rank') AS INTEGER) AS rank,
    CAST(json_extract(value, '$.doc_id') AS INTEGER) AS doc_id,
    CAST(json_extract(value, '$.score') AS REAL) AS score,
    CAST(json_extract(value, '$.pinned') AS INTEGER) AS pinned
  FROM json_each(${source})
)
${selectSql}`;
}

/**
 * Encodes a search policy as JSON, and refuses what `JSON.stringify` would leave out: without its
 * list of attributes, a policy would make all of them public.
 *
 * @internal
 * @param {import("./index.d.ts").SearchPolicy} policy
 * @returns {string}
 */
export function encodePolicy(policy) {
  if (Object.prototype.toString.call(policy) !== "[object Object]") {
    throw new TypeError("A search policy must be an object");
  }
  return JSON.stringify(policy, (key, value) => {
    if (value === undefined || typeof value === "function" || typeof value === "symbol") {
      throw new TypeError(`The search policy has no usable value for \`${key}\``);
    }
    return value;
  });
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
 * Returns the SQL functions by name. Each one takes as many arguments as its JavaScript function.
 * @param {import("./index.d.ts").SiltWasm} silt
 * @returns {Record<string, ((...args: any[]) => string | number)[]>}
 */
function sqlFunctions(silt) {
  return {
    silt_search: [
      (alias, queryJson) => silt.searchRaw(String(alias), String(queryJson)),
      (alias, queryJson, policy) =>
        silt.searchWithPolicyRaw(String(alias), String(queryJson), String(policy)),
    ],
    silt_hits_json: [
      (alias, queryJson) => silt.hitsRaw(String(alias), String(queryJson)),
      (alias, queryJson, policy) =>
        silt.hitsWithPolicyRaw(String(alias), String(queryJson), String(policy)),
    ],
    silt_info: [
      (alias) => silt.infoRaw(String(alias)),
      (alias, policy) => silt.infoWithPolicyRaw(String(alias), String(policy)),
    ],
    silt_close: [(alias) => (silt.close(String(alias)) ? 1 : 0)],
  };
}

/**
 * Makes one function out of those that have the same name in SQL.
 * @param {string} name
 * @param {((...args: any[]) => string | number)[]} overloads
 */
function dispatchByArity(name, overloads) {
  const dispatch = (...args) => {
    const overload = overloads.find((it) => it.length === args.length);
    if (!overload) {
      throw new TypeError(`wrong number of arguments to function ${name}()`);
    }
    return overload(...args);
  };
  // sql.js tells SQLite the length of the function, and -1 stands for any number of arguments.
  return Object.defineProperty(dispatch, "length", { value: -1 });
}

/**
 * Creates the adapter that all kinds of databases share.
 *
 * @param {import("./index.d.ts").SiltWasm} silt
 * @param {{ cteName?: string }} options
 * @param {(sql: string, params: unknown[]) => any[]} selectRows
 * @returns {import("./sqlite.d.ts").SiltSqliteAdapter}
 */
function createAdapter(silt, options, selectRows) {
  const cteName = options.cteName ?? "silt_hits";
  return {
    silt,
    search(alias, query = {}) {
      return silt.search(alias, query);
    },
    searchWithPolicy(alias, query, policy) {
      return silt.searchWithPolicy(alias, query, policy);
    },
    hits(alias, query = {}) {
      return silt.hits(alias, query);
    },
    hitsWithPolicy(alias, query, policy) {
      return silt.hitsWithPolicy(alias, query, policy);
    },
    queryJoin(alias, query, selectSql, extraParams = []) {
      const sql = buildHitsJoinSql(selectSql, { cteName });
      return selectRows(sql, [alias, JSON.stringify(query ?? {}), ...extraParams]);
    },
    queryJoinWithPolicy(alias, query, policy, selectSql, extraParams = []) {
      const sql = buildHitsJoinSql(selectSql, { mode: "policy", cteName });
      const params = [alias, JSON.stringify(query ?? {}), encodePolicy(policy), ...extraParams];
      return selectRows(sql, params);
    },
  };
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

  for (const [name, overloads] of Object.entries(sqlFunctions(silt))) {
    for (const fn of overloads) {
      db.createFunction({ name, arity: fn.length, xFunc: (_ctx, ...args) => fn(...args) });
    }
  }
  return createAdapter(silt, options, (sql, params) => db.selectObjects(sql, params));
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

  // sql.js keeps one function per name, so a second one would replace the first.
  for (const [name, overloads] of Object.entries(sqlFunctions(silt))) {
    db.create_function(name, dispatchByArity(name, overloads));
  }
  return createAdapter(silt, options, (sql, params) => {
    const stmt = db.prepare(sql);
    try {
      stmt.bind(params);
      const rows = [];
      while (stmt.step()) {
        rows.push(stmt.getAsObject());
      }
      return rows;
    } finally {
      stmt.free();
    }
  });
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

  for (const [name, overloads] of Object.entries(sqlFunctions(silt))) {
    for (const fn of overloads) {
      db.function(name, fn);
    }
  }
  return createAdapter(silt, options, (sql, params) => db.prepare(sql).all(...params));
}

/**
 * Passes `(sql, params, hits)` to `runQuery`, with SQL that joins the hits as a parameter.
 *
 * @param {string} hitsJson
 * @param {string} selectSql
 * @param {(sql: string, params: unknown[], hits: any[]) => any} runQuery
 * @param {{ extraParams?: unknown[], cteName?: string }} options
 */
async function joinHits(hitsJson, selectSql, runQuery, options) {
  const sql = buildHitsJoinSql(selectSql, { mode: "param", cteName: options.cteName });
  const params = [hitsJson, ...(options.extraParams ?? [])];
  return await runQuery(sql, params, JSON.parse(hitsJson));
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
  const hitsJson = silt.hitsRaw(alias, JSON.stringify(query ?? {}));
  return await joinHits(hitsJson, selectSql, runQuery, options);
}

/**
 * Like `searchAndJoinAsync`, but only searches as far as `policy` allows it.
 *
 * @template [Row=Record<string, unknown>]
 * @param {import("./index.d.ts").SiltWasm} silt
 * @param {string} alias
 * @param {import("./index.d.ts").SiltQuery} query
 * @param {import("./index.d.ts").SearchPolicy} policy
 * @param {string} selectSql
 * @param {(sql: string, params: unknown[], hits: import("./index.d.ts").HitRow[]) => Promise<Row[]> | Row[]} runQuery
 * @param {{ extraParams?: unknown[], cteName?: string }} [options]
 * @returns {Promise<Row[]>}
 */
export async function searchAndJoinWithPolicyAsync(
  silt,
  alias,
  query,
  policy,
  selectSql,
  runQuery,
  options = {},
) {
  assertSiltWasm(silt);
  if (typeof runQuery !== "function") {
    throw new TypeError(
      "searchAndJoinWithPolicyAsync requires a runQuery(sql, params, hits) callback",
    );
  }
  const hitsJson = silt.hitsWithPolicyRaw(alias, JSON.stringify(query ?? {}), encodePolicy(policy));
  return await joinHits(hitsJson, selectSql, runQuery, options);
}
