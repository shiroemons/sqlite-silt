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
  };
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
  fastFieldBounds(alias: string): Record<string, { min: number; max: number }>;
  verifyPayload(alias: string): void;
  close(alias: string): boolean;
  has(alias: string): boolean;
  aliases(): string[];
  searchRaw(alias: string, queryJson: string): string;
  search(alias: string, query?: SiltQuery): SearchResponse;
  hitsRaw(alias: string, queryJson: string): string;
  hits(alias: string, query?: SiltQuery): HitRow[];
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
  fastFieldBounds(): Record<string, { min: number; max: number }>;
  search(query?: SiltQuery): SearchResponse;
  hits(query?: SiltQuery): HitRow[];
  free(): void;
}
