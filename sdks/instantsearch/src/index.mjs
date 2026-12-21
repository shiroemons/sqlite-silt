/**
 * Zero-dependency Algolia InstantSearch searchClient adapters for Silt.
 *
 * Compatible with InstantSearch.js v4, React InstantSearch v7, Vue InstantSearch v4,
 * and Angular InstantSearch. Works with:
 * - `createSiltHttpSearchClient`  -> `silt serve` HTTP API (Algolia multi-search endpoint)
 * - `createSiltWasmSearchClient`  -> `@shiroemons/silt-wasm` (100% client-side in browser/Workers)
 * - `createSiltLocalSearchClient` -> `@shiroemons/silt` (native SQLite extension for SSR/Node/Bun)
 */

const DEFAULT_HITS_PER_PAGE = 20;
const DEFAULT_MAX_VALUES_PER_FACET = 20;

/**
 * Normalizes the input to `search(requests)` across InstantSearch v4 (`Array`) and v5 (`{ requests }`).
 * @param {unknown} requestsOrEnvelope
 * @returns {Array<Record<string, any>>}
 */
function normalizeRequestsArray(requestsOrEnvelope) {
  if (Array.isArray(requestsOrEnvelope)) {
    return requestsOrEnvelope;
  }
  if (
    requestsOrEnvelope &&
    typeof requestsOrEnvelope === "object" &&
    Array.isArray(/** @type {any} */ (requestsOrEnvelope).requests)
  ) {
    return /** @type {any} */ (requestsOrEnvelope).requests;
  }
  throw new TypeError("InstantSearch search(requests) expected an array of queries");
}

/**
 * Splits a virtual-replica `indexName` such as `"places:population:desc"` into
 * `{ alias: "places", sort: ["population:desc"] }`.
 *
 * @param {string} indexName
 * @param {Set<string>} [knownAliases]
 * @returns {{ alias: string; sort: string[] }}
 */
export function parseIndexNameAndSort(indexName, knownAliases) {
  if (knownAliases && knownAliases.has(indexName)) {
    return { alias: indexName, sort: [] };
  }
  const lastColon = indexName.lastIndexOf(":");
  if (lastColon > 0) {
    const dir = indexName.slice(lastColon + 1).toLowerCase();
    if (dir === "asc" || dir === "desc") {
      const rest = indexName.slice(0, lastColon);
      const fieldColon = rest.lastIndexOf(":");
      if (fieldColon > 0) {
        const alias = rest.slice(0, fieldColon);
        const field = rest.slice(fieldColon + 1).trim();
        if (alias && field) {
          return { alias, sort: [`${field}:${dir}`] };
        }
      }
    }
  }
  return { alias: indexName, sort: [] };
}

/**
 * Parses an InstantSearch request's `params` (URL-encoded string, object, or flattened v5 request)
 * into a single plain parameter object.
 *
 * @param {Record<string, any>} request
 * @returns {Record<string, any>}
 */
export function parseAlgoliaParams(request) {
  /** @type {Record<string, any>} */
  const merged = {};
  for (const [k, v] of Object.entries(request ?? {})) {
    if (k !== "indexName" && k !== "params") {
      merged[k] = v;
    }
  }

  const rawParams = request?.params;
  if (typeof rawParams === "string") {
    const sp = new URLSearchParams(rawParams);
    for (const [k, rawVal] of sp.entries()) {
      if (rawVal.startsWith("[") || rawVal.startsWith("{")) {
        try {
          merged[k] = JSON.parse(rawVal);
          continue;
        } catch {
          // Fall through as raw string
        }
      }
      if (rawVal === "true") {
        merged[k] = true;
      } else if (rawVal === "false") {
        merged[k] = false;
      } else {
        merged[k] = rawVal;
      }
    }
  } else if (rawParams && typeof rawParams === "object") {
    Object.assign(merged, rawParams);
  }

  return merged;
}

/**
 * Flattens nested Algolia filter strings/arrays into a flat string list.
 * @param {unknown} raw
 * @param {string[]} out
 */
function collectFilterStrings(raw, out) {
  if (typeof raw === "string") {
    out.push(raw);
  } else if (Array.isArray(raw)) {
    for (const item of raw) {
      collectFilterStrings(item, out);
    }
  }
}

/**
 * Strips matching single or double quotes around a facet filter value.
 * @param {string} val
 * @returns {string}
 */
function unquote(val) {
  if (
    val.length >= 2 &&
    ((val.startsWith('"') && val.endsWith('"')) || (val.startsWith("'") && val.endsWith("'")))
  ) {
    return val.slice(1, -1);
  }
  return val;
}

/**
 * Parses Algolia `facets` parameter into an array of facet attribute names.
 * @param {unknown} rawFacets
 * @returns {string[]}
 */
function parseRequestedFacets(rawFacets) {
  if (Array.isArray(rawFacets)) {
    return rawFacets.map(String).filter(Boolean);
  }
  if (typeof rawFacets === "string" && rawFacets.trim()) {
    return rawFacets
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
  }
  return [];
}

/**
 * Translates an Algolia InstantSearch single query request into a Silt `Query` object.
 *
 * @param {Record<string, any>} request
 * @param {{
 *   indexInfo?: Record<string, any>;
 *   sort?: string[];
 * }} [context={}]
 * @returns {{
 *   siltQuery: Record<string, any>;
 *   page: number;
 *   hitsPerPage: number;
 *   requestedFacets: string[];
 *   preTag: string;
 *   postTag: string;
 *   rawParams: string;
 * }}
 */
export function translateAlgoliaRequestToSiltQuery(request, context = {}) {
  const params = parseAlgoliaParams(request);
  const rawParams = typeof request?.params === "string" ? request.params : "";
  const indexInfo = context.indexInfo ?? {};

  const queryText = params.query != null ? String(params.query) : "";
  const page = Math.max(0, Number.parseInt(String(params.page ?? 0), 10) || 0);
  const parsedHpp = Number.parseInt(String(params.hitsPerPage ?? DEFAULT_HITS_PER_PAGE), 10);
  const hitsPerPage = Number.isNaN(parsedHpp) ? DEFAULT_HITS_PER_PAGE : Math.max(0, parsedHpp);
  const maxValuesPerFacet =
    Number.parseInt(String(params.maxValuesPerFacet ?? DEFAULT_MAX_VALUES_PER_FACET), 10) ||
    DEFAULT_MAX_VALUES_PER_FACET;
  const preTag = params.highlightPreTag != null ? String(params.highlightPreTag) : "<em>";
  const postTag = params.highlightPostTag != null ? String(params.highlightPostTag) : "</em>";

  const facetFieldsList = Array.isArray(indexInfo.facet_fields)
    ? indexInfo.facet_fields.map((f) => String(f.name))
    : null;
  const facetFieldSet = facetFieldsList ? new Set(facetFieldsList) : null;
  const stringFacetSet = new Set(
    indexInfo.facet_dictionaries && typeof indexInfo.facet_dictionaries === "object"
      ? Object.keys(indexInfo.facet_dictionaries)
      : [],
  );

  const requestedFacets = parseRequestedFacets(params.facets);
  let siltFacets;
  if (requestedFacets.includes("*")) {
    siltFacets = facetFieldsList ?? [];
  } else if (facetFieldSet) {
    siltFacets = requestedFacets.filter((f) => facetFieldSet.has(f));
  } else {
    siltFacets = requestedFacets;
  }

  /** @type {Record<string, any>} */
  const filter = {};

  // Translate `facetFilters`
  if (params.facetFilters != null) {
    /** @type {string[]} */
    const exprs = [];
    collectFilterStrings(params.facetFilters, exprs);
    for (const rawExpr of exprs) {
      const expr = rawExpr.trim();
      if (!expr || expr.startsWith("-")) continue;
      const colonIdx = expr.indexOf(":");
      if (colonIdx <= 0) continue;
      const field = expr.slice(0, colonIdx).trim();
      const val = unquote(expr.slice(colonIdx + 1).trim());
      if (!field || !val) continue;

      const isStringFacet = stringFacetSet.has(field);
      const maybeInt = !isStringFacet && /^-?\d+$/.test(val) ? Number.parseInt(val, 10) : null;
      if (maybeInt !== null && Number.isSafeInteger(maybeInt)) {
        const list = Array.isArray(filter[field]) ? filter[field] : [];
        if (!list.includes(maybeInt)) list.push(maybeInt);
        filter[field] = list;
      } else {
        const list = Array.isArray(filter[field]) ? filter[field] : [];
        if (!list.includes(val)) list.push(val);
        filter[field] = list;
      }
    }
  }

  // Translate `numericFilters`
  if (params.numericFilters != null) {
    /** @type {string[]} */
    const exprs = [];
    collectFilterStrings(params.numericFilters, exprs);
    for (const rawExpr of exprs) {
      const expr = rawExpr.trim();
      if (!expr) continue;

      // Algolia range syntax: `field:min to max`
      const rangeMatch = /^([^:]+):\s*(-?\d+(?:\.\d+)?)\s+to\s+(-?\d+(?:\.\d+)?)$/i.exec(expr);
      if (rangeMatch) {
        const field = rangeMatch[1].trim();
        const lo = Number(rangeMatch[2]);
        const hi = Number(rangeMatch[3]);
        const cur = filter[field] && !Array.isArray(filter[field]) ? filter[field] : {};
        cur.gte = cur.gte != null ? Math.max(cur.gte, lo) : lo;
        cur.lte = cur.lte != null ? Math.min(cur.lte, hi) : hi;
        filter[field] = cur;
        continue;
      }

      const opMatch = /^([^<>!=]+?)\s*(>=|<=|!=|=|>|<)\s*(-?\d+(?:\.\d+)?)$/.exec(expr);
      if (opMatch) {
        const field = opMatch[1].trim();
        const op = opMatch[2];
        const num = Number(opMatch[3]);
        if (!Number.isFinite(num)) continue;
        const cur = filter[field] && !Array.isArray(filter[field]) ? filter[field] : {};
        if (op === ">=") cur.gte = cur.gte != null ? Math.max(cur.gte, num) : num;
        else if (op === ">") cur.gt = cur.gt != null ? Math.max(cur.gt, num) : num;
        else if (op === "<=") cur.lte = cur.lte != null ? Math.min(cur.lte, num) : num;
        else if (op === "<") cur.lt = cur.lt != null ? Math.min(cur.lt, num) : num;
        else if (op === "=") {
          cur.gte = cur.gte != null ? Math.max(cur.gte, num) : num;
          cur.lte = cur.lte != null ? Math.min(cur.lte, num) : num;
        }
        filter[field] = cur;
      }
    }
  }

  /** @type {Record<string, any>} */
  const siltQuery = {
    q: queryText,
    limit: hitsPerPage,
    offset: page * hitsPerPage,
    facets: siltFacets,
    facet_limit: maxValuesPerFacet,
  };

  if (Object.keys(filter).length > 0) {
    siltQuery.filter = filter;
  }

  if (Array.isArray(context.sort) && context.sort.length > 0) {
    siltQuery.sort = context.sort;
  }

  const hasStored =
    !Array.isArray(indexInfo.stored_fields) || indexInfo.stored_fields.length > 0;
  if (hasStored) {
    if (Array.isArray(params.attributesToRetrieve) && params.attributesToRetrieve.length > 0) {
      siltQuery.attributes_to_retrieve = params.attributesToRetrieve.map(String);
    } else {
      siltQuery.attributes_to_retrieve = ["*"];
    }
    if (queryText.trim().length > 0) {
      siltQuery.highlight = true;
      siltQuery.highlight_pre_tag = preTag;
      siltQuery.highlight_post_tag = postTag;
    }
  }

  return {
    siltQuery,
    page,
    hitsPerPage,
    requestedFacets,
    preTag,
    postTag,
    rawParams,
  };
}

/**
 * Formats a Silt `SearchResponse` into an Algolia InstantSearch single-index result object.
 *
 * @param {Record<string, any>} siltResponse
 * @param {{
 *   indexName: string;
 *   query: string;
 *   rawParams?: string;
 *   page: number;
 *   hitsPerPage: number;
 *   processingTimeMS: number;
 *   preTag: string;
 *   requestedFacets?: string[];
 *   fastFieldBounds?: Record<string, { min: number; max: number }>;
 *   transformHit?: (hit: Record<string, any>, rawSiltHit: Record<string, any>) => Record<string, any>;
 * }} meta
 * @returns {Record<string, any>}
 */
export function formatSiltResponseForAlgolia(siltResponse, meta) {
  const queryWords = meta.query.trim() ? meta.query.trim().split(/\s+/) : [];
  const rawHits = Array.isArray(siltResponse?.hits) ? siltResponse.hits : [];

  const hits = rawHits.map((hit) => {
    /** @type {Record<string, any>} */
    const out = {
      objectID: String(hit.external_id),
      id: hit.external_id,
    };

    /** @type {Record<string, any>} */
    const highlightResult = {};
    const fields = hit.fields && typeof hit.fields === "object" ? hit.fields : null;
    const highlights = hit.highlights && typeof hit.highlights === "object" ? hit.highlights : null;

    if (fields) {
      for (const [key, val] of Object.entries(fields)) {
        out[key] = val;
        if (typeof val === "string") {
          const hlVal = typeof highlights?.[key] === "string" ? highlights[key] : val;
          const matched = Boolean(meta.preTag) && hlVal.includes(meta.preTag);
          highlightResult[key] = {
            value: hlVal,
            matchLevel: matched ? "full" : "none",
            matchedWords: matched ? queryWords : [],
          };
        }
      }
    }

    out._score = hit.score;
    out._pinned = Boolean(hit.pinned);
    if (Object.keys(highlightResult).length > 0) {
      out._highlightResult = highlightResult;
    }

    return typeof meta.transformHit === "function" ? meta.transformHit(out, hit) : out;
  });

  /** @type {Record<string, Record<string, number>>} */
  const facets = {};
  if (siltResponse?.facets && typeof siltResponse.facets === "object") {
    for (const [facetName, buckets] of Object.entries(siltResponse.facets)) {
      if (!Array.isArray(buckets)) continue;
      /** @type {Record<string, number>} */
      const map = {};
      for (const bucket of buckets) {
        const key = bucket.label != null ? String(bucket.label) : String(bucket.value);
        map[key] = Number(bucket.count);
      }
      facets[facetName] = map;
    }
  }

  const nbHits = Number(siltResponse?.total_hits ?? 0);
  const nbPages = meta.hitsPerPage > 0 ? Math.ceil(nbHits / meta.hitsPerPage) : 0;

  /** @type {Record<string, any>} */
  const result = {
    index: meta.indexName,
    hits,
    nbHits,
    page: meta.page,
    nbPages,
    hitsPerPage: meta.hitsPerPage,
    processingTimeMS: Math.max(0, Math.round(meta.processingTimeMS)),
    exhaustiveNbHits: true,
    exhaustiveFacetsCount: true,
    query: meta.query,
    params: meta.rawParams ?? "",
    facets,
  };

  if (meta.fastFieldBounds && typeof meta.fastFieldBounds === "object") {
    const requested = meta.requestedFacets ?? [];
    const wantsAll = requested.includes("*");
    /** @type {Record<string, { min: number; max: number; avg: number; sum: number }>} */
    const facetsStats = {};
    for (const [field, bounds] of Object.entries(meta.fastFieldBounds)) {
      if (wantsAll || requested.includes(field)) {
        facetsStats[field] = {
          min: bounds.min,
          max: bounds.max,
          avg: (bounds.min + bounds.max) * 0.5,
          sum: 0,
        };
      }
    }
    if (Object.keys(facetsStats).length > 0) {
      result.facets_stats = facetsStats;
    }
  }

  return result;
}

/**
 * Highlights a facet value label matching `facetQuery` using NFKC + lowercase + Katakana-to-Hiragana
 * folding mapped back onto original UTF-16 character spans.
 * @param {string} label
 * @param {string} facetQuery
 * @param {string} preTag
 * @param {string} postTag
 * @returns {string}
 */
function highlightFacetValue(label, facetQuery, preTag, postTag) {
  const normQ = normalizeJapaneseFacetText(facetQuery.trim());
  if (!label || !normQ) return label;

  let normStr = "";
  /** @type {Array<[number, number]>} */
  const normToOrig = [];

  const units = [];
  for (let i = 0; i < label.length; ) {
    const cp = label.codePointAt(i);
    const len = cp > 0xffff ? 2 : 1;
    units.push({ start: i, end: i + len, ch: label.slice(i, i + len) });
    i += len;
  }

  for (let i = 0; i < units.length; ) {
    const clusterStart = units[i].start;
    let clusterEnd = units[i].end;
    i += 1;
    while (i < units.length && /^[\p{Mn}\uFF9E\uFF9F]$/u.test(units[i].ch)) {
      clusterEnd = units[i].end;
      i += 1;
    }
    const piece = normalizeJapaneseFacetText(label.slice(clusterStart, clusterEnd));
    for (let j = 0; j < piece.length; j += 1) {
      normStr += piece[j];
      normToOrig.push([clusterStart, clusterEnd]);
    }
  }

  /** @type {Array<[number, number]>} */
  const spans = [];
  let searchFrom = 0;
  while (searchFrom < normStr.length) {
    const idx = normStr.indexOf(normQ, searchFrom);
    if (idx < 0) break;
    const startSpan = normToOrig[idx];
    const endSpan = normToOrig[idx + normQ.length - 1];
    if (startSpan && endSpan && startSpan[0] < endSpan[1]) {
      spans.push([startSpan[0], endSpan[1]]);
    }
    searchFrom = idx + 1;
  }

  if (spans.length === 0) return label;
  spans.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
  /** @type {Array<[number, number]>} */
  const merged = [];
  for (const [start, end] of spans) {
    const last = merged[merged.length - 1];
    if (last && start <= last[1]) {
      if (end > last[1]) last[1] = end;
    } else {
      merged.push([start, end]);
    }
  }

  let out = "";
  let cursor = 0;
  for (const [start, end] of merged) {
    out += label.slice(cursor, start) + preTag + label.slice(start, end) + postTag;
    cursor = end;
  }
  out += label.slice(cursor);
  return out;
}

/**
 * Normalizes Katakana to Hiragana + NFKC + lowercase for client-side facet value search.
 * @param {string} input
 * @returns {string}
 */
function normalizeJapaneseFacetText(input) {
  return input
    .normalize("NFKC")
    .toLowerCase()
    .replace(/[\u30a1-\u30f6]/g, (ch) => String.fromCharCode(ch.charCodeAt(0) - 0x60));
}

/**
 * Creates an Algolia InstantSearch `searchClient` backed by a `silt serve` HTTP server.
 *
 * Uses Algolia's multi-search endpoint (single HTTP round-trip for disjunctive facet batches) and
 * `POST /1/indexes/:indexName/facets/:facetName/query`.
 *
 * @param {{
 *   url: string;
 *   apiKey?: string;
 *   headers?: Record<string, string>;
 *   fetch?: typeof globalThis.fetch;
 * }} options
 * @returns {import("./index.d.ts").InstantSearchClient}
 */
export function createSiltHttpSearchClient(options) {
  if (!options || typeof options.url !== "string" || !options.url.trim()) {
    throw new TypeError("createSiltHttpSearchClient requires `{ url }` pointing to `silt serve`");
  }
  const baseUrl = options.url.replace(/\/+$/, "");
  const fetchImpl = options.fetch ?? globalThis.fetch;
  if (typeof fetchImpl !== "function") {
    throw new TypeError("No `fetch` implementation available; pass `{ fetch }` explicitly");
  }
  const extraHeaders = {
    ...(options.apiKey ? { "x-algolia-api-key": options.apiKey } : {}),
    ...(options.headers ?? {}),
  };

  return {
    async search(requestsOrEnvelope) {
      const requests = normalizeRequestsArray(requestsOrEnvelope);
      const res = await fetchImpl(`${baseUrl}/1/indexes/*/queries`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          ...extraHeaders,
        },
        body: JSON.stringify({ requests }),
      });
      if (!res.ok) {
        const text = await res.text().catch(() => "");
        throw new Error(`Silt InstantSearch HTTP error (${res.status}): ${text}`);
      }
      return res.json();
    },

    async searchForFacetValues(requests) {
      const list = normalizeRequestsArray(requests);
      return Promise.all(
        list.map(async (req) => {
          const indexName = encodeURIComponent(String(req.indexName ?? ""));
          const params = parseAlgoliaParams(req);
          const facetName = encodeURIComponent(String(params.facetName ?? req.facetName ?? ""));
          const res = await fetchImpl(
            `${baseUrl}/1/indexes/${indexName}/facets/${facetName}/query`,
            {
              method: "POST",
              headers: {
                "Content-Type": "application/json",
                ...extraHeaders,
              },
              body: JSON.stringify(params),
            },
          );
          if (!res.ok) {
            const text = await res.text().catch(() => "");
            throw new Error(`Silt searchForFacetValues HTTP error (${res.status}): ${text}`);
          }
          return res.json();
        }),
      );
    },
  };
}

/**
 * Shared local/in-memory InstantSearch client implementation used by both `silt-wasm` and
 * native `@shiroemons/silt` (`SiltClient`).
 *
 * @param {{
 *   aliases: () => string[];
 *   info: (alias: string) => Record<string, any>;
 *   fastFieldBounds?: (alias: string) => Record<string, { min: number; max: number }>;
 *   search: (alias: string, query: Record<string, any>) => Record<string, any>;
 * }} driver
 * @param {{
 *   defaultAlias?: string;
 *   transformHit?: (hit: Record<string, any>, rawSiltHit: Record<string, any>) => Record<string, any>;
 * }} [options={}]
 * @returns {import("./index.d.ts").InstantSearchClient}
 */
function createInProcessSearchClient(driver, options = {}) {
  const now = () => (typeof performance !== "undefined" ? performance.now() : Date.now());

  return {
    async search(requestsOrEnvelope) {
      const requests = normalizeRequestsArray(requestsOrEnvelope);
      const knownAliases = new Set(driver.aliases());

      const results = requests.map((req) => {
        const rawIndexName = String(req.indexName ?? options.defaultAlias ?? "default");
        const { alias: parsedAlias, sort } = parseIndexNameAndSort(rawIndexName, knownAliases);
        const alias = knownAliases.has(parsedAlias)
          ? parsedAlias
          : (options.defaultAlias ?? parsedAlias);

        const rawInfo = driver.info(alias);
        const indexInfo = rawInfo?.info && typeof rawInfo.info === "object" ? rawInfo.info : rawInfo;
        const translated = translateAlgoliaRequestToSiltQuery(req, { indexInfo, sort });

        const t0 = now();
        const siltResp = driver.search(alias, translated.siltQuery);
        const elapsedMs = now() - t0;

        let fastFieldBounds;
        if (typeof driver.fastFieldBounds === "function") {
          try {
            fastFieldBounds = driver.fastFieldBounds(alias);
          } catch {
            fastFieldBounds = undefined;
          }
        }

        return formatSiltResponseForAlgolia(siltResp, {
          indexName: rawIndexName,
          query: translated.siltQuery.q,
          rawParams: translated.rawParams,
          page: translated.page,
          hitsPerPage: translated.hitsPerPage,
          processingTimeMS: elapsedMs,
          preTag: translated.preTag,
          requestedFacets: translated.requestedFacets,
          fastFieldBounds,
          transformHit: options.transformHit,
        });
      });

      return { results };
    },

    async searchForFacetValues(requests) {
      const list = normalizeRequestsArray(requests);
      const knownAliases = new Set(driver.aliases());

      return list.map((req) => {
        const rawIndexName = String(req.indexName ?? options.defaultAlias ?? "default");
        const { alias: parsedAlias } = parseIndexNameAndSort(rawIndexName, knownAliases);
        const alias = knownAliases.has(parsedAlias)
          ? parsedAlias
          : (options.defaultAlias ?? parsedAlias);

        const params = parseAlgoliaParams(req);
        const facetName = String(params.facetName ?? req.facetName ?? "");
        const facetQuery = String(params.facetQuery ?? "");
        const maxFacetHits = Math.max(1, Number.parseInt(String(params.maxFacetHits ?? 10), 10) || 10);
        const preTag = params.highlightPreTag != null ? String(params.highlightPreTag) : "<em>";
        const postTag = params.highlightPostTag != null ? String(params.highlightPostTag) : "</em>";

        const rawInfo = driver.info(alias);
        const indexInfo = rawInfo?.info && typeof rawInfo.info === "object" ? rawInfo.info : rawInfo;
        const translated = translateAlgoliaRequestToSiltQuery(req, { indexInfo });
        const siltQuery = {
          ...translated.siltQuery,
          limit: 0,
          offset: 0,
          facets: [facetName],
          facet_limit: 1000,
          attributes_to_retrieve: undefined,
          highlight: false,
        };

        const t0 = now();
        const siltResp = driver.search(alias, siltQuery);
        const elapsedMs = now() - t0;

        const normQ = normalizeJapaneseFacetText(facetQuery.trim());
        const buckets = Array.isArray(siltResp?.facets?.[facetName])
          ? siltResp.facets[facetName]
          : [];
        const facetHits = [];
        for (const bucket of buckets) {
          const label = bucket.label != null ? String(bucket.label) : String(bucket.value);
          if (normQ && !normalizeJapaneseFacetText(label).includes(normQ)) {
            continue;
          }
          facetHits.push({
            value: label,
            highlighted: highlightFacetValue(label, facetQuery, preTag, postTag),
            count: Number(bucket.count),
          });
          if (facetHits.length >= maxFacetHits) break;
        }

        return {
          facetHits,
          exhaustiveFacetsCount: true,
          processingTimeMS: Math.max(0, Math.round(elapsedMs)),
        };
      });
    },
  };
}

/**
 * Creates an Algolia InstantSearch `searchClient` backed directly by `@shiroemons/silt-wasm`
 * (`SiltWasm` multi-index registry or `SiltSingleIndex`), running 100% client-side with zero server.
 *
 * @param {any} siltWasmOrSingleIndex
 * @param {{
 *   defaultAlias?: string;
 *   transformHit?: (hit: Record<string, any>, rawSiltHit: Record<string, any>) => Record<string, any>;
 * }} [options={}]
 * @returns {import("./index.d.ts").InstantSearchClient}
 */
export function createSiltWasmSearchClient(siltWasmOrSingleIndex, options = {}) {
  if (!siltWasmOrSingleIndex || typeof siltWasmOrSingleIndex.search !== "function") {
    throw new TypeError(
      "createSiltWasmSearchClient requires a `SiltWasm` or `SiltSingleIndex` instance",
    );
  }

  const isRegistry = typeof siltWasmOrSingleIndex.aliases === "function";
  if (isRegistry) {
    return createInProcessSearchClient(
      {
        aliases: () => siltWasmOrSingleIndex.aliases(),
        info: (alias) => siltWasmOrSingleIndex.info(alias),
        fastFieldBounds:
          typeof siltWasmOrSingleIndex.fastFieldBounds === "function"
            ? (alias) => siltWasmOrSingleIndex.fastFieldBounds(alias)
            : undefined,
        search: (alias, query) => siltWasmOrSingleIndex.search(alias, query),
      },
      options,
    );
  }

  const defaultAlias = options.defaultAlias ?? "default";
  return createInProcessSearchClient(
    {
      aliases: () => [defaultAlias],
      info: () => siltWasmOrSingleIndex.info(),
      fastFieldBounds:
        typeof siltWasmOrSingleIndex.fastFieldBounds === "function"
          ? () => siltWasmOrSingleIndex.fastFieldBounds()
          : undefined,
      search: (_alias, query) => siltWasmOrSingleIndex.search(query),
    },
    { ...options, defaultAlias },
  );
}

/**
 * Creates an Algolia InstantSearch `searchClient` backed by a native `@shiroemons/silt`
 * `SiltClient` (Node.js / Bun SQLite extension) for SSR or local server-side rendering.
 *
 * @param {any} siltClient
 * @param {{
 *   defaultAlias?: string;
 *   aliases?: string[];
 *   transformHit?: (hit: Record<string, any>, rawSiltHit: Record<string, any>) => Record<string, any>;
 * }} [options={}]
 * @returns {import("./index.d.ts").InstantSearchClient}
 */
export function createSiltLocalSearchClient(siltClient, options = {}) {
  if (!siltClient || typeof siltClient.search !== "function") {
    throw new TypeError("createSiltLocalSearchClient requires a `SiltClient` instance");
  }
  const aliasList = options.aliases ?? (options.defaultAlias ? [options.defaultAlias] : []);
  return createInProcessSearchClient(
    {
      aliases: () => aliasList,
      info: (alias) => siltClient.info(alias),
      search: (alias, query) => siltClient.search(alias, query),
    },
    options,
  );
}
