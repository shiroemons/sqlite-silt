import type { HitRow, SearchPolicy, SearchResponse, SiltQuery, SiltWasm } from "./index.d.ts";

export const SILT_HITS_CTE_SQL: string;
export const SILT_HITS_PARAM_CTE_SQL: string;

export interface BuildHitsJoinOptions {
  /**
   * `"function"` binds `(alias, query_json)` via `silt_hits_json(?, ?)`; `"policy"` binds
   * `(alias, query_json, policy_json)`; `"param"` binds hits JSON via `?`.
   */
  mode?: "function" | "policy" | "param";
  /** CTE table name referenced by `selectSql` (defaults to `"silt_hits"`). */
  cteName?: string;
}

export interface RegisterAdapterOptions {
  /** CTE table name used by `queryJoin` (defaults to `"silt_hits"`). */
  cteName?: string;
}

export interface SearchAndJoinOptions {
  extraParams?: unknown[];
  cteName?: string;
}

/** Minimal interface matching `@sqlite.org/sqlite-wasm` `oo1.DB`. */
export interface OfficialSqliteWasmDb {
  createFunction(opts: {
    name: string;
    arity?: number;
    xFunc: (ctx: unknown, ...args: unknown[]) => unknown;
  }): unknown;
  selectObjects<Row = Record<string, unknown>>(sql: string, bind?: unknown[]): Row[];
}

/** Minimal prepared statement interface matching `sql.js`. */
export interface SqlJsStatement {
  bind(params?: unknown[]): boolean;
  step(): boolean;
  getAsObject(): Record<string, unknown>;
  free(): boolean;
}

/** Minimal interface matching `sql.js` `Database`. */
export interface SqlJsDb {
  create_function(name: string, func: (...args: unknown[]) => unknown): void;
  prepare(sql: string): SqlJsStatement;
}

/** Minimal prepared statement interface matching `node:sqlite` / `better-sqlite3`. */
export interface SqliteSyncStatement {
  all(...params: unknown[]): Record<string, unknown>[];
}

/** Minimal interface matching `node:sqlite` `DatabaseSync` / `better-sqlite3`. */
export interface SqliteSyncFunctionDb {
  function(name: string, fn: (...args: unknown[]) => unknown): void;
  prepare(sql: string): SqliteSyncStatement;
}

/** Unified adapter returned by `registerWithSqliteWasm`, `registerWithSqlJs`, and `registerWithSqliteSync`. */
export interface SiltSqliteAdapter {
  readonly silt: SiltWasm;
  search(alias: string, query?: SiltQuery): SearchResponse;
  searchWithPolicy(alias: string, query: SiltQuery, policy: SearchPolicy): SearchResponse;
  hits(alias: string, query?: SiltQuery): HitRow[];
  hitsWithPolicy(alias: string, query: SiltQuery, policy: SearchPolicy): HitRow[];
  queryJoin<Row = Record<string, unknown>>(
    alias: string,
    query: SiltQuery,
    selectSql: string,
    extraParams?: unknown[],
  ): Row[];
  /** Like `queryJoin`, but throws if `policy` does not allow the query. */
  queryJoinWithPolicy<Row = Record<string, unknown>>(
    alias: string,
    query: SiltQuery,
    policy: SearchPolicy,
    selectSql: string,
    extraParams?: unknown[],
  ): Row[];
}

export function buildHitsJoinSql(selectSql: string, options?: BuildHitsJoinOptions): string;

export function registerWithSqliteWasm(
  db: OfficialSqliteWasmDb,
  silt: SiltWasm,
  options?: RegisterAdapterOptions,
): SiltSqliteAdapter;

export function registerWithSqlJs(
  db: SqlJsDb,
  silt: SiltWasm,
  options?: RegisterAdapterOptions,
): SiltSqliteAdapter;

export function registerWithSqliteSync(
  db: SqliteSyncFunctionDb,
  silt: SiltWasm,
  options?: RegisterAdapterOptions,
): SiltSqliteAdapter;

export function searchAndJoinAsync<Row = Record<string, unknown>>(
  silt: SiltWasm,
  alias: string,
  query: SiltQuery,
  selectSql: string,
  runQuery: (sql: string, params: unknown[], hits: HitRow[]) => Promise<Row[]> | Row[],
  options?: SearchAndJoinOptions,
): Promise<Row[]>;

/** Like `searchAndJoinAsync`, but throws if `policy` does not allow the query. */
export function searchAndJoinWithPolicyAsync<Row = Record<string, unknown>>(
  silt: SiltWasm,
  alias: string,
  query: SiltQuery,
  policy: SearchPolicy,
  selectSql: string,
  runQuery: (sql: string, params: unknown[], hits: HitRow[]) => Promise<Row[]> | Row[],
  options?: SearchAndJoinOptions,
): Promise<Row[]>;
