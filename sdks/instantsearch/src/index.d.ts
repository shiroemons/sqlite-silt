/**
 * TypeScript definitions for `@shiroemons/silt-instantsearch`.
 */

export interface AlgoliaMultipleQueryRequest {
  indexName: string;
  type?: "default" | "facet";
  facet?: string;
  facetName?: string;
  facetQuery?: string;
  maxFacetHits?: number;
  params?: string | Record<string, unknown>;
  [key: string]: unknown;
}

export interface AlgoliaHighlightField {
  value: string;
  matchLevel: "none" | "partial" | "full";
  matchedWords: string[];
  fullyHighlighted?: boolean;
}

export type AlgoliaHighlightNode =
  | AlgoliaHighlightField
  | AlgoliaHighlightNode[]
  | { [key: string]: AlgoliaHighlightNode };

export interface AlgoliaSnippetField {
  value: string;
  matchLevel: "none" | "partial" | "full";
}

export type AlgoliaSnippetNode =
  | AlgoliaSnippetField
  | AlgoliaSnippetNode[]
  | { [key: string]: AlgoliaSnippetNode };

export interface AlgoliaMatchedGeoLocation {
  lat: number;
  lng: number;
  distance: number;
}

export interface AlgoliaRankingInfo {
  nbTypos: number;
  firstMatchedWord: number;
  nbExactWords: number;
  words: number;
  filters: number;
  promoted: boolean;
  score: number;
  geoDistance?: number;
  geoPrecision?: number;
  matchedGeoLocation?: AlgoliaMatchedGeoLocation;
}

export interface AlgoliaHit {
  objectID: string;
  id: number;
  _score: number;
  _pinned: boolean;
  _highlightResult?: Record<string, AlgoliaHighlightNode>;
  _snippetResult?: Record<string, AlgoliaSnippetNode>;
  _rankingInfo?: AlgoliaRankingInfo;
  [key: string]: unknown;
}

export interface AlgoliaFacetStats {
  min: number;
  max: number;
  avg: number;
  sum: number;
}

export interface AlgoliaRenderingContent {
  facetOrdering?: {
    facets?: { order?: string[] };
    values?: Record<string, { order?: string[]; sortRemainingBy?: "count" | "alpha" }>;
  };
}

export interface AlgoliaSearchResult {
  index: string;
  hits: AlgoliaHit[];
  nbHits: number;
  page: number;
  nbPages: number;
  hitsPerPage: number;
  offset?: number;
  length?: number;
  processingTimeMS: number;
  exhaustiveNbHits: boolean;
  exhaustiveFacetsCount: boolean;
  query: string;
  params: string;
  facets: Record<string, Record<string, number>>;
  facets_stats?: Record<string, AlgoliaFacetStats>;
  ratingFacets?: Record<string, Record<string, number>>;
  renderingContent?: AlgoliaRenderingContent;
  userData?: unknown[];
  appliedRules?: Array<{ objectID: string }>;
  queryID?: string;
  appliedRelevancyStrictness?: number;
}

export interface AlgoliaFacetHit {
  value: string;
  highlighted: string;
  count: number;
}

export interface AlgoliaSearchForFacetValuesResult {
  facetHits: AlgoliaFacetHit[];
  exhaustiveFacetsCount: boolean;
  processingTimeMS: number;
}

export interface InstantSearchClient {
  search(
    requests: AlgoliaMultipleQueryRequest[] | { requests: AlgoliaMultipleQueryRequest[] },
  ): Promise<{ results: Array<AlgoliaSearchResult | AlgoliaSearchForFacetValuesResult> }>;
  searchForFacetValues(
    requests: AlgoliaMultipleQueryRequest[],
  ): Promise<AlgoliaSearchForFacetValuesResult[]>;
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

export interface SiltHttpSearchClientOptions {
  /** Base URL of the `silt serve` HTTP server (e.g., `"http://127.0.0.1:7700"`). */
  url: string;
  /** Optional API key sent via `x-algolia-api-key` when `silt serve --api-key` is enabled. */
  apiKey?: string;
  /** Optional custom HTTP headers sent with every request. */
  headers?: Record<string, string>;
  /**
   * Tells in a search log which requests belong together while someone types, if a request has no
   * `userToken` of its own.
   *
   * By default, this is a random ID in browsers that lasts until the page is loaded again, and nothing on
   * servers. It is not stored. `false` switches it off. Never use the ID of an account.
   */
  userToken?: string | false;
  /** Optional custom `fetch` implementation. */
  fetch?: typeof globalThis.fetch;
}

export interface SiltInProcessSearchClientOptions {
  /** Fallback alias when `indexName` is omitted or not registered verbatim. */
  defaultAlias?: string;
  /** Known alias list (optional hint for `createSiltLocalSearchClient`). */
  aliases?: string[];
  /**
   * Maximum pagination depth (`paginationLimitedTo` parity; defaults to `1000`).
   * Boosts and rules re-rank this many candidates, but never fewer than 500.
   */
  maxTotalWindow?: number;
  /**
   * Limits what the requests of this client may search for, as `silt serve` does with its options.
   *
   * This protects an index only if the client runs where users cannot change it, such as on a server.
   * Leave the key out if there is no policy: `undefined` is an error.
   */
  policy?: SearchPolicy;
  /** Optional post-processor to enrich or reshape each Algolia hit object. */
  transformHit?: (hit: AlgoliaHit, rawSiltHit: Record<string, unknown>) => AlgoliaHit;
  /**
   * Gets a record of every search for your own log, like a line of `silt serve --search-log`.
   *
   * It is called before `search` returns. Searches with `analytics: false`, such as those with which
   * InstantSearch counts facet values, have no record. An error in this function goes to the console, and
   * the search goes on.
   */
  onSearch?: (record: SearchRecord) => void | Promise<void>;
  /**
   * Tells in a search log which requests belong together while someone types, if a request has no
   * `userToken` of its own.
   *
   * By default, this is a random ID in browsers that lasts until the page is loaded again, and nothing on
   * servers. It is not stored. `false` switches it off. Never use the ID of an account.
   */
  userToken?: string | false;
}

/** What is the same in all records of a search log. Keys without a value are left out. */
interface LogRecord {
  /** Time of the record in UTC, such as `2026-12-25T03:55:40.811Z`. */
  time: string;
  /** `WARNING` if the search failed. Cloud Logging reads this key. */
  severity: "INFO" | "WARNING";
  /** Alias of the index. */
  index: string;
  /** The `userToken` of the request, unless it has characters that Algolia does not allow. */
  user_token?: string;
}

/** A search, as `onSearch` gets it. One that failed has only an `error` and what the request says. */
export interface SearchRecord extends LogRecord {
  event: "search";
  /** Searched text as typed, up to 1,024 bytes. */
  query: string;
  /** `query` in the form the index compares, so that spellings that find the same can be counted together. */
  query_normalized?: string;
  /** Connects the search with its events. Needs `clickAnalytics`. */
  query_id?: string;
  total_hits?: number;
  /** External IDs of the first 100 returned hits. */
  hit_ids?: string[];
  offset?: number;
  limit?: number;
  /** All filters of the query in the syntax of `filters`. */
  filters?: string;
  /** `<field>:asc` or `<field>:desc`, separated by commas. */
  sort?: string;
  applied_rules?: string[];
  /** Version of Silt that searched. */
  silt_version?: string;
  /** Always about `0` in Cloudflare Workers, where clocks stand still while code runs. */
  duration_ms?: number;
  error?: string;
  /** The `analyticsTags` of the request. */
  tags?: string[];
}

/** What a user did with the hits or filters of a search. */
export interface SearchEventRecord extends LogRecord {
  event: "click" | "conversion" | "view";
  event_name: string;
  event_subtype?: "addToCart" | "purchase";
  /** The first search that led to this event. */
  query_id?: string;
  /** All searches that led to this event, if there are several. */
  query_ids?: string[];
  object_ids?: string[];
  /** Positions of the objects among all hits, from 1 on. */
  positions?: number[];
  filters?: string;
  value?: number;
  currency?: string;
  /** When it happened by the clock of the client, which can be wrong. */
  client_time?: string;
}

/**
 * Reads the events that `search-insights` and the `insights` option of InstantSearch send to
 * `POST /1/events`, and returns them as records for a search log.
 *
 * Like Algolia, it takes either all events or none, and throws a `TypeError` that tells which one is not
 * valid. `aliases` has the indexes that can have events.
 */
export function parseInsightsEvents(body: unknown, aliases: readonly string[] | ReadonlySet<string>): SearchEventRecord[];

export function parseIndexNameAndSort(
  indexName: string,
  knownAliases?: Set<string>,
): { alias: string; sort: string[] };

export function parseAlgoliaParams(request: AlgoliaMultipleQueryRequest): Record<string, unknown>;

export function translateAlgoliaRequestToSiltQuery(
  request: AlgoliaMultipleQueryRequest,
  context?: {
    indexInfo?: Record<string, unknown>;
    sort?: string[];
    maxTotalWindow?: number;
    /** The policy that enforces the limits of the search, as `infoWithPolicy` returns it. */
    policy?: ResolvedSearchPolicy;
  },
): {
  siltQuery: Record<string, unknown>;
  page: number;
  hitsPerPage: number;
  offsetLength: { offset: number; length: number } | null;
  requestedFacets: string[];
  preTag: string;
  postTag: string;
  rawParams: string;
};

export function formatSiltResponseForAlgolia(
  siltResponse: Record<string, unknown>,
  meta: {
    indexName: string;
    query: string;
    rawParams?: string;
    page: number;
    hitsPerPage: number;
    offsetLength?: { offset: number; length: number } | null;
    maxTotalWindow?: number;
    processingTimeMS: number;
    preTag: string;
    /** With `__ais-highlight__` and `__/ais-highlight__` as tags, highlights and snippets are plain text. Otherwise they are HTML-escaped. */
    postTag?: string;
    requestedFacets?: string[];
    fastFieldBounds?: Record<string, { min: number; max: number }>;
    transformHit?: (hit: AlgoliaHit, rawSiltHit: Record<string, unknown>) => AlgoliaHit;
  },
): AlgoliaSearchResult;

export interface HierarchicalFacetMeta {
  name: string;
  attributes: string[];
  separator: string;
}

export interface HierarchicalBreadcrumbItem {
  label: string;
  value: string;
}

export interface HierarchicalMenuItem {
  label: string;
  value: string;
  count: number;
  isRefined: boolean;
  data: HierarchicalMenuItem[] | null;
}

export interface BuildHierarchicalTreeOptions {
  attributes: string[];
  separator?: string;
  currentPath?: string | null;
  rootPath?: string | null;
  showParentLevel?: boolean;
  limit?: number;
}

export function getHierarchicalFacets(
  indexInfoOrEnvelope: Record<string, unknown> | null | undefined,
): HierarchicalFacetMeta[];

export function getHierarchicalBreadcrumb(
  path: string | null | undefined,
  separator?: string,
): HierarchicalBreadcrumbItem[];

export function buildHierarchicalTree(
  facets: Record<string, unknown>,
  options: BuildHierarchicalTreeOptions,
): HierarchicalMenuItem[];

export function createSiltHttpSearchClient(
  options: SiltHttpSearchClientOptions,
): InstantSearchClient;

export function createSiltWasmSearchClient(
  siltWasmOrSingleIndex: unknown,
  options?: SiltInProcessSearchClientOptions,
): InstantSearchClient;

export function createSiltLocalSearchClient(
  siltClient: unknown,
  options?: SiltInProcessSearchClientOptions,
): InstantSearchClient;
