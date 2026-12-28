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
const DEFAULT_MAX_TOTAL_WINDOW = 1000;
/** `candidate_limit` that the engine uses when a query leaves it out. */
const DEFAULT_CANDIDATE_LIMIT = 500;

/**
 * Returns the `candidate_limit` that fills every page inside the pagination window.
 *
 * It must not depend on the requested page: boosts and rules re-rank the candidate pool, so pages
 * cut from pools of different sizes would repeat some records and skip others.
 * @param {number} maxTotalWindow
 * @param {number} [defaultLimit] `0` has no limit
 * @returns {number}
 */
function candidateLimitForWindow(maxTotalWindow, defaultLimit = DEFAULT_CANDIDATE_LIMIT) {
  if (!Number.isFinite(maxTotalWindow) || defaultLimit === 0) return 0;
  return Math.max(Math.ceil(maxTotalWindow), defaultLimit);
}

/**
 * Returns how many results a client can page through.
 * @param {unknown} requested `maxTotalWindow` of the client
 * @param {import("./index.d.ts").ResolvedSearchPolicy} [policy]
 * @returns {number}
 */
function paginationWindow(requested, policy) {
  const isSet = typeof requested === "number" && requested >= 0;
  if (!policy) return isSet ? requested : DEFAULT_MAX_TOTAL_WINDOW;
  return isSet ? Math.min(requested, policy.max_total_window) : policy.max_total_window;
}

/**
 * Returns whether queries may name `attribute`. An entry of a list also covers what is nested in it.
 * @param {import("./index.d.ts").ResolvedSearchPolicy | undefined} policy
 * @param {string} attribute
 * @returns {boolean}
 */
function allowsAttribute(policy, attribute) {
  if (!policy?.allowed_attributes) return true;
  const entries = [...policy.allowed_attributes, ...(policy.allowed_query_attributes ?? [])];
  return entries.some((entry) => attribute === entry || attribute.startsWith(`${entry}.`));
}

/**
 * Escapes HTML special characters to prevent XSS in highlighted strings.
 * @param {string} input
 * @returns {string}
 */
function escapeHtml(input) {
  return String(input)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

const WIDGET_PRE_TAG = "__ais-highlight__";
const WIDGET_POST_TAG = "__/ais-highlight__";

/**
 * Returns whether the tags are those of InstantSearch widgets that escape highlighted text themselves
 * (`escapeHTML`, which is on by default). They would show `&` as `&amp;` if it came escaped.
 * @param {unknown} preTag
 * @param {unknown} postTag
 * @returns {boolean}
 */
function widgetEscapesHtml(preTag, postTag) {
  return preTag === WIDGET_PRE_TAG && postTag === WIDGET_POST_TAG;
}

/**
 * Turns escaped text with highlights into what these widgets expect: plain text with their tags.
 * @param {string} input
 * @returns {string}
 */
function toWidgetText(input) {
  return (
    input
      // A policy can keep the tags of requests from the engine, which then uses these. Escaped text has
      // no `<`, so they cannot be part of it.
      .replaceAll("<em>", WIDGET_PRE_TAG)
      .replaceAll("</em>", WIDGET_POST_TAG)
      .replaceAll("&lt;", "<")
      .replaceAll("&gt;", ">")
      .replaceAll("&quot;", '"')
      .replaceAll("&#39;", "'")
      // Comes last. Otherwise the text `&lt;`, escaped as `&amp;lt;`, would become `<`.
      .replaceAll("&amp;", "&")
  );
}

/**
 * Copies a tree of `highlight_result` or `snippet_result` with `toWidgetText` applied to its values.
 * @param {any} node
 * @returns {any}
 */
function toWidgetNode(node) {
  if (Array.isArray(node)) return node.map(toWidgetNode);
  if (!node || typeof node !== "object") return node;
  // A stored object can have an attribute `value`, too, but that one is not a string here.
  if (typeof node.value === "string") return { ...node, value: toWidgetText(node.value) };
  return Object.fromEntries(
    Object.entries(node).map(([key, child]) => [key, toWidgetNode(child)]),
  );
}

/**
 * Parses a string list parameter (`string[]` or comma-separated string).
 * @param {unknown} val
 * @returns {string[] | null}
 */
function parseStringListParam(val) {
  if (Array.isArray(val)) {
    return val.map(String);
  }
  if (typeof val === "string" && val.trim()) {
    return val
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
  }
  return null;
}

/**
 * Parses an optional non-negative integer parameter.
 * @param {unknown} val
 * @returns {number | null}
 */
function parseOptionalUint(val) {
  if (val == null || val === "") return null;
  const n = Number.parseInt(String(val), 10);
  return Number.isNaN(n) || n < 0 ? null : n;
}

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
      // 引用符はフレーズ検索の構文で、true なども検索文字列になり得る。
      if (k === "query" || k === "facetQuery" || k === "filters") {
        merged[k] = rawVal;
        continue;
      }
      if (
        rawVal.startsWith("[") ||
        rawVal.startsWith("{") ||
        (rawVal.length >= 2 && rawVal.startsWith('"') && rawVal.endsWith('"'))
      ) {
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
 * Parses a single Algolia `facetFilters` atom (`"brand:Apple"`, `"-status:sold"`, `"area:\\-Special"`).
 * @param {string} raw
 * @param {Set<string>} stringFacetSet
 * @returns {{ negated: boolean; field: string; value: number | string } | null}
 */
function parseFacetFilterAtom(raw, stringFacetSet) {
  const trimmed = String(raw ?? "").trim();
  if (!trimmed) return null;
  let negated = false;
  let rest = trimmed;
  if (rest.startsWith("-")) {
    negated = true;
    rest = rest.slice(1);
  }
  const colonIdx = rest.indexOf(":");
  if (colonIdx <= 0) return null;
  const field = unquote(rest.slice(0, colonIdx).trim());
  let rawVal = rest.slice(colonIdx + 1).trim();
  if (!negated && !rawVal.startsWith('"') && !rawVal.startsWith("'") && rawVal.startsWith("-")) {
    negated = true;
    rawVal = rawVal.slice(1);
  }
  const valStr = unescapeAlgoliaFacetValue(unquote(rawVal));
  if (!field || !valStr) return null;

  const isStringFacet = stringFacetSet.has(field);
  const maybeInt = !isStringFacet && /^-?\d+$/.test(valStr) ? Number.parseInt(valStr, 10) : null;
  const value = maybeInt !== null && Number.isSafeInteger(maybeInt) ? maybeInt : valStr;
  return { negated, field, value };
}

/**
 * Converts a parsed facet filter atom into a Silt `FilterExpr`.
 * @param {{ negated: boolean; field: string; value: number | string }} atom
 * @returns {Record<string, any>}
 */
function facetAtomToExpr(atom) {
  const base = { op: "facet", field: atom.field, value: atom.value };
  return atom.negated ? { op: "not", filter: base } : base;
}

/**
 * Parses a single Algolia `tagFilters` atom (`"sale"`, `"-archived"`, `"\\-promo"`).
 * @param {string} raw
 * @returns {Record<string, any> | null}
 */
function parseTagFilterAtomExpr(raw) {
  const trimmed = String(raw ?? "").trim();
  if (!trimmed) return null;
  let negated = false;
  let rest = trimmed;
  if (rest.startsWith("-")) {
    negated = true;
    rest = rest.slice(1);
  }
  const tag = unescapeAlgoliaFacetValue(unquote(rest.trim()));
  if (!tag) return null;
  const base = { op: "facet", field: "_tags", value: tag };
  return negated ? { op: "not", filter: base } : base;
}

/**
 * Parses Algolia `tagFilters` (nested JSON arrays or `"sale,(featured,new),-archived"` string).
 * @param {unknown} raw
 * @returns {Record<string, any> | null}
 */
function parseTagFiltersExpr(raw) {
  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (!trimmed) return null;
    /** @type {Record<string, any>[]} */
    const andTerms = [];
    /** @type {Record<string, any>[]} */
    let orTerms = [];
    let current = "";
    let inParens = false;
    for (const ch of trimmed) {
      if (ch === "(" && !inParens) {
        const expr = parseTagFilterAtomExpr(current);
        if (expr) andTerms.push(expr);
        current = "";
        orTerms = [];
        inParens = true;
      } else if (ch === ")" && inParens) {
        const expr = parseTagFilterAtomExpr(current);
        if (expr) orTerms.push(expr);
        current = "";
        if (orTerms.length === 1) andTerms.push(orTerms[0]);
        else if (orTerms.length > 1) andTerms.push({ op: "or", filters: orTerms });
        orTerms = [];
        inParens = false;
      } else if (ch === ",") {
        const expr = parseTagFilterAtomExpr(current);
        if (expr) {
          if (inParens) orTerms.push(expr);
          else andTerms.push(expr);
        }
        current = "";
      } else {
        current += ch;
      }
    }
    const tail = parseTagFilterAtomExpr(current);
    if (tail) {
      if (inParens) orTerms.push(tail);
      else andTerms.push(tail);
    }
    if (orTerms.length === 1) andTerms.push(orTerms[0]);
    else if (orTerms.length > 1) andTerms.push({ op: "or", filters: orTerms });
    return collapseAndExpr(andTerms);
  }
  if (Array.isArray(raw)) {
    /** @type {Record<string, any>[]} */
    const andTerms = [];
    for (const item of raw) {
      if (typeof item === "string") {
        const expr = parseTagFilterAtomExpr(item);
        if (expr) andTerms.push(expr);
      } else if (Array.isArray(item)) {
        /** @type {Record<string, any>[]} */
        const orTerms = [];
        for (const sub of item) {
          if (typeof sub === "string") {
            const expr = parseTagFilterAtomExpr(sub);
            if (expr) orTerms.push(expr);
          }
        }
        if (orTerms.length === 1) andTerms.push(orTerms[0]);
        else if (orTerms.length > 1) andTerms.push({ op: "or", filters: orTerms });
      }
    }
    return collapseAndExpr(andTerms);
  }
  return null;
}

// The same spellings of a number that `silt serve` accepts, such as `.5` and `1e3`. Digits can only match
// in one way, because a long text of them would otherwise take quadratic time.
const NUMBER = String.raw`([+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?)`;
const NUMERIC_TEXT = new RegExp(`^${NUMBER}$`, "i");
const RANGE_FILTER = new RegExp(String.raw`^([^:]+):\s*${NUMBER}\s+to\s+${NUMBER}$`, "i");
const COMPARISON_FILTER = new RegExp(String.raw`^([^<>!=]+)(>=|<=|!=|=|>|<)\s*${NUMBER}$`, "i");

/**
 * Returns the number in `literal`, or the literal itself if it is an integer that JavaScript would
 * round, such as a long ID. The engine reads both.
 * @param {string} literal
 * @returns {number | string | null}
 */
function parseNumericLiteral(literal) {
  const value = Number(literal);
  if (!Number.isFinite(value)) return null;
  return /^[+-]?\d+$/.test(literal) && !Number.isSafeInteger(value) ? literal : value;
}

/**
 * Parses a single Algolia `numericFilters` atom (`"price >= 100"`, `"price != 500"`, `"price:100 to 500"`).
 * @param {string} raw
 * @returns {Record<string, any> | null}
 */
function parseNumericFilterAtomExpr(raw) {
  const expr = String(raw ?? "").trim();
  if (!expr) return null;
  const rangeMatch = RANGE_FILTER.exec(expr);
  if (rangeMatch) {
    const field = unquote(rangeMatch[1].trim());
    const lo = parseNumericLiteral(rangeMatch[2]);
    const hi = parseNumericLiteral(rangeMatch[3]);
    if (!field || lo === null || hi === null) return null;
    return { op: "numeric_range", field, gte: lo, lte: hi };
  }
  const opMatch = COMPARISON_FILTER.exec(expr);
  if (opMatch) {
    const field = unquote(opMatch[1].trim());
    const rawOp = opMatch[2];
    const num = parseNumericLiteral(opMatch[3]);
    if (!field || num === null) return null;
    const cmpMap = {
      ">=": "gte",
      "<=": "lte",
      "!=": "ne",
      "=": "eq",
      ">": "gt",
      "<": "lt",
    };
    return { op: "numeric", field, cmp: cmpMap[rawOp], value: num };
  }
  return null;
}

/**
 * Parses a single Algolia `optionalFilters` atom (`"brand:Apple<score=2>"`, `"-status:sold"`).
 * @param {string} raw
 * @param {Set<string>} stringFacetSet
 * @returns {{ field: string; value: number | string; score: number; negate: boolean } | null}
 */
function parseOptionalFilterAtom(raw, stringFacetSet) {
  const trimmed = String(raw ?? "").trim();
  if (!trimmed) return null;
  let body = trimmed;
  let score = 1.0;
  const scoreMatch = /<\s*score\s*=\s*([^>]+)>$/i.exec(trimmed);
  if (scoreMatch) {
    const parsedScore = Number(scoreMatch[1].trim());
    if (!Number.isFinite(parsedScore)) {
      throw new Error(`invalid optionalFilter score in \`${trimmed}\``);
    }
    score = parsedScore;
    body = trimmed.slice(0, scoreMatch.index).trim();
  }
  if (!body) return null;
  let negate = false;
  if (body.startsWith("-")) {
    negate = true;
    body = body.slice(1);
  }
  const colonIdx = body.indexOf(":");
  const field = colonIdx > 0 ? unquote(body.slice(0, colonIdx).trim()) : "_tags";
  let rawVal = colonIdx > 0 ? body.slice(colonIdx + 1).trim() : body.trim();
  if (!negate && !rawVal.startsWith('"') && !rawVal.startsWith("'") && rawVal.startsWith("-")) {
    negate = true;
    rawVal = rawVal.slice(1);
  }
  const valStr = unescapeAlgoliaFacetValue(unquote(rawVal));
  if (!field || !valStr) return null;
  const isStringFacet = stringFacetSet.has(field);
  const maybeInt = !isStringFacet && /^-?\d+$/.test(valStr) ? Number.parseInt(valStr, 10) : null;
  const value = maybeInt !== null && Number.isSafeInteger(maybeInt) ? maybeInt : valStr;
  return { field, value, score, negate };
}

/**
 * Parses Algolia `optionalFilters` (string, array, or nested OR arrays) into Silt `OptionalFilterGroup[]`.
 * @param {unknown} raw
 * @param {Set<string>} stringFacetSet
 * @returns {Array<{ filters: Array<{ field: string; value: number | string; score: number; negate: boolean }> }>}
 */
function parseOptionalFiltersGroups(raw, stringFacetSet) {
  /** @type {Array<{ filters: Array<{ field: string; value: number | string; score: number; negate: boolean }> }>} */
  const groups = [];
  if (typeof raw === "string") {
    const clause = parseOptionalFilterAtom(raw, stringFacetSet);
    if (clause) groups.push({ filters: [clause] });
  } else if (Array.isArray(raw)) {
    for (const item of raw) {
      if (typeof item === "string") {
        const clause = parseOptionalFilterAtom(item, stringFacetSet);
        if (clause) groups.push({ filters: [clause] });
      } else if (Array.isArray(item)) {
        const clauses = [];
        for (const sub of item) {
          if (typeof sub === "string") {
            const clause = parseOptionalFilterAtom(sub, stringFacetSet);
            if (clause) clauses.push(clause);
          }
        }
        if (clauses.length > 0) groups.push({ filters: clauses });
      }
    }
  }
  return groups;
}

/**
 * Collapses a list of `FilterExpr` terms into a single conjunction or `null`.
 * @param {Record<string, any>[]} terms
 * @returns {Record<string, any> | null}
 */
function collapseAndExpr(terms) {
  if (terms.length === 0) return null;
  if (terms.length === 1) return terms[0];
  return { op: "and", filters: terms };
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
 * Unescapes `algoliasearch-helper`'s leading hyphen escape (`\-foo` -> `-foo`).
 * @param {string} val
 * @returns {string}
 */
function unescapeAlgoliaFacetValue(val) {
  return val.startsWith("\\-") ? `-${val.slice(2)}` : val;
}

/**
 * Parses Algolia `insideBoundingBox` into `number[][]` (`[[p1Lat, p1Lng, p2Lat, p2Lng], ...]`).
 * @param {unknown} raw
 * @returns {number[][]}
 */
function parseGeoBoundingBoxes(raw) {
  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (!trimmed) return [];
    if (trimmed.startsWith("[")) {
      try {
        return parseGeoBoundingBoxes(JSON.parse(trimmed));
      } catch {
        // fall through to CSV parsing
      }
    }
    const nums = trimmed
      .split(",")
      .map((s) => Number(s.trim()))
      .filter((n) => Number.isFinite(n));
    /** @type {number[][]} */
    const boxes = [];
    for (let i = 0; i + 3 < nums.length; i += 4) {
      boxes.push([nums[i], nums[i + 1], nums[i + 2], nums[i + 3]]);
    }
    return boxes;
  }
  if (Array.isArray(raw)) {
    if (raw.length === 0) return [];
    if (raw.every((x) => typeof x === "number")) {
      /** @type {number[][]} */
      const boxes = [];
      for (let i = 0; i + 3 < raw.length; i += 4) {
        boxes.push([raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]);
      }
      return boxes;
    }
    /** @type {number[][]} */
    const boxes = [];
    for (const item of raw) {
      if (Array.isArray(item) && item.length === 4) {
        boxes.push(item.map(Number));
      } else if (typeof item === "string") {
        boxes.push(...parseGeoBoundingBoxes(item));
      }
    }
    return boxes;
  }
  return [];
}

/**
 * Parses Algolia `insidePolygon` into `number[][]` (`[[lat1, lng1, lat2, lng2, ...], ...]`).
 * @param {unknown} raw
 * @returns {number[][]}
 */
function parseGeoPolygons(raw) {
  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (!trimmed) return [];
    if (trimmed.startsWith("[")) {
      try {
        return parseGeoPolygons(JSON.parse(trimmed));
      } catch {
        // fall through to CSV parsing
      }
    }
    const nums = trimmed
      .split(",")
      .map((s) => Number(s.trim()))
      .filter((n) => Number.isFinite(n));
    return nums.length >= 6 ? [nums] : [];
  }
  if (Array.isArray(raw)) {
    if (raw.length === 0) return [];
    if (raw.every((x) => typeof x === "number")) {
      return raw.length >= 6 ? [raw.map(Number)] : [];
    }
    /** @type {number[][]} */
    const polys = [];
    for (const item of raw) {
      if (Array.isArray(item) && item.length >= 6) {
        polys.push(item.map(Number));
      } else if (typeof item === "string") {
        polys.push(...parseGeoPolygons(item));
      }
    }
    return polys;
  }
  return [];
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
 *   maxTotalWindow?: number;
 *   policy?: import("./index.d.ts").ResolvedSearchPolicy;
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
  // What the request leaves out comes from the index, and then from this adapter.
  const defaults = indexInfo.search_defaults ?? {};
  const defaultHpp = defaults.limit ?? DEFAULT_HITS_PER_PAGE;
  const parsedHpp = Number.parseInt(String(params.hitsPerPage ?? defaultHpp), 10);
  const hitsPerPage = Number.isNaN(parsedHpp) ? defaultHpp : Math.max(0, parsedHpp);
  const explicitOffset = parseOptionalUint(params.offset);
  const explicitLength = parseOptionalUint(params.length);
  const useOffsetLength = explicitOffset !== null || explicitLength !== null;
  const { policy } = context;
  const maxTotalWindow = paginationWindow(context.maxTotalWindow, policy);

  let queryOffset;
  let queryLimit;
  let effectiveHpp;
  let reportedPage;
  if (useOffsetLength) {
    queryOffset = explicitOffset ?? 0;
    queryLimit = explicitLength ?? hitsPerPage;
    effectiveHpp = queryLimit;
    reportedPage = queryLimit > 0 ? Math.floor(queryOffset / queryLimit) : 0;
  } else {
    queryOffset = page * hitsPerPage;
    queryLimit =
      hitsPerPage > 0 &&
      queryOffset < maxTotalWindow &&
      queryOffset + hitsPerPage > maxTotalWindow
        ? maxTotalWindow - queryOffset
        : hitsPerPage;
    effectiveHpp = hitsPerPage;
    reportedPage = page;
  }

  const defaultMaxValues = defaults.facet_limit ?? DEFAULT_MAX_VALUES_PER_FACET;
  const maxValuesPerFacet =
    Number.parseInt(String(params.maxValuesPerFacet ?? defaultMaxValues), 10) || defaultMaxValues;
  const preTag = params.highlightPreTag != null ? String(params.highlightPreTag) : "<em>";
  const postTag = params.highlightPostTag != null ? String(params.highlightPostTag) : "</em>";

  const facetFieldsList = Array.isArray(indexInfo.facet_fields)
    ? indexInfo.facet_fields.map((f) => String(f.name))
    : null;
  const facetFieldSet = facetFieldsList ? new Set(facetFieldsList) : null;
  const fastFieldsList = Array.isArray(indexInfo.fast_fields)
    ? indexInfo.fast_fields.map(String)
    : null;
  const fastFieldSet = fastFieldsList ? new Set(fastFieldsList) : null;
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
    // Unknown names are skipped, but not if the policy refuses them: the difference between the two
    // would tell which hidden attributes the index has.
    siltFacets = requestedFacets.filter((f) => facetFieldSet.has(f) || !allowsAttribute(policy, f));
  } else {
    siltFacets = requestedFacets;
  }

  /** @type {string[]} */
  let siltFacetStats = [];
  if (requestedFacets.includes("*")) {
    siltFacetStats = fastFieldsList ?? ["*"];
  } else if (fastFieldSet) {
    siltFacetStats = requestedFacets.filter((f) => fastFieldSet.has(f));
  } else if (facetFieldSet) {
    siltFacetStats = requestedFacets.filter((f) => !facetFieldSet.has(f));
  }

  // A map, because field names come from the request: `__proto__` as an object key would change the
  // prototype of every object in the process.
  /** @type {Map<string, any>} */
  const filter = new Map();
  /** @type {Record<string, any>[]} */
  const filterExprParts = [];

  // Translate `facetFilters` preserving nested AND / OR semantics and `-field:value` NOT exclusions.
  if (params.facetFilters != null) {
    const rawOuter = Array.isArray(params.facetFilters)
      ? params.facetFilters
      : typeof params.facetFilters === "string"
        ? [params.facetFilters]
        : [];
    /** @type {Array<Array<{ negated: boolean; field: string; value: number | string }>>} */
    const parsedGroups = [];
    for (const item of rawOuter) {
      if (typeof item === "string") {
        const atom = parseFacetFilterAtom(item, stringFacetSet);
        if (atom) parsedGroups.push([atom]);
      } else if (Array.isArray(item)) {
        const group = [];
        for (const sub of item) {
          if (typeof sub === "string") {
            const atom = parseFacetFilterAtom(sub, stringFacetSet);
            if (atom) group.push(atom);
          }
        }
        if (group.length > 0) parsedGroups.push(group);
      }
    }

    // Use compact `siltQuery.filter` map when every group is a positive single-field OR on a
    // distinct field (preserves backward compatibility); use `filter_expr` for negations,
    // same-field AND (`refinementList({ operator: "and" })`), or cross-field OR.
    const seenFields = new Set();
    let canUseSimpleFilter = true;
    for (const group of parsedGroups) {
      const firstField = group[0].field;
      if (seenFields.has(firstField)) {
        canUseSimpleFilter = false;
        break;
      }
      seenFields.add(firstField);
      if (group.some((a) => a.negated || a.field !== firstField)) {
        canUseSimpleFilter = false;
        break;
      }
    }

    if (canUseSimpleFilter) {
      for (const group of parsedGroups) {
        const field = group[0].field;
        const values = [];
        for (const atom of group) {
          if (!values.includes(atom.value)) values.push(atom.value);
        }
        filter.set(field, values);
      }
    } else {
      for (const group of parsedGroups) {
        if (group.length === 1) {
          filterExprParts.push(facetAtomToExpr(group[0]));
        } else {
          filterExprParts.push({ op: "or", filters: group.map(facetAtomToExpr) });
        }
      }
    }
  }

  // Translate `tagFilters` (`_tags` facet with AND / OR / NOT).
  if (params.tagFilters != null) {
    const tagExpr = parseTagFiltersExpr(params.tagFilters);
    if (tagExpr) filterExprParts.push(tagExpr);
  }

  // Translate `numericFilters` preserving nested OR ranges and `!=` exclusion.
  if (params.numericFilters != null) {
    const rawOuter = Array.isArray(params.numericFilters)
      ? params.numericFilters
      : typeof params.numericFilters === "string"
        ? [params.numericFilters]
        : [];
    /** @type {Array<Record<string, any>[]>} */
    const parsedNumGroups = [];
    let canUseSimpleNumeric = true;
    for (const item of rawOuter) {
      if (typeof item === "string") {
        const expr = parseNumericFilterAtomExpr(item);
        if (expr) {
          if (expr.op === "numeric" && expr.cmp === "ne") canUseSimpleNumeric = false;
          parsedNumGroups.push([expr]);
        }
      } else if (Array.isArray(item)) {
        const group = [];
        for (const sub of item) {
          if (typeof sub === "string") {
            const expr = parseNumericFilterAtomExpr(sub);
            if (expr) {
              if (expr.op === "numeric" && expr.cmp === "ne") canUseSimpleNumeric = false;
              group.push(expr);
            }
          }
        }
        if (group.length > 1) canUseSimpleNumeric = false;
        if (group.length > 0) parsedNumGroups.push(group);
      }
    }

    if (canUseSimpleNumeric) {
      for (const [expr] of parsedNumGroups) {
        const known = filter.get(expr.field);
        // The compact map has one entry per field, which facet values can already use, and
        // `Math.max` below would round the numbers that are text.
        const isText = [expr.value, expr.gte, expr.lte].some((bound) => typeof bound === "string");
        if (Array.isArray(known) || isText) {
          filterExprParts.push(expr);
          continue;
        }
        const cur = known ?? {};
        if (expr.op === "numeric_range") {
          cur.gte = cur.gte != null ? Math.max(cur.gte, expr.gte) : expr.gte;
          cur.lte = cur.lte != null ? Math.min(cur.lte, expr.lte) : expr.lte;
        } else if (expr.cmp === "gte") {
          cur.gte = cur.gte != null ? Math.max(cur.gte, expr.value) : expr.value;
        } else if (expr.cmp === "gt") {
          cur.gt = cur.gt != null ? Math.max(cur.gt, expr.value) : expr.value;
        } else if (expr.cmp === "lte") {
          cur.lte = cur.lte != null ? Math.min(cur.lte, expr.value) : expr.value;
        } else if (expr.cmp === "lt") {
          cur.lt = cur.lt != null ? Math.min(cur.lt, expr.value) : expr.value;
        } else if (expr.cmp === "eq") {
          cur.gte = cur.gte != null ? Math.max(cur.gte, expr.value) : expr.value;
          cur.lte = cur.lte != null ? Math.min(cur.lte, expr.value) : expr.value;
        }
        filter.set(expr.field, cur);
      }
    } else {
      for (const group of parsedNumGroups) {
        if (group.length === 1) {
          filterExprParts.push(group[0]);
        } else {
          filterExprParts.push({ op: "or", filters: group });
        }
      }
    }
  }

  /** @type {Record<string, any>} */
  const siltQuery = {
    q: queryText,
    limit: queryLimit,
    offset: queryOffset,
    candidate_limit: candidateLimitForWindow(maxTotalWindow, defaults.candidate_limit),
    facets: siltFacets,
    facet_limit: maxValuesPerFacet,
  };

  if (siltFacetStats.length > 0) {
    siltQuery.facet_stats = siltFacetStats;
  }

  let explicitSortFacets = null;
  if (typeof params.sortFacetValuesBy === "string" && params.sortFacetValuesBy.trim()) {
    const sf = params.sortFacetValuesBy.trim().toLowerCase();
    if (sf === "count" || sf === "alpha") {
      siltQuery.sort_facet_values_by = sf;
      explicitSortFacets = sf;
    }
  }

  if (params.ratingFacets != null) {
    const ratingSpecs = [];
    if (typeof params.ratingFacets === "string") {
      for (const part of params.ratingFacets.split(",")) {
        const trimmed = part.trim();
        if (trimmed) ratingSpecs.push({ field: trimmed, max: 5 });
      }
    } else if (Array.isArray(params.ratingFacets)) {
      for (const item of params.ratingFacets) {
        if (typeof item === "string" && item.trim()) {
          ratingSpecs.push({ field: item.trim(), max: 5 });
        } else if (item && typeof item === "object") {
          const field = String(item.field ?? item.attribute ?? "").trim();
          const max = parseOptionalUint(item.max) ?? 5;
          if (field) ratingSpecs.push({ field, max });
        }
      }
    }
    if (ratingSpecs.length > 0) {
      siltQuery.rating_facets = ratingSpecs;
    }
  }

  if (filter.size > 0) {
    siltQuery.filter = Object.fromEntries(filter);
  }

  const combinedFilterExpr = collapseAndExpr(filterExprParts);
  if (combinedFilterExpr) {
    siltQuery.filter_expr = combinedFilterExpr;
  }

  if (typeof params.filters === "string" && params.filters.trim().length > 0) {
    siltQuery.filters = params.filters;
  }

  if (params.optionalFilters != null) {
    const optGroups = parseOptionalFiltersGroups(params.optionalFilters, stringFacetSet);
    if (optGroups.length > 0) {
      siltQuery.optional_filters = optGroups;
    }
  }
  if (params.sumOrFiltersScores === true || params.sumOrFiltersScores === "true") {
    siltQuery.sum_or_filters_scores = true;
  }

  if (params.distinct !== undefined && params.distinct !== null) {
    if (typeof params.distinct === "boolean") {
      siltQuery.distinct = params.distinct;
    } else if (typeof params.distinct === "number" && Number.isInteger(params.distinct) && params.distinct >= 0) {
      siltQuery.distinct = params.distinct;
    } else if (typeof params.distinct === "string") {
      const t = params.distinct.trim().toLowerCase();
      if (t === "true") siltQuery.distinct = true;
      else if (t === "false") siltQuery.distinct = false;
      else if (/^\d+$/.test(t)) siltQuery.distinct = Number.parseInt(t, 10);
    } else if (typeof params.distinct === "object") {
      siltQuery.distinct = params.distinct;
    }
  }
  if (typeof params.attributeForDistinct === "string" && params.attributeForDistinct.trim()) {
    siltQuery.attribute_for_distinct = params.attributeForDistinct.trim();
  }

  // InstantSearch expects hits to have all words, unless the index has another default.
  if (defaults.match_all_terms === undefined) {
    siltQuery.match_all_terms = true;
  }

  const restrictedAttrs = parseStringListParam(params.restrictSearchableAttributes);
  if (restrictedAttrs !== null) {
    siltQuery.restrict_searchable_attributes = restrictedAttrs;
  }
  if (params.typoTolerance !== undefined && params.typoTolerance !== null) {
    if (typeof params.typoTolerance === "boolean") {
      siltQuery.typo_tolerance = params.typoTolerance;
    } else if (typeof params.typoTolerance === "string") {
      const t = params.typoTolerance.trim().toLowerCase();
      if (t === "true") siltQuery.typo_tolerance = true;
      else if (t === "false") siltQuery.typo_tolerance = false;
      else if (t === "min" || t === "strict") siltQuery.typo_tolerance = t;
    }
  }
  const min1Typo = parseOptionalUint(params.minWordSizefor1Typo);
  if (min1Typo !== null) {
    siltQuery.min_word_size_for_1_typo = min1Typo;
  }
  const min2Typos = parseOptionalUint(params.minWordSizefor2Typos);
  if (min2Typos !== null) {
    siltQuery.min_word_size_for_2_typos = min2Typos;
  }
  const disableTypoAttrs = parseStringListParam(params.disableTypoToleranceOnAttributes);
  if (
    disableTypoAttrs &&
    (disableTypoAttrs.length > 0 || defaults.disable_typo_tolerance_on_attributes)
  ) {
    siltQuery.disable_typo_tolerance_on_attributes = disableTypoAttrs;
  }
  if (typeof params.queryType === "string" && params.queryType.trim()) {
    siltQuery.query_type = params.queryType.trim();
  }
  if (typeof params.removeWordsIfNoResults === "string" && params.removeWordsIfNoResults.trim()) {
    siltQuery.remove_words_if_no_results = params.removeWordsIfNoResults.trim();
  }
  const optionalWords = parseStringListParam(params.optionalWords);
  if (optionalWords && optionalWords.length > 0) {
    siltQuery.optional_words = optionalWords;
  }
  if (params.enableSynonyms === false || params.enableSynonyms === "false") {
    siltQuery.enable_synonyms = false;
  } else if (params.enableSynonyms === true || params.enableSynonyms === "true") {
    siltQuery.enable_synonyms = true;
  }
  if (params.enableRules === false || params.enableRules === "false") {
    siltQuery.enable_rules = false;
  } else if (params.enableRules === true || params.enableRules === "true") {
    siltQuery.enable_rules = true;
  }
  const ruleContexts = parseStringListParam(params.ruleContexts);
  if (ruleContexts && ruleContexts.length > 0) {
    siltQuery.rule_contexts = ruleContexts;
  }
  if (params.getRankingInfo === true || params.getRankingInfo === "true") {
    siltQuery.get_ranking_info = true;
  }
  if (params.clickAnalytics === true || params.clickAnalytics === "true") {
    siltQuery.click_analytics = true;
  }
  if (params.advancedSyntax === true || params.advancedSyntax === "true") {
    siltQuery.advanced_syntax = true;
  }
  const relStrict = parseOptionalUint(params.relevancyStrictness);
  if (relStrict !== null) {
    siltQuery.relevancy_strictness = relStrict;
  }
  if (params.removeStopWords !== undefined && params.removeStopWords !== null) {
    siltQuery.remove_stop_words = params.removeStopWords;
  }
  if (params.ignorePlurals !== undefined && params.ignorePlurals !== null) {
    siltQuery.ignore_plurals = params.ignorePlurals;
  }
  const queryLanguages = parseStringListParam(params.queryLanguages);
  if (queryLanguages && (queryLanguages.length > 0 || defaults.query_languages)) {
    siltQuery.query_languages = queryLanguages;
  }

  // GeoSearch parameters (`aroundLatLng`, `aroundRadius`, `aroundPrecision`,
  // `minimumAroundRadius`, `insideBoundingBox`, `insidePolygon`).
  if (params.aroundLatLng != null && params.aroundLatLng !== "") {
    siltQuery.around_lat_lng = params.aroundLatLng;
  }
  if (params.aroundRadius != null && params.aroundRadius !== "") {
    if (typeof params.aroundRadius === "string") {
      const t = params.aroundRadius.trim();
      if (t.toLowerCase() === "all") {
        siltQuery.around_radius = "all";
      } else if (/^\d+$/.test(t)) {
        siltQuery.around_radius = Number.parseInt(t, 10);
      } else {
        siltQuery.around_radius = t;
      }
    } else {
      siltQuery.around_radius = params.aroundRadius;
    }
  }
  if (params.aroundPrecision != null && params.aroundPrecision !== "") {
    if (typeof params.aroundPrecision === "string" && /^\d+$/.test(params.aroundPrecision.trim())) {
      siltQuery.around_precision = Number.parseInt(params.aroundPrecision.trim(), 10);
    } else {
      siltQuery.around_precision = params.aroundPrecision;
    }
  }
  const minAroundRadius = parseOptionalUint(params.minimumAroundRadius);
  if (minAroundRadius !== null) {
    siltQuery.minimum_around_radius = minAroundRadius;
  }
  if (params.insideBoundingBox != null && params.insideBoundingBox !== "") {
    const boxes = parseGeoBoundingBoxes(params.insideBoundingBox);
    if (boxes.length > 0) {
      siltQuery.inside_bounding_box = boxes;
    }
  }
  if (params.insidePolygon != null && params.insidePolygon !== "") {
    const polys = parseGeoPolygons(params.insidePolygon);
    if (polys.length > 0) {
      siltQuery.inside_polygon = polys;
    }
  }

  if (Array.isArray(context.sort) && context.sort.length > 0) {
    siltQuery.sort = context.sort;
  }

  const hasStored =
    !Array.isArray(indexInfo.stored_fields) || indexInfo.stored_fields.length > 0;
  const wantsNone = (/** @type {unknown} */ names) => Array.isArray(names) && names.length === 0;
  const wanted = (/** @type {unknown} */ names) => {
    const parsed = parseStringListParam(names);
    return parsed && parsed.length > 0 ? parsed : undefined;
  };
  // The engine adds the defaults of the index for whatever this query leaves out, so a default that the
  // request does not want has to be replaced.
  const replaceDefault = (/** @type {string} */ key, /** @type {any} */ value) => {
    if (defaults[key] !== undefined) siltQuery[key] = value;
  };

  let highlight = false;
  if (hasStored && queryLimit > 0) {
    const retrieved = wantsNone(params.attributesToRetrieve)
      ? []
      : (wanted(params.attributesToRetrieve) ?? defaults.attributes_to_retrieve ?? ["*"]);
    if (retrieved.length > 0) {
      siltQuery.attributes_to_retrieve = retrieved;
    } else {
      replaceDefault("attributes_to_retrieve", []);
    }

    const highlighted = wanted(params.attributesToHighlight);
    highlight =
      !wantsNone(params.attributesToHighlight) &&
      (highlighted !== undefined || (defaults.highlight ?? retrieved.length > 0));
    if (highlight) {
      siltQuery.highlight = true;
      if (highlighted) siltQuery.attributes_to_highlight = highlighted;
    } else {
      replaceDefault("highlight", false);
    }

    const snippets = wantsNone(params.attributesToSnippet)
      ? []
      : (wanted(params.attributesToSnippet) ?? defaults.attributes_to_snippet ?? []);
    if (snippets.length > 0) {
      siltQuery.attributes_to_snippet = snippets;
      if (params.snippetEllipsisText != null) {
        siltQuery.snippet_ellipsis_text = String(params.snippetEllipsisText);
      }
    } else {
      replaceDefault("attributes_to_snippet", []);
    }
    if (highlight || snippets.length > 0) {
      siltQuery.highlight_pre_tag = preTag;
      siltQuery.highlight_post_tag = postTag;
    }
  } else {
    replaceDefault("attributes_to_retrieve", []);
    replaceDefault("highlight", false);
    replaceDefault("attributes_to_snippet", []);
  }

  if (policy) {
    siltQuery.candidate_limit = Math.min(siltQuery.candidate_limit, policy.max_candidate_limit);
    siltQuery.facet_limit = Math.min(siltQuery.facet_limit, policy.max_facet_limit);
    const leavesOutLimit =
      explicitLength === null && parseOptionalUint(params.hitsPerPage) === null;
    if (queryOffset > 0 && useOffsetLength && leavesOutLimit) {
      // The engine knows whether the policy makes pages shorter than the default that callers expect.
      delete siltQuery.limit;
    }
    if (!policy.allow_custom_highlight_tags) {
      delete siltQuery.highlight_pre_tag;
      delete siltQuery.highlight_post_tag;
    }
  }

  return {
    siltQuery,
    page: reportedPage,
    hitsPerPage: effectiveHpp,
    offsetLength: useOffsetLength ? { offset: queryOffset, length: queryLimit } : null,
    disableHighlight: !highlight,
    requestedFacets,
    explicitSortFacets,
    preTag,
    postTag,
    rawParams,
  };
}

/**
 * Fallback recursive `_highlightResult` builder when a legacy mock driver returns flat
 * `hit.highlights` instead of structured `hit.highlight_result`.
 * @param {unknown} val
 * @param {string | undefined} flatHl
 * @param {string} preTag
 * @param {string[]} queryWords
 * @param {boolean} [plainText] whether the caller escapes the values
 * @returns {any}
 */
function buildFallbackHighlightNode(val, flatHl, preTag, queryWords, plainText = false) {
  if (typeof val === "string") {
    const hlVal = typeof flatHl === "string" ? flatHl : plainText ? val : escapeHtml(val);
    const matched = Boolean(preTag) && hlVal.includes(preTag);
    const normVal = normalizeJapaneseFacetText(val);
    const matchedWords = matched
      ? queryWords.filter((w) => normVal.includes(normalizeJapaneseFacetText(w)))
      : [];
    const effectiveMatched = matched && matchedWords.length === 0 ? queryWords : matchedWords;
    let matchLevel = "none";
    if (matched) {
      matchLevel =
        queryWords.length > 0 && effectiveMatched.length >= queryWords.length ? "full" : "partial";
    }
    return {
      value: hlVal,
      matchLevel,
      matchedWords: effectiveMatched,
    };
  }
  if (Array.isArray(val)) {
    const items = val
      .map((item) => buildFallbackHighlightNode(item, undefined, preTag, queryWords, plainText))
      .filter((node) => node != null);
    return items.length > 0 ? items : null;
  }
  if (val && typeof val === "object") {
    /** @type {Record<string, any>} */
    const obj = {};
    for (const [k, v] of Object.entries(val)) {
      const node = buildFallbackHighlightNode(v, undefined, preTag, queryWords, plainText);
      if (node != null) obj[k] = node;
    }
    return Object.keys(obj).length > 0 ? obj : null;
  }
  return null;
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
 *   offsetLength?: { offset: number; length: number } | null;
 *   maxTotalWindow?: number;
 *   processingTimeMS: number;
 *   preTag: string;
 *   postTag?: string;
 *   requestedFacets?: string[];
 *   fastFieldBounds?: Record<string, { min: number; max: number }>;
 *   transformHit?: (hit: Record<string, any>, rawSiltHit: Record<string, any>) => Record<string, any>;
 * }} meta
 * @returns {Record<string, any>}
 */
export function formatSiltResponseForAlgolia(siltResponse, meta) {
  const queryWords = meta.query.trim() ? meta.query.trim().split(/\s+/) : [];
  const rawHits = Array.isArray(siltResponse?.hits) ? siltResponse.hits : [];
  const plainText = widgetEscapesHtml(meta.preTag, meta.postTag);
  const asRequested = plainText ? toWidgetNode : (/** @type {any} */ node) => node;

  const hits = rawHits.map((hit) => {
    const fields = hit.fields && typeof hit.fields === "object" ? hit.fields : null;
    /** @type {Record<string, any>} */
    const out = {
      ...fields,
      objectID: hit.external_id_str ?? String(hit.external_id),
      id: hit.external_id,
    };

    out._score = hit.score;
    out._pinned = Boolean(hit.pinned);

    if (hit.highlight_result !== undefined && hit.highlight_result !== null) {
      if (
        typeof hit.highlight_result === "object" &&
        Object.keys(hit.highlight_result).length > 0
      ) {
        out._highlightResult = asRequested(hit.highlight_result);
      }
    } else if (!meta.disableHighlight && fields) {
      const highlights = hit.highlights && typeof hit.highlights === "object" ? hit.highlights : null;
      /** @type {Record<string, any>} */
      const highlightResult = {};
      for (const [key, val] of Object.entries(fields)) {
        const node = buildFallbackHighlightNode(
          val,
          highlights?.[key],
          meta.preTag,
          queryWords,
          plainText,
        );
        if (node != null) {
          highlightResult[key] = node;
        }
      }
      if (Object.keys(highlightResult).length > 0) {
        out._highlightResult = highlightResult;
      }
    }

    if (
      hit.snippet_result &&
      typeof hit.snippet_result === "object" &&
      Object.keys(hit.snippet_result).length > 0
    ) {
      out._snippetResult = asRequested(hit.snippet_result);
    }

    if (hit.ranking_info && typeof hit.ranking_info === "object") {
      out._rankingInfo = hit.ranking_info;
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

  /** @type {Record<string, Record<string, number>>} */
  const ratingFacets = {};
  if (siltResponse?.rating_facets && typeof siltResponse.rating_facets === "object") {
    for (const [field, buckets] of Object.entries(siltResponse.rating_facets)) {
      if (!Array.isArray(buckets)) continue;
      /** @type {Record<string, number>} */
      const cumMap = {};
      /** @type {Map<number, number>} */
      const byStar = new Map();
      let maxStar = 0;
      for (const bucket of buckets) {
        const star = Number(bucket.value);
        const count = Number(bucket.count);
        cumMap[String(star)] = count;
        byStar.set(star, count);
        if (star > maxStar) maxStar = star;
      }
      ratingFacets[field] = cumMap;

      if (!(field in facets) && maxStar > 0) {
        /** @type {Record<string, number>} */
        const perStar = {};
        for (let star = maxStar; star >= 1; star -= 1) {
          const cur = byStar.get(star) ?? 0;
          const above = byStar.get(star + 1) ?? 0;
          const exact = Math.max(0, cur - above);
          if (exact > 0) {
            perStar[String(star)] = exact;
          }
        }
        if (Object.keys(perStar).length > 0) {
          facets[field] = perStar;
        }
      }
    }
  }

  const nbHits = Number(siltResponse?.total_hits ?? 0);
  const maxTotalWindow = paginationWindow(meta.maxTotalWindow);
  const cappedHits = Math.min(nbHits, maxTotalWindow);
  const nbPages =
    meta.hitsPerPage > 0 && maxTotalWindow > 0 ? Math.ceil(cappedHits / meta.hitsPerPage) : 0;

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

  if (meta.offsetLength) {
    result.offset = meta.offsetLength.offset;
    result.length = meta.offsetLength.length;
  }

  const engineStats =
    siltResponse?.facets_stats && typeof siltResponse.facets_stats === "object"
      ? siltResponse.facets_stats
      : null;
  if (engineStats && Object.keys(engineStats).length > 0) {
    /** @type {Record<string, { min: number; max: number; avg: number; sum: number }>} */
    const facetsStats = {};
    for (const [field, stats] of Object.entries(engineStats)) {
      if (stats && typeof stats === "object") {
        facetsStats[field] = {
          min: Number(stats.min),
          max: Number(stats.max),
          avg: Number(stats.avg),
          sum: Number(stats.sum),
        };
      }
    }
    if (Object.keys(facetsStats).length > 0) {
      result.facets_stats = facetsStats;
      // Ensure every field reported in `facets_stats` also has a key in `facets` (even `{}`) so
      // `algoliasearch-helper` attaches `stats` to `disjunctiveFacets` for `rangeInput` / `rangeSlider`.
      for (const field of Object.keys(facetsStats)) {
        if (!(field in result.facets)) {
          result.facets[field] = {};
        }
      }
    }
  } else if (nbHits > 0 && meta.fastFieldBounds && typeof meta.fastFieldBounds === "object") {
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
      for (const field of Object.keys(facetsStats)) {
        if (!(field in result.facets)) {
          result.facets[field] = {};
        }
      }
    }
  }

  if (Object.keys(ratingFacets).length > 0) {
    result.ratingFacets = ratingFacets;
  }

  const baseRc = siltResponse?.rendering_content ?? meta.indexInfo?.rendering_content ?? null;
  const baseOrdering = baseRc?.facetOrdering && typeof baseRc.facetOrdering === "object"
    ? baseRc.facetOrdering
    : {};
  const configuredOrder = Array.isArray(baseOrdering?.facets?.order)
    ? baseOrdering.facets.order.map(String)
    : [];
  const fallbackOrder = Array.isArray(meta.indexInfo?.facet_fields)
    ? meta.indexInfo.facet_fields.map((f) => String(f.name))
    : [];
  const facetOrder = configuredOrder.length > 0 ? configuredOrder : fallbackOrder;
  /** @type {Record<string, any>} */
  const valuesOrdering = {};
  if (baseOrdering.values && typeof baseOrdering.values === "object") {
    for (const [k, v] of Object.entries(baseOrdering.values)) {
      if (v && typeof v === "object") {
        valuesOrdering[k] = { ...v };
      }
    }
  }
  const defaultSort = meta.indexInfo?.search_defaults?.sort_facet_values_by;
  for (const facetName of Object.keys(facets)) {
    const values = valuesOrdering[facetName] ?? {};
    // The index can have another order for a single facet, which only a request replaces.
    const sortRemainingBy = meta.explicitSortFacets ?? values.sortRemainingBy ?? defaultSort;
    if (sortRemainingBy) valuesOrdering[facetName] = { ...values, sortRemainingBy };
  }
  if (facetOrder.length > 0 || Object.keys(valuesOrdering).length > 0) {
    /** @type {Record<string, any>} */
    const facetOrdering = {};
    if (facetOrder.length > 0) {
      facetOrdering.facets = { order: facetOrder };
    }
    if (Object.keys(valuesOrdering).length > 0) {
      facetOrdering.values = valuesOrdering;
    }
    result.renderingContent = { facetOrdering };
  }

  if (Array.isArray(siltResponse?.user_data) && siltResponse.user_data.length > 0) {
    result.userData = siltResponse.user_data;
  }
  if (Array.isArray(siltResponse?.applied_rules) && siltResponse.applied_rules.length > 0) {
    result.appliedRules = siltResponse.applied_rules.map((id) => ({ objectID: String(id) }));
  }
  if (typeof siltResponse?.query_id === "string" && siltResponse.query_id.length > 0) {
    result.queryID = siltResponse.query_id;
  }
  if (typeof siltResponse?.applied_relevancy_strictness === "number") {
    result.appliedRelevancyStrictness = siltResponse.applied_relevancy_strictness;
  }

  return result;
}

/**
 * Extracts hierarchical facet definitions (`{ name, attributes, separator }`) from Silt index
 * metadata (`indexInfo` or `{ info }`), with fallback auto-detection of contiguous `*.lvl0`,
 * `*.lvl1`, ... string facet chains.
 *
 * @param {Record<string, any> | null | undefined} indexInfoOrEnvelope
 * @returns {Array<{ name: string; attributes: string[]; separator: string }>}
 */
export function getHierarchicalFacets(indexInfoOrEnvelope) {
  const info =
    indexInfoOrEnvelope?.info && typeof indexInfoOrEnvelope.info === "object"
      ? indexInfoOrEnvelope.info
      : (indexInfoOrEnvelope ?? {});
  if (Array.isArray(info.hierarchical_facets) && info.hierarchical_facets.length > 0) {
    return info.hierarchical_facets.map((hf) => ({
      name: String(hf.name),
      attributes: Array.isArray(hf.attributes) ? hf.attributes.map(String) : [],
      separator: typeof hf.separator === "string" && hf.separator ? hf.separator : " > ",
    }));
  }

  const facetFields = Array.isArray(info.facet_fields) ? info.facet_fields : [];
  /** @type {Map<string, Map<number, string>>} */
  const grouped = new Map();
  for (const field of facetFields) {
    const name = typeof field === "string" ? field : String(field?.name ?? "");
    const match = /^(.+)\.lvl(\d+)$/.exec(name);
    if (!match) continue;
    const prefix = match[1];
    const lvl = Number.parseInt(match[2], 10);
    if (!grouped.has(prefix)) grouped.set(prefix, new Map());
    grouped.get(prefix).set(lvl, name);
  }

  /** @type {Array<{ name: string; attributes: string[]; separator: string }>} */
  const detected = [];
  for (const [name, levelMap] of grouped.entries()) {
    const attributes = [];
    for (let lvl = 0; lvl < 16; lvl += 1) {
      const attr = levelMap.get(lvl);
      if (!attr) break;
      attributes.push(attr);
    }
    if (attributes.length >= 2) {
      detected.push({ name, attributes, separator: " > " });
    }
  }
  return detected;
}

/**
 * Splits a hierarchical facet path (e.g., `"関東 > 東京都 > 施設"`) into cumulative breadcrumb items.
 *
 * @param {string | null | undefined} path
 * @param {string} [separator=" > "]
 * @returns {Array<{ label: string; value: string }>}
 */
export function getHierarchicalBreadcrumb(path, separator = " > ") {
  if (typeof path !== "string" || !path.trim()) {
    return [];
  }
  const sep = separator || " > ";
  const segments = path.split(sep).map((s) => s.trim()).filter(Boolean);
  /** @type {Array<{ label: string; value: string }>} */
  const items = [];
  for (let i = 0; i < segments.length; i += 1) {
    items.push({
      label: segments[i],
      value: segments.slice(0, i + 1).join(sep),
    });
  }
  return items;
}

/**
 * Normalizes a single facet field entry from either Algolia (`{ label: count }`) or Silt
 * (`Array<{ value, label?, count }>`) into `Array<{ path: string; count: number }>`.
 * @param {unknown} raw
 * @returns {Array<{ path: string; count: number }>}
 */
function normalizeFacetCountEntries(raw) {
  if (Array.isArray(raw)) {
    return raw
      .map((b) => ({
        path: b?.label != null ? String(b.label) : String(b?.value ?? ""),
        count: Number(b?.count ?? 0),
      }))
      .filter((e) => e.path && e.count > 0);
  }
  if (raw && typeof raw === "object") {
    return Object.entries(raw)
      .map(([path, count]) => ({ path, count: Number(count) }))
      .filter((e) => e.path && e.count > 0);
  }
  return [];
}

/**
 * Builds a nested `HierarchicalMenu` tree from flat level facet counts (either Algolia
 * `result.facets` or native Silt `response.facets`).
 *
 * @param {Record<string, any>} facets
 * @param {{
 *   attributes: string[];
 *   separator?: string;
 *   currentPath?: string | null;
 *   rootPath?: string | null;
 *   showParentLevel?: boolean;
 *   limit?: number;
 * }} options
 * @returns {Array<{ label: string; value: string; count: number; isRefined: boolean; data: any[] | null }>}
 */
export function buildHierarchicalTree(facets, options) {
  const attributes = Array.isArray(options?.attributes) ? options.attributes : [];
  if (attributes.length === 0 || !facets || typeof facets !== "object") {
    return [];
  }
  const separator = options.separator || " > ";
  const currentPath = typeof options.currentPath === "string" && options.currentPath ? options.currentPath : null;
  const rootPath = typeof options.rootPath === "string" && options.rootPath ? options.rootPath : null;
  const showParentLevel = options.showParentLevel !== false;
  const limit = typeof options.limit === "number" && options.limit > 0 ? options.limit : Infinity;

  const rootSegments = rootPath ? rootPath.split(separator).filter(Boolean) : [];
  const startLevel = rootSegments.length;
  const currentSegments = currentPath ? currentPath.split(separator).filter(Boolean) : [];

  /**
   * @param {number} level
   * @param {string | null} parentPrefix
   */
  function buildLevel(level, parentPrefix) {
    if (level >= attributes.length) return null;
    const attr = attributes[level];
    const entries = normalizeFacetCountEntries(facets[attr]);
    const prefix = parentPrefix ? `${parentPrefix}${separator}` : null;

    let filtered = entries.filter((e) => (prefix ? e.path.startsWith(prefix) : true));
    if (!showParentLevel && currentSegments.length > level + 1) {
      const targetAncestor = currentSegments.slice(0, level + 1).join(separator);
      filtered = filtered.filter((e) => e.path === targetAncestor);
    }

    filtered.sort((a, b) => b.count - a.count || a.path.localeCompare(b.path));
    if (filtered.length > limit) {
      filtered = filtered.slice(0, limit);
    }

    const nodes = filtered.map((e) => {
      const segs = e.path.split(separator);
      const label = segs[segs.length - 1] ?? e.path;
      const isRefined =
        currentPath === e.path ||
        (currentSegments.length > level &&
          currentSegments.slice(0, level + 1).join(separator) === e.path);
      const children = isRefined ? buildLevel(level + 1, e.path) : null;
      return {
        label,
        value: e.path,
        count: e.count,
        isRefined,
        data: children && children.length > 0 ? children : null,
      };
    });

    return nodes;
  }

  return buildLevel(startLevel, rootPath) ?? [];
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
  if (!label || !normQ) return escapeHtml(label);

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

  if (spans.length === 0) return escapeHtml(label);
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
    out +=
      escapeHtml(label.slice(cursor, start)) +
      preTag +
      escapeHtml(label.slice(start, end)) +
      postTag;
    cursor = end;
  }
  out += escapeHtml(label.slice(cursor));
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
 *   userToken?: string | false;
 *   fetch?: typeof globalThis.fetch;
 * }} options
 * @returns {import("./index.d.ts").InstantSearchClient}
 */
export function createSiltHttpSearchClient(options) {
  if (!options || typeof options.url !== "string" || !options.url.trim()) {
    throw new TypeError("createSiltHttpSearchClient requires `{ url }` pointing to `silt serve`");
  }
  if ("policy" in options) {
    // A caller could leave it out, so only the server can enforce a policy.
    throw new TypeError(
      "createSiltHttpSearchClient takes no `policy`: limit searches with the options of `silt serve`",
    );
  }
  const baseUrl = options.url.replace(/\/+$/, "");
  const fetchImpl = options.fetch ?? globalThis.fetch;
  if (typeof fetchImpl !== "function") {
    throw new TypeError("No `fetch` implementation available; pass `{ fetch }` explicitly");
  }
  assertUserToken("createSiltHttpSearchClient", options);
  const userToken = defaultUserToken(options);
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
        // What a request says itself, such as with `insights`, replaces the default.
        body: JSON.stringify({ requests: requests.map((req) => ({ userToken, ...req })) }),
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
          const facetName = encodeURIComponent(
            String(params.facet ?? params.facetName ?? req.facet ?? req.facetName ?? ""),
          );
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

/** Longest text in a record of a search log, in bytes. */
const MAX_LOG_TEXT_BYTES = 1024;
const MAX_LOG_TAGS = 10;
const MAX_LOG_TAG_CHARS = 100;
const MAX_EVENTS = 1000;
const MAX_EVENT_NAME_CHARS = 64;
/** Most objects or filters of one event. */
const MAX_EVENT_TEXTS = 20;
const MAX_EVENT_TEXT_CHARS = 512;
/** Last millisecond that has a year of four digits. */
const MAX_TIMESTAMP = 253_402_300_799_999;

/**
 * Returns as much of `text` as a record may have.
 * @param {unknown} text
 * @returns {string}
 */
function logText(text) {
  const bytes = new TextEncoder().encode(String(text)).subarray(0, MAX_LOG_TEXT_BYTES);
  // As a stream, because that leaves out half a character at the end.
  return new TextDecoder().decode(bytes, { stream: true });
}

/**
 * Returns `token` as a text if it has only characters that Algolia allows. Others, such as those of an
 * e-mail address, are a sign that it tells who the user is.
 * @param {unknown} token
 * @returns {string | undefined}
 */
function validUserToken(token) {
  const text = typeof token === "number" ? String(token) : token;
  return typeof text === "string" && /^[A-Za-z0-9_=/+-]{1,128}$/.test(text) ? text : undefined;
}

/** @type {string | undefined} */
let pageToken;

/**
 * Returns the user token for the requests of a client that have none, or `undefined`.
 *
 * Search-as-you-type sends a request for every key, and only a token tells which of them belong together.
 * On a server, one client can search for many users, so there is no token by default.
 *
 * @param {{ userToken?: string | false }} options
 * @returns {string | undefined}
 */
function defaultUserToken({ userToken }) {
  if (userToken !== undefined) return userToken || undefined;
  if (typeof document === "undefined") return undefined;
  // Not `randomUUID`, which pages without HTTPS do not have.
  const random = crypto.getRandomValues(new Uint32Array(4));
  pageToken ??= `anonymous-${Array.from(random, (part) => part.toString(16).padStart(8, "0")).join("")}`;
  return pageToken;
}

/**
 * Checks the `userToken` of a client when it is created, because logs leave out one that is not valid.
 * @param {string} creator
 * @param {{ userToken?: unknown }} options
 */
function assertUserToken(creator, { userToken }) {
  const isValid = userToken === undefined || userToken === false || validUserToken(userToken);
  if (!isValid) {
    throw new TypeError(
      `${creator}: \`userToken\` must have 1 to 128 of the characters A-Z, a-z, 0-9, and _=/+-`,
    );
  }
}

/**
 * Reads the events that `search-insights` and the `insights` option of InstantSearch send to
 * `POST /1/events`, and returns them as records for a search log, like `silt serve --search-log`.
 *
 * Like Algolia, it takes either all events or none.
 *
 * @param {any} body Parsed JSON body of the request
 * @param {Iterable<string>} aliases Aliases of the indexes that can have events
 * @returns {import("./index.d.ts").SearchEventRecord[]}
 * @throws {TypeError} If an event is not valid. The message tells which one, and why.
 */
export function parseInsightsEvents(body, aliases) {
  const knownAliases = new Set(aliases);
  const events = body?.events;
  if (!Array.isArray(events) || events.length < 1 || events.length > MAX_EVENTS) {
    throw new TypeError(`\`events\` must be a list of 1 to ${MAX_EVENTS} events`);
  }
  const time = new Date().toISOString();
  /** @type {any[]} */
  const records = [];
  events.forEach((event, position) => {
    // InstantSearch tells Algolia which widgets a page has. That is no event of a user.
    if (event?.eventType === "instantsearch") return;
    const refuse = (/** @type {string} */ reason) => {
      throw new TypeError(`events[${position}]: ${reason}`);
    };
    records.push({ time, severity: "INFO", ...eventRecord(event ?? {}, knownAliases, refuse) });
  });
  return records;
}

/**
 * @param {Record<string, any>} event
 * @param {Set<string>} knownAliases
 * @param {(reason: string) => never} refuse
 */
function eventRecord(event, knownAliases, refuse) {
  const chars = (/** @type {unknown} */ text) => (typeof text === "string" ? [...text].length : 0);
  const texts = (/** @type {string} */ key) => {
    const list = event[key];
    if (list === undefined) return [];
    const isValid =
      Array.isArray(list) &&
      list.length >= 1 &&
      list.length <= MAX_EVENT_TEXTS &&
      list.every((text) => chars(text) >= 1 && chars(text) <= MAX_EVENT_TEXT_CHARS);
    if (isValid) return list;
    return refuse(
      `\`${key}\` must be a list of 1 to ${MAX_EVENT_TEXTS} texts with up to ${MAX_EVENT_TEXT_CHARS} characters`,
    );
  };

  const { eventType, eventSubtype, eventName, index, positions, value, currency, timestamp } = event;
  if (!["click", "conversion", "view"].includes(eventType)) {
    refuse("`eventType` must be click, conversion, or view");
  }
  if (eventSubtype !== undefined && !["addToCart", "purchase"].includes(eventSubtype)) {
    refuse("`eventSubtype` must be addToCart or purchase");
  }
  const nameChars = chars(eventName);
  if (nameChars < 1 || nameChars > MAX_EVENT_NAME_CHARS || /\p{Cc}/u.test(eventName)) {
    refuse(
      `\`eventName\` must have 1 to ${MAX_EVENT_NAME_CHARS} characters without control characters`,
    );
  }
  if (typeof index !== "string" || !index) refuse("`index` must be the name of an index");
  const objectIds = texts("objectIDs");
  const filters = texts("filters");
  if ((objectIds.length === 0) === (filters.length === 0)) {
    refuse("either `objectIDs` or `filters` is needed");
  }
  const { alias } = parseIndexNameAndSort(index, knownAliases);
  if (!knownAliases.has(alias)) refuse(`index alias \`${logText(alias)}\` not found`);

  // A purchase has the IDs in `objectData`, because every object can come from another search.
  const objects = Array.isArray(event.objectData) ? event.objectData : [];
  const givenIds = [event, ...objects].map((it) => it?.queryID).filter((id) => id !== undefined);
  if (!givenIds.every((id) => typeof id === "string" && /^[0-9a-f]{32}$/i.test(id))) {
    refuse("`queryID` must have 32 hexadecimal digits");
  }
  const queryIds = [...new Set(givenIds)];

  const hasPositions =
    Array.isArray(positions) &&
    positions.length === objectIds.length &&
    positions.every((position) => Number.isSafeInteger(position) && position >= 1);
  if (positions !== undefined && !hasPositions) {
    refuse("`positions` must have a number from 1 on for every object");
  }
  const numericText = typeof value === "string" ? value.trim() : JSON.stringify(value);
  const isNumber = NUMERIC_TEXT.test(numericText) && Number.isFinite(Number(value));
  if (value !== undefined && !isNumber) refuse("`value` must be a number");
  if (currency !== undefined && !(typeof currency === "string" && /^[a-z]{3}$/i.test(currency))) {
    refuse("`currency` must have 3 letters");
  }
  const hasTime = Number.isSafeInteger(timestamp) && timestamp >= 0 && timestamp <= MAX_TIMESTAMP;
  if (timestamp !== undefined && !hasTime) {
    refuse("`timestamp` must be in milliseconds since 1970");
  }

  const userToken = validUserToken(event.userToken);
  // Keys without a value are left out, because not every log takes `undefined`.
  return {
    event: eventType,
    event_name: eventName,
    ...(eventSubtype && { event_subtype: eventSubtype }),
    index: alias,
    ...(queryIds.length > 0 && { query_id: queryIds[0] }),
    ...(queryIds.length > 1 && { query_ids: queryIds }),
    ...(objectIds.length > 0 && { object_ids: objectIds }),
    ...(hasPositions && positions.length > 0 && { positions }),
    ...(filters.length > 0 && { filters: filters.map(decodeFilter).join(" AND ") }),
    ...(value !== undefined && { value: Number(value) }),
    ...(currency && { currency: currency.toUpperCase() }),
    ...(hasTime && { client_time: new Date(timestamp).toISOString() }),
    ...(userToken && { user_token: userToken }),
  };
}

/**
 * Decodes a filter such as `brand%3AApple`, as `search-insights` sends it.
 * @param {string} filter
 * @returns {string}
 */
function decodeFilter(filter) {
  try {
    return decodeURIComponent(filter);
  } catch {
    return filter;
  }
}

/**
 * Returns a function that passes the record of a search to `onSearch`, or `null` if the search must not be
 * in a log.
 *
 * @param {import("./index.d.ts").SiltInProcessSearchClientOptions["onSearch"]} onSearch
 * @param {string} alias
 * @param {Record<string, any>} params
 * @param {string | undefined} defaultToken
 * @returns {((severity: string, fields: Record<string, any>) => void) | null}
 */
function searchReporter(onSearch, alias, params, defaultToken) {
  // InstantSearch switches `analytics` off in the additional searches for the counts of a facet, so that
  // only what the user searched for is logged.
  if (!onSearch || params.analytics === false || params.analytics === "false") return null;
  const userToken = validUserToken(params.userToken) ?? defaultToken;
  const tags = (parseStringListParam(params.analyticsTags) ?? [])
    .filter((tag) => tag.length > 0 && [...tag].length <= MAX_LOG_TAG_CHARS)
    .slice(0, MAX_LOG_TAGS);
  // `async` makes a rejected promise of every error, because a search must not fail with its log.
  const report = async (/** @type {any} */ record) => onSearch(record);
  return (severity, fields) => {
    const record = {
      time: new Date().toISOString(),
      severity,
      event: "search",
      ...fields,
      index: logText(alias),
      ...(userToken && { user_token: userToken }),
      ...(tags.length > 0 && { tags }),
    };
    report(record).catch((err) => console.error("`onSearch` failed:", err));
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
 *   infoWithPolicy?: (alias: string, policy: any) => Record<string, any>;
 *   searchWithPolicy?: (alias: string, query: Record<string, any>, policy: any) => Record<string, any>;
 * }} driver
 * @param {import("./index.d.ts").SiltInProcessSearchClientOptions} [options={}]
 * @returns {import("./index.d.ts").InstantSearchClient}
 */
function createInProcessSearchClient(driver, options = {}) {
  const userToken = defaultUserToken(options);
  const now = () => (typeof performance !== "undefined" ? performance.now() : Date.now());
  // `assertOptions` has checked it. Without a policy, this is `undefined`.
  const clientPolicy = options.policy;

  /**
   * Searches as far as the policy of this client allows it.
   * @param {string} alias
   * @param {Record<string, any>} query
   * @param {Record<string, any>} [exceptions] Parts of the policy that do not apply to this search
   */
  function runSearch(alias, query, exceptions) {
    if (!clientPolicy) return driver.search(alias, query);
    return driver.searchWithPolicy(alias, query, { ...clientPolicy, ...exceptions });
  }

  /**
   * Reads the metadata of each index once per call, however many requests a batch has for it.
   * @returns {(alias: string) => { indexInfo: any, policy: any }}
   */
  function indexInfoReader() {
    const known = new Map();
    return (alias) => {
      if (!known.has(alias)) {
        const raw = clientPolicy ? driver.infoWithPolicy(alias, clientPolicy) : driver.info(alias);
        const indexInfo = raw?.info && typeof raw.info === "object" ? raw.info : raw;
        known.set(alias, { indexInfo, policy: clientPolicy && raw.policy });
      }
      return known.get(alias);
    };
  }

  /**
   * Executes a single `searchForFacetValues` or Algolia v5 `type: "facet"` batch request.
   * @param {Record<string, any>} req
   * @param {Set<string>} knownAliases
   * @param {(alias: string) => { indexInfo: any, policy: any }} readInfo
   */
  function executeFacetValuesRequest(req, knownAliases, readInfo) {
    const rawIndexName = String(req.indexName ?? options.defaultAlias ?? "default");
    const { alias: parsedAlias, sort } = parseIndexNameAndSort(rawIndexName, knownAliases);
    const alias = knownAliases.has(parsedAlias)
      ? parsedAlias
      : (options.defaultAlias ?? parsedAlias);

    const params = parseAlgoliaParams(req);
    const facetName = String(params.facet ?? params.facetName ?? req.facet ?? req.facetName ?? "");
    const facetQuery = String(params.facetQuery ?? "");
    const { indexInfo, policy } = readInfo(alias);
    const parsedMax = Number.parseInt(String(params.maxFacetHits ?? 10), 10);
    const maxFacetHits = Math.min(
      Number.isNaN(parsedMax) ? 10 : Math.max(0, parsedMax),
      policy?.max_facet_limit ?? Infinity,
    );
    const customTag = (/** @type {unknown} */ tag) =>
      tag != null && policy?.allow_custom_highlight_tags !== false ? String(tag) : undefined;
    const customPreTag = customTag(params.highlightPreTag);
    const customPostTag = customTag(params.highlightPostTag);
    const forWidget = widgetEscapesHtml(params.highlightPreTag, params.highlightPostTag);

    const translated = translateAlgoliaRequestToSiltQuery(req, { indexInfo, policy, sort });
    /** @type {Record<string, any>} */
    const siltQuery = {
      ...translated.siltQuery,
      limit: 0,
      offset: 0,
      facets: [facetName],
      facet_limit: maxFacetHits,
      attributes_to_retrieve: undefined,
      attributes_to_snippet: undefined,
      snippet_ellipsis_text: undefined,
      highlight: false,
    };
    delete siltQuery.facet_stats;
    delete siltQuery.rating_facets;
    delete siltQuery.get_ranking_info;
    delete siltQuery.click_analytics;
    if (facetQuery.trim().length > 0) {
      siltQuery.facet_query = facetQuery;
    }
    if (policy) {
      // Every match in every value repeats the tags, so the engine has to check their length.
      siltQuery.highlight_pre_tag = customPreTag;
      siltQuery.highlight_post_tag = customPostTag;
    }

    const t0 = now();
    // This search has no hits, and its request comes from a search box that starts out empty.
    const siltResp = runSearch(alias, siltQuery, { allow_empty_query: true });
    const elapsedMs = now() - t0;

    const normQ = normalizeJapaneseFacetText(facetQuery.trim());
    const buckets = Array.isArray(siltResp?.facets?.[facetName])
      ? siltResp.facets[facetName]
      : [];
    const facetHits = [];
    for (const bucket of buckets) {
      if (facetHits.length >= maxFacetHits) break;
      const label = bucket.label != null ? String(bucket.label) : String(bucket.value);
      if (normQ && !normalizeJapaneseFacetText(label).includes(normQ)) {
        continue;
      }
      const highlighted = highlightFacetValue(
        label,
        facetQuery,
        customPreTag ?? "<em>",
        customPostTag ?? "</em>",
      );
      facetHits.push({
        value: label,
        highlighted: forWidget ? toWidgetText(highlighted) : highlighted,
        count: Number(bucket.count),
      });
    }

    return {
      facetHits,
      exhaustiveFacetsCount: true,
      processingTimeMS: Math.max(0, Math.round(elapsedMs)),
    };
  }

  return {
    async search(requestsOrEnvelope) {
      const requests = normalizeRequestsArray(requestsOrEnvelope);
      const knownAliases = new Set(driver.aliases());
      const readInfo = indexInfoReader();

      const results = requests.map((req) => {
        if (String(req?.type ?? "").toLowerCase() === "facet") {
          return executeFacetValuesRequest(req, knownAliases, readInfo);
        }

        const rawIndexName = String(req.indexName ?? options.defaultAlias ?? "default");
        const { alias: parsedAlias, sort } = parseIndexNameAndSort(rawIndexName, knownAliases);
        const alias = knownAliases.has(parsedAlias)
          ? parsedAlias
          : (options.defaultAlias ?? parsedAlias);

        const params = parseAlgoliaParams(req);
        const report = searchReporter(options.onSearch, alias, params, userToken);
        let indexInfo, maxTotalWindow, translated, siltResp, elapsedMs;
        try {
          const info = readInfo(alias);
          indexInfo = info.indexInfo;
          maxTotalWindow = paginationWindow(options.maxTotalWindow, info.policy);
          translated = translateAlgoliaRequestToSiltQuery(req, {
            indexInfo,
            sort,
            maxTotalWindow,
            policy: info.policy,
          });
          const { siltQuery } = translated;

          const t0 = now();
          siltResp = runSearch(alias, report ? { ...siltQuery, log_record: true } : siltQuery);
          elapsedMs = now() - t0;
        } catch (err) {
          const error = logText(/** @type {any} */ (err)?.message ?? err);
          report?.("WARNING", { query: logText(params.query ?? ""), error });
          throw err;
        }
        const durationMs = Math.round(elapsedMs * 1000) / 1000;
        report?.("INFO", { ...siltResp?.log_record, duration_ms: durationMs });

        let fastFieldBounds;
        // Reading the bounds can scan whole columns, and only an answer without its own statistics needs
        // them. They are those of every document, which a policy can keep from callers.
        const lacksStats = !clientPolicy && Object.keys(siltResp?.facets_stats ?? {}).length === 0;
        if (lacksStats && siltResp?.total_hits > 0 && typeof driver.fastFieldBounds === "function") {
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
          offsetLength: translated.offsetLength,
          disableHighlight: translated.disableHighlight,
          maxTotalWindow,
          processingTimeMS: elapsedMs,
          preTag: translated.preTag,
          postTag: translated.postTag,
          requestedFacets: translated.requestedFacets,
          explicitSortFacets: translated.explicitSortFacets,
          indexInfo,
          fastFieldBounds,
          transformHit: options.transformHit,
        });
      });

      return { results };
    },

    async searchForFacetValues(requests) {
      const list = normalizeRequestsArray(requests);
      const knownAliases = new Set(driver.aliases());
      const readInfo = indexInfoReader();
      return list.map((req) => executeFacetValuesRequest(req, knownAliases, readInfo));
    },
  };
}

/**
 * Checks the options of a client when it is created. A `policy` that got lost on the way would let every
 * search through.
 * @param {string} creator
 * @param {any} engine
 * @param {import("./index.d.ts").SiltInProcessSearchClientOptions} options
 */
function assertOptions(creator, engine, options) {
  assertUserToken(creator, options);
  if (options.onSearch !== undefined && typeof options.onSearch !== "function") {
    throw new TypeError(`${creator}: \`onSearch\` must be a function`);
  }
  if (!("policy" in options)) return;
  if (Object.prototype.toString.call(options.policy) !== "[object Object]") {
    throw new TypeError(`${creator}: \`policy\` must be a search policy`);
  }
  const canEnforce = ["searchWithPolicy", "infoWithPolicy"].every(
    (name) => typeof engine[name] === "function",
  );
  if (!canEnforce) {
    throw new TypeError(`${creator}: this version of Silt cannot enforce a \`policy\``);
  }
}

/**
 * Creates an Algolia InstantSearch `searchClient` backed directly by `@shiroemons/silt-wasm`
 * (`SiltWasm` multi-index registry or `SiltSingleIndex`), running 100% client-side with zero server.
 *
 * @param {any} siltWasmOrSingleIndex
 * @param {import("./index.d.ts").SiltInProcessSearchClientOptions} [options={}]
 * @returns {import("./index.d.ts").InstantSearchClient}
 */
export function createSiltWasmSearchClient(siltWasmOrSingleIndex, options = {}) {
  if (!siltWasmOrSingleIndex || typeof siltWasmOrSingleIndex.search !== "function") {
    throw new TypeError(
      "createSiltWasmSearchClient requires a `SiltWasm` or `SiltSingleIndex` instance",
    );
  }

  assertOptions("createSiltWasmSearchClient", siltWasmOrSingleIndex, options);
  const isRegistry = typeof siltWasmOrSingleIndex.aliases === "function";
  if (isRegistry) {
    return createInProcessSearchClient(
      {
        aliases: () => siltWasmOrSingleIndex.aliases(),
        info: (alias) => siltWasmOrSingleIndex.info(alias),
        infoWithPolicy: (alias, policy) => siltWasmOrSingleIndex.infoWithPolicy(alias, policy),
        fastFieldBounds:
          typeof siltWasmOrSingleIndex.fastFieldBounds === "function"
            ? (alias) => siltWasmOrSingleIndex.fastFieldBounds(alias)
            : undefined,
        search: (alias, query) => siltWasmOrSingleIndex.search(alias, query),
        searchWithPolicy: (alias, query, policy) =>
          siltWasmOrSingleIndex.searchWithPolicy(alias, query, policy),
      },
      options,
    );
  }

  const defaultAlias = options.defaultAlias ?? "default";
  return createInProcessSearchClient(
    {
      aliases: () => [defaultAlias],
      info: () => siltWasmOrSingleIndex.info(),
      infoWithPolicy: (_alias, policy) => siltWasmOrSingleIndex.infoWithPolicy(policy),
      fastFieldBounds:
        typeof siltWasmOrSingleIndex.fastFieldBounds === "function"
          ? () => siltWasmOrSingleIndex.fastFieldBounds()
          : undefined,
      search: (_alias, query) => siltWasmOrSingleIndex.search(query),
      searchWithPolicy: (_alias, query, policy) =>
        siltWasmOrSingleIndex.searchWithPolicy(query, policy),
    },
    { ...options, defaultAlias },
  );
}

/**
 * Creates an Algolia InstantSearch `searchClient` backed by a native `@shiroemons/silt`
 * `SiltClient` (Node.js / Bun SQLite extension) for SSR or local server-side rendering.
 *
 * @param {any} siltClient
 * @param {import("./index.d.ts").SiltInProcessSearchClientOptions} [options={}]
 * @returns {import("./index.d.ts").InstantSearchClient}
 */
export function createSiltLocalSearchClient(siltClient, options = {}) {
  if (!siltClient || typeof siltClient.search !== "function") {
    throw new TypeError("createSiltLocalSearchClient requires a `SiltClient` instance");
  }
  assertOptions("createSiltLocalSearchClient", siltClient, options);
  const aliasList = options.aliases ?? (options.defaultAlias ? [options.defaultAlias] : []);
  return createInProcessSearchClient(
    {
      aliases: () => aliasList,
      info: (alias) => siltClient.info(alias),
      infoWithPolicy: (alias, policy) => siltClient.infoWithPolicy(alias, policy),
      search: (alias, query) => siltClient.search(alias, query),
      searchWithPolicy: (alias, query, policy) => siltClient.searchWithPolicy(alias, query, policy),
    },
    options,
  );
}
