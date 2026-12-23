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

export interface SiltHttpSearchClientOptions {
  /** Base URL of the `silt serve` HTTP server (e.g., `"http://127.0.0.1:7700"`). */
  url: string;
  /** Optional API key sent via `x-algolia-api-key` when `silt serve --api-key` is enabled. */
  apiKey?: string;
  /** Optional custom HTTP headers sent with every request. */
  headers?: Record<string, string>;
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
  /** Optional post-processor to enrich or reshape each Algolia hit object. */
  transformHit?: (hit: AlgoliaHit, rawSiltHit: Record<string, unknown>) => AlgoliaHit;
}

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
