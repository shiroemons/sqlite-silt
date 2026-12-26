/**
 * Writes the searches of the demo to Workers Logs.
 *
 * The demo searches in the browser, so Cloudflare would never know what visitors look for. The page
 * sends its records to `/search-log`, and only people with access to the Cloudflare account can read
 * the log. Cloudflare serves the static files itself and runs this Worker for no other path.
 *
 * See `docs/search-log-cloudflare.md`.
 */

const INDEXES = ["places", "catalog"];
const MAX_BYTES = 64 * 1024;
const TEXTS = ["query", "query_normalized", "filters", "sort", "silt_version", "error", "user_token"];
const NUMBERS = ["total_hits", "offset", "limit", "duration_ms"];

export default {
  /** @param {Request} request */
  async fetch(request) {
    const { pathname, origin } = new URL(request.url);
    if (pathname !== "/search-log") return answer(404, "Not Found");
    if (request.method !== "POST" || request.headers.get("Origin") !== origin) return answer(403, "Forbidden");
    // Refuses requests that do not tell their length, too
    const bytes = Number(request.headers.get("Content-Length") ?? Infinity);
    if (bytes > MAX_BYTES) return answer(413, "Too Large");
    try {
      for (const record of readSearches(await request.json())) console.log(record);
      return answer(200, "OK");
    } catch (err) {
      return answer(400, err instanceof Error ? err.message : String(err));
    }
  },
};

/**
 * @param {number} status
 * @param {string} message
 */
function answer(status, message) {
  return Response.json({ status, message }, { status });
}

/**
 * Anybody can send anything here, so only known keys with values of the right type get into the log.
 * @param {unknown} body
 */
function readSearches(body) {
  if (!Array.isArray(body)) throw new TypeError("a list of searches is needed");
  return body
    .filter((it) => INDEXES.includes(it?.index) && typeof it.query === "string")
    .map((it) => {
      /** @type {Record<string, string | number>} */
      const record = { time: new Date(it.time).toISOString(), event: "search", index: it.index };
      for (const key of TEXTS) if (typeof it[key] === "string") record[key] = it[key].slice(0, 1024);
      for (const key of NUMBERS) if (Number.isFinite(it[key])) record[key] = it[key];
      return record;
    });
}
