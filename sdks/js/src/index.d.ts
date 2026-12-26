/**
 * TypeScript definitions for `@shiroemons/silt`, the thin Node.js SQLite adapter for Silt.
 *
 * Compatible with Node.js 22, 24, and 26 built-in `node:sqlite` (`DatabaseSync` with
 * `{ allowExtension: true }`), Bun's `bun:sqlite`, and `better-sqlite3`.
 */

/** Integers beyond `Number.MAX_SAFE_INTEGER`, which JavaScript rounds, are exact as strings. */
export interface NumericRange {
  gte?: number | string;
  gt?: number | string;
  lte?: number | string;
  lt?: number | string;
  ne?: number | string;
}

export type FilterPredicate = number[] | string[] | NumericRange;

export type FilterExpr =
  | { op: "and" | "or"; filters: FilterExpr[] }
  | { op: "not"; filter: FilterExpr }
  | { op: "facet"; field: string; value: number | string }
  | {
      op: "numeric";
      field: string;
      cmp: "eq" | "ne" | "gt" | "gte" | "lt" | "lte";
      value: number | string;
    }
  | { op: "numeric_range"; field: string; gte: number | string; lte: number | string };

export interface OptionalFilterClause {
  field: string;
  value: number | string;
  score?: number;
  negate?: boolean;
}

export interface OptionalFilterGroup {
  filters: OptionalFilterClause[];
}

export type SortOrder = "asc" | "desc";

export type SortSpec = string | { field: string; order: SortOrder };

export interface DiversitySpec {
  field: string;
  max_per_window: number;
  window: number;
}

export type DistinctSpec =
  | boolean
  | number
  | { field?: string; max_per_group: number };

export type RatingFacetSpec = string | { field: string; max?: number };

export type TypoToleranceMode = boolean | "min" | "strict";
export type QueryType = "prefixLast" | "prefixAll" | "prefixNone";
export type RemoveWordsIfNoResults = "none" | "lastWords" | "firstWords" | "allOptional";
export type FacetSortOrder = "count" | "alpha";
export type LanguageOption = boolean | string[] | string;
export type GeoPointInput = string | { lat: number; lng: number };
export type AroundRadiusInput = number | "all";
export type AroundPrecisionInput = number | Array<{ from: number; value: number }>;

export interface SiltQuery {
  q?: string;
  filter?: Record<string, FilterPredicate>;
  filter_expr?: FilterExpr;
  filters?: string;
  optional_filters?: OptionalFilterGroup[];
  sum_or_filters_scores?: boolean;
  facets?: string[];
  facet_stats?: string[];
  facet_limit?: number;
  facet_query?: string;
  sort_facet_values_by?: FacetSortOrder;
  rating_facets?: RatingFacetSpec[];
  sort?: SortSpec[];
  boost?: Record<string, number>;
  affinity?: Record<string, number>;
  pin?: number[];
  pin_ignore_filters?: boolean;
  exclude?: number[];
  diversity?: DiversitySpec;
  distinct?: DistinctSpec;
  attribute_for_distinct?: string;
  limit?: number;
  offset?: number;
  candidate_limit?: number;
  explain?: boolean;
  attributes_to_retrieve?: string[];
  attributes_to_highlight?: string[];
  highlight?: boolean;
  highlight_pre_tag?: string;
  highlight_post_tag?: string;
  attributes_to_snippet?: string[];
  snippet_ellipsis_text?: string;
  restrict_searchable_attributes?: string[];
  typo_tolerance?: TypoToleranceMode;
  min_word_size_for_1_typo?: number;
  min_word_size_for_2_typos?: number;
  disable_typo_tolerance_on_attributes?: string[];
  query_type?: QueryType;
  match_all_terms?: boolean;
  remove_words_if_no_results?: RemoveWordsIfNoResults;
  optional_words?: string[];
  enable_synonyms?: boolean;
  enable_rules?: boolean;
  rule_contexts?: string[];
  get_ranking_info?: boolean;
  click_analytics?: boolean;
  /** Adds `log_record` to the response. */
  log_record?: boolean;
  around_lat_lng?: GeoPointInput;
  around_radius?: AroundRadiusInput;
  around_precision?: AroundPrecisionInput;
  minimum_around_radius?: number;
  inside_bounding_box?: number[][] | number[];
  inside_polygon?: number[][] | number[];
  advanced_syntax?: boolean;
  relevancy_strictness?: number;
  remove_stop_words?: LanguageOption;
  ignore_plurals?: LanguageOption;
  query_languages?: string[];
}

/** Limits and permissions of a search policy. */
export interface SearchPolicyLimits {
  max_query_bytes: number;
  max_query_tokens: number;
  max_limit: number;
  max_offset: number;
  max_total_window: number;
  max_candidate_limit: number;
  max_facet_limit: number;
  max_facets: number;
  max_filters: number;
  max_filter_values: number;
  max_pin_ids: number;
  max_exclude_ids: number;
  max_sorts: number;
  max_boosts: number;
  max_polygon_vertices: number;
  allow_empty_query: boolean;
  allow_explain: boolean;
  allow_custom_highlight_tags: boolean;
}

/** Attributes that callers under a search policy may see and use. */
export interface SearchPolicyAttributes {
  /** The only attributes that hits contain and that queries may name. */
  allowed_attributes?: string[];
  /** Attributes that queries may name as well, although hits leave them out. None may be secret. */
  allowed_query_attributes?: string[];
}

/**
 * What callers may search for (`docs/configuration.md`). What it leaves out comes from its `preset`.
 *
 * A value that is `null` or `undefined` is an error, because it would lift a limit by mistake.
 */
export interface SearchPolicy extends Partial<SearchPolicyLimits>, SearchPolicyAttributes {
  /**
   * `"default"` limits the work of a query. `"strict-public"` is for public endpoints, and needs
   * `allowed_attributes` or `allow_all_attributes`.
   */
  preset?: "default" | "strict-public";
  /** Confirms that every attribute of the index is public. */
  allow_all_attributes?: true;
}

/** A search policy with a value for every limit, as `infoWithPolicy` returns it. */
export interface ResolvedSearchPolicy extends SearchPolicyLimits, SearchPolicyAttributes {}

export type MatchKind = "exact" | "spacing" | "prefix" | "infix" | "typo1" | "typo2" | "synonym";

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
  optional_filter_boost?: number;
  rule_boost: number;
  rule_penalty: number;
  total: number;
  terms: TermExplain[];
}

export interface MatchedGeoLocation {
  lat: number;
  lng: number;
  distance: number;
}

export interface RankingInfo {
  nbTypos: number;
  firstMatchedWord: number;
  nbExactWords: number;
  words: number;
  filters: number;
  promoted: boolean;
  score: number;
  geoDistance?: number;
  geoPrecision?: number;
  matchedGeoLocation?: MatchedGeoLocation;
}

export interface FacetStats {
  min: number;
  max: number;
  avg: number;
  sum: number;
}

export interface SearchHit {
  doc_id: number;
  external_id: number;
  /** Exact decimal ID when external_id is outside JavaScript's safe integer range. */
  external_id_str?: string;
  score: number;
  pinned: boolean;
  explain?: ScoreExplain;
  ranking_info?: RankingInfo;
  fields?: Record<string, unknown>;
  highlights?: Record<string, string>;
  highlight_result?: Record<string, unknown>;
  snippet_result?: Record<string, unknown>;
}

export interface FacetBucket {
  value: number;
  count: number;
  label?: string;
}

/** Description of one search for a search log. Every key always has the same type. */
export interface SearchLogRecord {
  event: "search";
  /** Searched text as typed, up to 1,024 bytes. */
  query: string;
  /** `query` in the form the index compares, so that spellings that find the same can be counted together. */
  query_normalized: string;
  query_id?: string;
  /** Left out if the search failed. */
  total_hits?: number;
  /** External IDs of the first 100 returned hits. */
  hit_ids?: string[];
  offset: number;
  limit: number;
  /** All filters of the query in the syntax of `filters`. */
  filters?: string;
  /** `<field>:asc` or `<field>:desc`, separated by commas. */
  sort?: string;
  applied_rules?: string[];
  /** Version of Silt that searched. */
  silt_version?: string;
}

export interface SearchResponse {
  hits: SearchHit[];
  total_hits: number;
  facets: Record<string, FacetBucket[]>;
  facets_stats?: Record<string, FacetStats>;
  rating_facets?: Record<string, FacetBucket[]>;
  rendering_content?: Record<string, unknown>;
  user_data?: unknown[];
  applied_rules?: string[];
  query_id?: string;
  applied_relevancy_strictness?: number;
  log_record?: SearchLogRecord;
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
    fast_fields?: string[];
    has_geo?: boolean;
    has_positions?: boolean;
    has_kana_infix?: boolean;
    has_ascii_infix?: boolean;
    has_kanji_infix?: boolean;
  };
}

/** What callers under a policy may know about an index. */
export interface InfoWithPolicyResponse extends InfoResponse {
  policy: ResolvedSearchPolicy;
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

  /** Returns what callers under `policy` may know about `alias`. */
  infoWithPolicy(alias: string, policy: SearchPolicy): InfoWithPolicyResponse;

  /** Closes an open `alias`, returning `true` if it was loaded. */
  close(alias: string): boolean;

  /** Executes a full JSON search (hits, total_hits, facets, optional explain). */
  search(alias: string, query: SiltQuery): SearchResponse;

  /** Like `search`, but throws if `policy` does not allow the query. */
  searchWithPolicy(alias: string, query: SiltQuery, policy: SearchPolicy): SearchResponse;

  /** Streams ranked rows from the `silt_hits(alias, query_json)` table-valued function. */
  hits(alias: string, query: SiltQuery): HitRow[];

  /** Like `hits`, but throws if `policy` does not allow the query. */
  hitsWithPolicy(alias: string, query: SiltQuery, policy: SearchPolicy): HitRow[];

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

  /**
   * Like `queryJoin`, but throws if `policy` does not allow the query.
   *
   * `sql` has to contain `silt_hits(?, ?, ?)`. The first three `?` placeholders must correspond to
   * `(alias, query_json, policy_json)`.
   */
  queryJoinWithPolicy<Row = Record<string, unknown>>(
    alias: string,
    query: SiltQuery,
    policy: SearchPolicy,
    sql: string,
    extraParams?: unknown[],
  ): Row[];
}
