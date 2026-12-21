/**
 * TypeScript definitions for `@shiroemons/silt`, the thin Node.js SQLite adapter for Silt.
 *
 * Compatible with Node.js 22, 24, and 26 built-in `node:sqlite` (`DatabaseSync` with
 * `{ allowExtension: true }`), Bun's `bun:sqlite`, and `better-sqlite3`.
 */

export interface NumericRange {
  gte?: number;
  gt?: number;
  lte?: number;
  lt?: number;
}

export type FilterPredicate = number[] | string[] | NumericRange;

export type SortOrder = "asc" | "desc";

export type SortSpec = string | { field: string; order: SortOrder };

export interface DiversitySpec {
  field: string;
  max_per_window: number;
  window: number;
}

export interface SiltQuery {
  q?: string;
  filter?: Record<string, FilterPredicate>;
  facets?: string[];
  facet_limit?: number;
  sort?: SortSpec[];
  boost?: Record<string, number>;
  affinity?: Record<string, number>;
  pin?: number[];
  pin_ignore_filters?: boolean;
  exclude?: number[];
  diversity?: DiversitySpec;
  limit?: number;
  offset?: number;
  candidate_limit?: number;
  explain?: boolean;
  attributes_to_retrieve?: string[];
  highlight?: boolean;
  highlight_pre_tag?: string;
  highlight_post_tag?: string;
}

export type MatchKind = "exact" | "prefix" | "typo1" | "typo2" | "synonym";

export interface TermExplain {
  query_term: string;
  matched_term: string;
  match_kind: MatchKind;
  decay: number;
  bm25f: number;
  contribution: number;
}

export interface ScoreExplain {
  text_score: number;
  business_boost: number;
  affinity_boost: number;
  rule_boost: number;
  rule_penalty: number;
  total: number;
  terms: TermExplain[];
}

export interface SearchHit {
  doc_id: number;
  external_id: number;
  score: number;
  pinned: boolean;
  explain?: ScoreExplain;
  fields?: Record<string, unknown>;
  highlights?: Record<string, string>;
}

export interface FacetBucket {
  value: number;
  count: number;
  label?: string;
}

export interface SearchResponse {
  hits: SearchHit[];
  total_hits: number;
  facets: Record<string, FacetBucket[]>;
}

export interface OpenResponse {
  status: string;
  alias: string;
  doc_count: number;
  term_count: number;
  encrypted?: boolean;
  extension_version: string;
}

export interface HierarchicalFacetMeta {
  name: string;
  attributes: string[];
  separator: string;
}

export interface InfoResponse {
  alias: string;
  extension_version: string;
  info: Record<string, unknown> & {
    hierarchical_facets?: HierarchicalFacetMeta[];
  };
}

export interface HitRow {
  rank: number;
  doc_id: number;
  score: number;
  pinned: boolean;
}

/** Minimal prepared statement interface shared by `node:sqlite` and `better-sqlite3`. */
export interface SqliteStatementLike {
  get(...params: unknown[]): unknown;
  all(...params: unknown[]): unknown[];
}

/** Minimal synchronous SQLite database interface shared by `node:sqlite` and `better-sqlite3`. */
export interface SqliteDatabaseLike {
  loadExtension(path: string, entryPoint?: string): void;
  prepare(sql: string): SqliteStatementLike;
}

export interface LoadSiltOptions {
  /** Explicit path to `libsilt.so` / `libsilt.dylib` / `silt.dll`. */
  libraryPath?: string;
  /** Override C entry point symbol (defaults to `"sqlite3_silt_init"`). */
  entryPoint?: string;
}

export const ENTRY_POINT: "sqlite3_silt_init";

/** Returns the platform-specific Silt shared library filename (`libsilt.dylib`, `libsilt.so`, `silt.dll`). */
export function libraryFilename(platform?: NodeJS.Platform): string;

/** Resolves the Silt loadable extension path from explicit arg, `SILT_LIB_PATH`, standard dirs, or local `target/`. */
export function resolveLibraryPath(explicitPath?: string): string;

/** Loads the Silt SQLite extension into `db` and returns a typed `SiltClient`. */
export function loadSilt(db: SqliteDatabaseLike, options?: LoadSiltOptions): SiltClient;

export class SiltClient {
  readonly db: SqliteDatabaseLike;

  constructor(db: SqliteDatabaseLike);

  /** Opens an immutable `.silt` snapshot under `alias` via O(1) `mmap` (or `SILT_KEY` / `SILT_PASSPHRASE`). */
  open(alias: string, indexPath: string): OpenResponse;

  /** Opens an encrypted (`SILTENC\0`) `.silt` snapshot using a 64-char hex 256-bit key (HKDF-SHA256). */
  openEncrypted(alias: string, indexPath: string, keyHex: string): OpenResponse;

  /** Opens an encrypted (`SILTENC\0`) `.silt` snapshot using an Argon2id passphrase. */
  openWithPassphrase(alias: string, indexPath: string, passphrase: string): OpenResponse;

  /** Validates a new `.silt` snapshot and atomically swaps it under `alias` with zero downtime. */
  reload(alias: string, indexPath: string): OpenResponse;

  /** Atomically reloads an encrypted `.silt` snapshot using a 64-char hex 256-bit key (HKDF-SHA256). */
  reloadEncrypted(alias: string, indexPath: string, keyHex: string): OpenResponse;

  /** Atomically reloads an encrypted `.silt` snapshot using an Argon2id passphrase. */
  reloadWithPassphrase(alias: string, indexPath: string, passphrase: string): OpenResponse;

  /** Returns header metadata and section inventory for an open `alias`. */
  info(alias: string): InfoResponse;

  /** Closes an open `alias`, returning `true` if it was loaded. */
  close(alias: string): boolean;

  /** Executes a full JSON search (hits, total_hits, facets, optional explain). */
  search(alias: string, query: SiltQuery): SearchResponse;

  /** Streams ranked rows from the `silt_hits(alias, query_json)` table-valued function. */
  hits(alias: string, query: SiltQuery): HitRow[];

  /**
   * Executes a live hybrid SQL `JOIN` query referencing `silt_hits(?, ?)` as the first two `?`
   * positional parameters, followed by any `extraParams`.
   */
  queryJoin<Row = Record<string, unknown>>(
    alias: string,
    query: SiltQuery,
    sql: string,
    extraParams?: unknown[],
  ): Row[];
}
