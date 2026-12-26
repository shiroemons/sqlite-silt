# Search Logs on Cloudflare

This guide puts what users search for and click into [Workers Logs](https://developers.cloudflare.com/workers/observability/logs/workers-logs/), the log storage of Cloudflare. Only people with access to your Cloudflare account can read it. The [search log guide](search-log.md) explains search logs in general.

- [Who Does What](#who-does-what)
- [If a Worker Searches](#if-a-worker-searches)
- [If the Browser Searches](#if-the-browser-searches)
- [Clicks](#clicks)
- [Read the Log](#read-the-log)
- [Privacy](#privacy)
- [Longer Than Seven Days](#longer-than-seven-days)

You need `@shiroemons/silt-instantsearch` and `@shiroemons/silt-wasm` from v0.17.0 on. Limits and prices of Cloudflare are those of December 2026.

## Who Does What

Silt describes each search, and your code decides where that goes. Nothing is logged until you write this code:

| Step | Done by |
| :--- | :--- |
| Describe a search | `onSearch` of `@shiroemons/silt-instantsearch` |
| Check and describe a click | `parseInsightsEvents` of `@shiroemons/silt-instantsearch` |
| Write it to the log | `console.log` in your Worker |
| Keep it, search it, count it | Workers Logs |

`console.log` goes to a different place depending on where it runs:

| `console.log` in | Goes to | Who sees it |
| :--- | :--- | :--- |
| A Worker | Workers Logs | People with access to your Cloudflare account |
| A page | The developer tools of the browser | The visitor, and never you |

So the setup depends on where the search runs:

| Your site | Setup |
| :--- | :--- |
| The page asks a Worker, which has the `.silt` file | [If a Worker searches](#if-a-worker-searches) |
| The page loads the `.silt` file and searches itself | [If the browser searches](#if-the-browser-searches) |

## If a Worker Searches

Give `console.log` to `onSearch`. This Worker answers InstantSearch, and logs searches and clicks:

```js
// src/index.mjs
import wasmModule from "@shiroemons/silt-wasm/pkg/silt_wasm_bg.wasm";
import * as pkg from "@shiroemons/silt-wasm/pkg";
import { initSiltWasmSync, SiltWasm } from "@shiroemons/silt-wasm";
import { createSiltWasmSearchClient, parseInsightsEvents } from "@shiroemons/silt-instantsearch";
import shop from "./shop.silt";

initSiltWasmSync(wasmModule, pkg);
const silt = new SiltWasm();
silt.openBytes("shop", shop);

const searchClient = createSiltWasmSearchClient(silt, {
  policy: { preset: "strict-public", allow_empty_query: true, allowed_attributes: ["title", "price_yen"] },
  onSearch: (record) => console.log(record), // writes to Workers Logs
});

export default {
  async fetch(request) {
    const { pathname } = new URL(request.url);
    try {
      const body = await request.json();
      if (pathname !== "/1/events") return Response.json(await searchClient.search(body));
      for (const record of parseInsightsEvents(body, silt.aliases())) console.log(record);
      return Response.json({ status: 200, message: "OK" });
    } catch (err) {
      const message = String(err?.message ?? err);
      return Response.json({ status: 400, message }, { status: 400 });
    }
  },
};
```

```jsonc
// wrangler.jsonc
{
  "name": "shop",
  "main": "src/index.mjs",
  "compatibility_date": "2026-12-01",
  "rules": [{ "type": "Data", "globs": ["**/*.silt"], "fallthrough": true }],
  "observability": { "logs": { "enabled": true, "invocation_logs": false } }
}
```

- Pass the record itself, and not `JSON.stringify(record)`. Workers Logs then makes a field of every key, which you can filter and count by
- [`invocation_logs`](#privacy) is off because these logs can have IP addresses
- This is enough if the page comes from the same Worker, such as from its static assets. Pages from another origin need CORS headers, too
- The clocks of Workers [stand still while code runs](https://developers.cloudflare.com/workers/runtime-apis/performance/), so `duration_ms` is `0` there

Try it with `npx wrangler dev`, which prints the log in your terminal. Then run `npx wrangler deploy`.

## If the Browser Searches

A static site never tells Cloudflare what a visitor searches for, and [static assets do not write to Workers Logs](https://developers.cloudflare.com/workers/observability/logs/workers-logs/#invocation-logs) at all. So the page has to send the records, and a small Worker next to your static files writes them to the log.

**The page** collects records and sends them when the visitor leaves or switches to another tab:

```js
const records = [];

const searchClient = createSiltWasmSearchClient(silt, {
  onSearch(record) {
    const last = records.at(-1);
    const isTyping = last && last.query !== record.query && Date.parse(record.time) - Date.parse(last.time) <= 4000;
    if (isTyping) records.pop(); // `mu` was only on the way to `mug`
    records.push(record);
    if (records.length >= 50) sendRecords();
  },
});

function sendRecords() {
  if (records.length > 0) navigator.sendBeacon("/search-log", JSON.stringify(records.splice(0)));
}

document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "hidden") sendRecords();
});
```

Search-as-you-type searches for every key. The page drops what was typed on the way, so that the numbers in the dashboard are those of real searches. Leave out these lines if you count with [`silt report`](search-log.md#reading-the-log), which does this itself.

**The Worker** takes the records at `/search-log`. Cloudflare serves the files without it, so it only runs for paths that are not a file. The [live demo](../examples/sqlite-silt-demo/README.md#search-log) of Silt works like this, too:

```js
// src/index.mjs
import { parseInsightsEvents } from "@shiroemons/silt-instantsearch";

const INDEXES = ["shop"];
const MAX_BYTES = 64 * 1024;
const TEXTS = ["query", "query_normalized", "query_id", "filters", "sort", "silt_version", "error", "user_token"];
const NUMBERS = ["total_hits", "offset", "limit", "duration_ms"];

export default {
  async fetch(request) {
    const { pathname, origin } = new URL(request.url);
    const read = { "/search-log": readSearches, "/1/events": readEvents }[pathname];
    if (!read) return answer(404, "Not Found");
    if (request.method !== "POST" || request.headers.get("Origin") !== origin) return answer(403, "Forbidden");
    // Refuses requests that do not tell their length, too
    const bytes = Number(request.headers.get("Content-Length") ?? Infinity);
    if (bytes > MAX_BYTES) return answer(413, "Too Large");
    try {
      // In a Worker, this writes to Workers Logs. Visitors cannot see it.
      for (const record of read(await request.json())) console.log(record);
      return answer(200, "OK");
    } catch (err) {
      return answer(400, String(err?.message ?? err));
    }
  },
};

const answer = (status, message) => Response.json({ status, message }, { status });

const readEvents = (body) => parseInsightsEvents(body, INDEXES);

// Anybody can send anything here, so only known keys with values of the right type get into the log.
function readSearches(body) {
  if (!Array.isArray(body)) throw new TypeError("a list of searches is needed");
  return body.filter((it) => INDEXES.includes(it?.index) && typeof it.query === "string").map((it) => {
    const record = { time: new Date(it.time).toISOString(), event: "search", index: it.index };
    for (const key of TEXTS) if (typeof it[key] === "string") record[key] = it[key].slice(0, 1024);
    for (const key of NUMBERS) if (Number.isFinite(it[key])) record[key] = it[key];
    return record;
  });
}
```

```jsonc
// wrangler.jsonc
{
  "name": "shop",
  "main": "src/index.mjs",
  "compatibility_date": "2026-12-01",
  "assets": { "directory": "./public" },
  "observability": { "logs": { "enabled": true, "invocation_logs": false } }
}
```

- **Move your files into `public/`**, so that the source of the Worker is not one of them
- **Made-up records**: The check of `Origin` keeps other websites out, but not a program that pretends to be a browser. Take the numbers as a good estimate. If somebody floods the log, add a [rate limit](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/)
- **Lost records**: A browser that crashes sends nothing, and some content blockers stop beacons. Searches go on in both cases
- **Cost**: Requests to static assets are free. The free plan has [100,000 requests to Workers per day](https://developers.cloudflare.com/workers/platform/pricing/), and a visit needs only a few

## Clicks

Both Workers above take clicks at `/1/events` already. InstantSearch sends them if you set `insights`:

```js
instantsearch({
  indexName: "shop",
  searchClient,
  insights: {
    insightsInitParams: { appId: "silt", apiKey: "silt", host: location.origin },
  },
});
```

**Do not leave out `host`.** Without it, InstantSearch sends the clicks of your users to Algolia. `appId` and `apiKey` can be any text here.

The template of the hits has to call `sendEvent`, and other events such as purchases need code of your own. The [search log guide](search-log.md#clicks-and-conversions) shows both.

## Read the Log

Open your Worker in the [Cloudflare dashboard](https://dash.cloudflare.com/?to=/:account/workers-and-pages) and select **Observability**. New lines appear after 15 to 60 seconds. The [Query Builder](https://developers.cloudflare.com/workers/observability/query-builder/) counts them:

| You want | Filter | Visualization | Group by |
| :--- | :--- | :--- | :--- |
| The most frequent queries | `event` equals `search`, `offset` equals `0` | Count | `query_normalized` |
| Queries without results | The same, and `total_hits` equals `0` | Count | `query_normalized` |
| Searches by day or hour | `event` equals `search`, `offset` equals `0` | Count | None |
| Clicks | `event` equals `click` | Count | `event_name` |

Order by the count, from the highest on, and save the query for the next time. `offset` equals `0` leaves out further pages of the same search.

If a Worker searches, these numbers include what users typed on the way, because it answers every key and does not know what comes next. They show which queries are frequent, but not how many searches there were. `silt report` below does.

To watch searches live, run `npx wrangler tail`.

### With `silt report`

[`silt report`](search-log.md#reading-the-log) shows more than the dashboard, such as the share of searches without results, and what users searched for next. Get the stored lines with the [Cloudflare CLI](https://developers.cloudflare.com/cf/) and [`jq`](https://jqlang.org/), here for the Worker `shop`:

```bash
jq -n --arg worker shop '(now * 1000 | floor) as $to | {
  queryId: "silt-report", view: "events", limit: 2000,
  timeframe: { from: ($to - 7 * 86400000), to: $to },
  parameters: { filters: [{ key: "$metadata.service", operation: "eq", type: "string", value: $worker }] }
}' > query.json

cf o11y telemetry query --body "$(cat query.json)" \
  | jq -c '.events.events[].source | select(.event)' > search.jsonl

silt report --utc-offset +09:00 search.jsonl
```

One request returns [up to 2,000 lines](https://developers.cloudflare.com/workers/observability/query-builder/#limits), the latest first. If you get as many, ask for shorter periods and give all files to `silt report`, or keep the log [in R2](#longer-than-seven-days).

## Privacy

People type names, addresses, and illnesses into search boxes, so read the [privacy section](search-log.md#privacy) of the search log guide as well. On Cloudflare, this matters in addition:

- **Turn off `invocation_logs`**, as above. By default, Workers Logs also keeps every request to the Worker with its headers, which [can have the IP address](https://developers.cloudflare.com/workers/observability/logs/workers-logs/#fetch-request-data) of the visitor. Without them, the status and the CPU time of single requests are gone, too. Errors that your code does not catch are still logged
- **Tell visitors** that you log searches, and what for. This matters most if the browser searches, because nobody expects a page that works offline to send anything
- **Let them switch it off**. For example, do not collect records if `localStorage.getItem("search-log")` is `"off"`, and add a checkbox that sets it
- **Who can read it**: Everybody in your Cloudflare account who may see the Worker. Check the members of the account
- **Deletion**: Workers Logs deletes everything after seven days

## Longer Than Seven Days

Start with Workers Logs alone. Add one of the others when seven days are not enough:

| Product | Good for | Keeps data for | Cost |
| :--- | :--- | :--- | :--- |
| [Workers Logs](https://developers.cloudflare.com/workers/observability/logs/workers-logs/) | Looking at single searches, and simple counts in the dashboard | 7 days | [0.5 GB per day free, or 50 GB per month in the paid plan](https://developers.cloudflare.com/observability/pricing/) |
| [Basin Pipelines](https://developers.cloudflare.com/basin-pipelines/) (formerly Cloudflare Pipelines) into R2 | The complete log, SQL, and `silt report` over months | As long as you want | Paid plan with [50 GB per month](https://developers.cloudflare.com/basin-pipelines/platform/pricing/), and storage in R2 |
| [Analytics Engine](https://developers.cloudflare.com/analytics/analytics-engine/) | Dashboards of large sites | 3 months | [100,000 data points per day free, or 10M per month in the paid plan](https://developers.cloudflare.com/analytics/analytics-engine/pricing/) |

### Basin Pipelines

Create a stream, add it to `wrangler.jsonc`, and send it the same list of `records` that you give to `console.log`. `env` and `ctx` are the second and third argument of `fetch`, and with `waitUntil` the answer does not wait:

```jsonc
"pipelines": [{ "binding": "STREAM", "stream": "<STREAM_ID>" }]
```

```js
if (records.length > 0) ctx.waitUntil(env.STREAM.send(records));
```

- Give the stream a [schema](https://developers.cloudflare.com/basin-pipelines/streams/manage-streams/) that has the keys you want as columns, and none of them as required, because searches and clicks have different keys. A schema cannot be changed later. Without one, each record is in a single column `value`
- The [R2 sink](https://developers.cloudflare.com/basin-pipelines/sinks/available-sinks/r2/) with JSON writes files that `silt report` reads, after `jq -c .value` if there is no schema
- To collect the records of one request in a Worker that searches, create the search client inside `fetch`, with an `onSearch` that adds them to a list

### Analytics Engine

It takes texts and numbers by position and samples them at high rates, so it cannot replace a log:

```js
env.SEARCHES.writeDataPoint({
  indexes: [record.index],
  blobs: [record.query_normalized, record.query],
  doubles: [record.total_hits, record.offset],
});
```

```sql
SELECT blob1 AS query, sum(_sample_interval) AS requests, sumIf(_sample_interval, double1 = 0) AS without_results
FROM searches
WHERE double2 = 0 AND timestamp > NOW() - INTERVAL '7' DAY
GROUP BY query
ORDER BY requests DESC
LIMIT 100
```
