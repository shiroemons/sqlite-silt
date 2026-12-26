/**
 * TypeScript definitions for `@shiroemons/silt-wasm`.
 */

export {
  SILT_HITS_CTE_SQL,
  SILT_HITS_PARAM_CTE_SQL,
  buildHitsJoinSql,
  registerWithSqlJs,
  registerWithSqliteSync,
  registerWithSqliteWasm,
  searchAndJoinAsync,
  searchAndJoinWithPolicyAsync,
} from "./sqlite.d.ts";

export type {
  BuildHitsJoinOptions,
  OfficialSqliteWasmDb,
  RegisterAdapterOptions,
  SearchAndJoinOptions,
  SiltSqliteAdapter,
  SqlJsDb,
  SqlJsStatement,
  SqliteSyncFunctionDb,
  SqliteSyncStatement,
} from "./sqlite.d.ts";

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

export interface ReloadResponse extends OpenResponse {
  replaced: boolean;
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

export type ByteInput = Uint8Array | ArrayBuffer | ArrayBufferView;

export type WasmInitInput =
  | RequestInfo
  | URL
  | Response
  | BufferSource
  | WebAssembly.Module;

export interface InitSiltWasmOptions {
  /** Override the generated `wasm-bindgen` module (useful for custom bundling or testing). */
  bindings?: unknown;
  /** Re-run initialization even if already initialized. */
  force?: boolean;
}

/** Initializes the `silt-wasm` WebAssembly module asynchronously. */
export function initSiltWasm(
  moduleOrPath?: WasmInitInput,
  options?: InitSiltWasmOptions,
): Promise<void>;

/** Initializes the `silt-wasm` WebAssembly module synchronously (Cloudflare Workers / Node.js). */
export function initSiltWasmSync(
  wasmModule: WebAssembly.Module | BufferSource,
  bindings: unknown,
): void;

/** Returns the `silt-wasm` package version string. */
export function extensionVersion(): string;

/** Multi-index alias registry backed by `silt-wasm`. */
export class SiltWasm {
  constructor(rawRegistry?: unknown);

  openBytes(alias: string, bytes: ByteInput): OpenResponse;
  openBytesWithKey(alias: string, bytes: ByteInput, key: ByteInput): OpenResponse;
  openBytesWithPassphrase(alias: string, bytes: ByteInput, passphrase: string): OpenResponse;
  openUrl(alias: string, url: string | URL, fetchInit?: RequestInit): Promise<OpenResponse>;
  openUrlWithKey(
    alias: string,
    url: string | URL,
    key: ByteInput,
    fetchInit?: RequestInit,
  ): Promise<OpenResponse>;
  openUrlWithPassphrase(
    alias: string,
    url: string | URL,
    passphrase: string,
    fetchInit?: RequestInit,
  ): Promise<OpenResponse>;
  reloadBytes(alias: string, bytes: ByteInput): ReloadResponse;
  reloadBytesWithKey(alias: string, bytes: ByteInput, key: ByteInput): ReloadResponse;
  reloadBytesWithPassphrase(alias: string, bytes: ByteInput, passphrase: string): ReloadResponse;
  reloadUrl(alias: string, url: string | URL, fetchInit?: RequestInit): Promise<ReloadResponse>;
  infoRaw(alias: string): string;
  info(alias: string): InfoResponse;
  infoWithPolicyRaw(alias: string, policyJson: string): string;
  /** Returns what callers under `policy` may know about `alias`. */
  infoWithPolicy(alias: string, policy: SearchPolicy): InfoWithPolicyResponse;
  fastFieldBounds(alias: string): Record<string, { min: number; max: number }>;
  verifyPayload(alias: string): void;
  close(alias: string): boolean;
  has(alias: string): boolean;
  aliases(): string[];
  searchRaw(alias: string, queryJson: string): string;
  search(alias: string, query?: SiltQuery): SearchResponse;
  searchWithPolicyRaw(alias: string, queryJson: string, policyJson: string): string;
  /** Like `search`, but throws if `policy` does not allow the query. */
  searchWithPolicy(alias: string, query: SiltQuery, policy: SearchPolicy): SearchResponse;
  hitsRaw(alias: string, queryJson: string): string;
  hits(alias: string, query?: SiltQuery): HitRow[];
  hitsWithPolicyRaw(alias: string, queryJson: string, policyJson: string): string;
  /** Like `hits`, but throws if `policy` does not allow the query. */
  hitsWithPolicy(alias: string, query: SiltQuery, policy: SearchPolicy): HitRow[];
  free(): void;
}

/** Lightweight single-index client backed by `silt-wasm`. */
export class SiltSingleIndex {
  static fromBytes(bytes: ByteInput): SiltSingleIndex;
  static fromBytesWithKey(bytes: ByteInput, key: ByteInput): SiltSingleIndex;
  static fromBytesWithPassphrase(bytes: ByteInput, passphrase: string): SiltSingleIndex;
  static fromUrl(url: string | URL, fetchInit?: RequestInit): Promise<SiltSingleIndex>;

  readonly isEncrypted: boolean;
  readonly docCount: number;
  readonly termCount: number;

  verifyPayload(): void;
  info(): Record<string, unknown>;
  /** Returns what callers under `policy` may know about the index. */
  infoWithPolicy(policy: SearchPolicy): Record<string, unknown> & { policy: ResolvedSearchPolicy };
  fastFieldBounds(): Record<string, { min: number; max: number }>;
  search(query?: SiltQuery): SearchResponse;
  /** Like `search`, but throws if `policy` does not allow the query. */
  searchWithPolicy(query: SiltQuery, policy: SearchPolicy): SearchResponse;
  hits(query?: SiltQuery): HitRow[];
  /** Like `hits`, but throws if `policy` does not allow the query. */
  hitsWithPolicy(query: SiltQuery, policy: SearchPolicy): HitRow[];
  free(): void;
}
