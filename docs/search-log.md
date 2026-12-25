# Search Log Guide

A search log tells what users look for, what they do not find, and what they click. This guide shows how to get one wherever Silt runs, and how to read it.

- [What a Log Looks Like](#what-a-log-looks-like)
- [Which Way for Which Setup](#which-way-for-which-setup)
- [Clicks and Conversions](#clicks-and-conversions)
- [Reading the Log](#reading-the-log)
- [Privacy](#privacy)
- [Compared With Other Engines](#compared-with-other-engines)

Limits and prices of other products are those of December 2026.

## What a Log Looks Like

There is no log unless you switch it on, for `silt serve` with the option `--search-log` or the environment variable `SILT_SEARCH_LOG`. Every search is then one line of JSON, and so is every click, conversion, and view:

```json
{"time":"2026-12-25T03:55:40.811Z","severity":"INFO","event":"search","query":"ﾏｸﾞｶｯﾌﾟ","query_normalized":"まぐかっぷ","query_id":"b583ea3ea16bd78b9832b4166837e163","total_hits":7,"hit_ids":["100007","100000"],"offset":0,"limit":2,"index":"shop","status":200,"duration_ms":1.097,"user_token":"anonymous-1"}
{"time":"2026-12-25T03:55:46.147Z","severity":"INFO","event":"click","event_name":"Hit Clicked","index":"shop","query_id":"b583ea3ea16bd78b9832b4166837e163","object_ids":["100007"],"positions":[1],"user_token":"anonymous-1"}
```

- `query_normalized` is the same for spellings that find the same, so count by it and show `query`
- `query_id` connects a click with its search. Only searches with `click_analytics` have one
- `user_token` is a random ID of a browser or an app. It shows which requests belong together while someone types, so [without it, the numbers are wrong](#user-tokens)
- A key always has the same type and is left out if there is no value, so the lines fit into the columns of a database

The [query specification](query-spec.md#embedded-http-api-silt-serve) describes all keys.

## Which Way for Which Setup

| Where the search runs | How to get the log | Where to keep it |
| :--- | :--- | :--- |
| [Cloud Run](#cloud-run) and other platforms that collect standard output | `silt serve --search-log -` | Cloud Logging |
| [VPS, Docker, Fly.io](#vps-docker-flyio) | `silt serve --search-log <FILE>` | File on a volume |
| [Cloudflare Workers](#cloudflare-workers) | `onSearch` of `@shiroemons/silt-instantsearch` | Workers Logs, and R2 for longer |
| [Your own backend](#your-own-backend) in Go, Ruby, Node.js, Rust, or SQL | `log_record` in the query | Your logger |
| [iOS and Android apps](#ios-and-android-apps) | `log_record` in the query | On the device, until the app sends it |
| [Browser](#browser) with WebAssembly | `onSearch` of `@shiroemons/silt-instantsearch` | Memory, until the page sends it |

### Cloud Run

Write the log to standard output. The startup messages of `silt serve` then go to standard error:

```dockerfile
ENTRYPOINT ["/silt", "serve", "/data/shop.silt", "--host", "0.0.0.0", "--port", "8080", "--strict-public", "--allow-empty-query", "--allowed-attributes", "title,price_yen", "--search-log", "-"]
```

- [Cloud Logging](https://docs.cloud.google.com/run/docs/logging) reads every line as `jsonPayload` and takes `severity` and `time` out of it. It keeps logs for 30 days. The first 50 GiB per project and month are free, and [each further GiB costs $0.50](https://cloud.google.com/stackdriver/pricing)
- To switch the log on or off without a new image, leave out `--search-log` and set the environment variable `SILT_SEARCH_LOG=-` of the service instead
- `silt serve` writes the line before it answers, so nothing is lost when Cloud Run takes the CPU away after a request
- `trace_id` is the last part of `trace` in the request log of Cloud Run, which has the status, the user agent, and the IP address

To read the log with SQL, upgrade the log bucket to [Observability Analytics](https://docs.cloud.google.com/logging/docs/analyze/query-and-view) (formerly Log Analytics), which costs nothing more. This lists the queries with the most requests of a week, and how often they found nothing. It also counts half-typed texts, which [this SQL](#with-sql) leaves out:

```sql
SELECT
  JSON_VALUE(json_payload.query_normalized) AS query,
  COUNT(*) AS requests,
  COUNTIF(CAST(JSON_VALUE(json_payload.total_hits) AS FLOAT64) = 0) AS without_results
FROM `PROJECT_ID.LOCATION._Default._AllLogs`
WHERE resource.type = "cloud_run_revision"
  AND JSON_VALUE(json_payload.event) = "search"
  AND CAST(JSON_VALUE(json_payload.offset) AS FLOAT64) = 0
  AND timestamp > TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 7 DAY)
GROUP BY query
ORDER BY requests DESC
LIMIT 100
```

To join the log with your tables, link a BigQuery dataset to the bucket. A log sink into BigQuery also works, but [the first entry decides the types of its columns](https://docs.cloud.google.com/logging/docs/export/bigquery).

For [`silt report`](#reading-the-log), put the time back into the lines:

```bash
gcloud logging read 'resource.type="cloud_run_revision" AND jsonPayload.event:*' --freshness=7d --format=json \
  | jq -c '.[] | .jsonPayload + {time: .timestamp}' \
  | silt report --utc-offset +09:00 -
```

### VPS, Docker, Fly.io

Append the log to a file on a volume, because the file system of a container is lost with it:

```bash
silt serve /data/shop.silt --search-log /var/log/silt/search.jsonl
```

`silt serve` keeps the file open, so `logrotate` has to copy it:

```text
/var/log/silt/search.jsonl {
    daily
    rotate 30
    copytruncate
    compress
    delaycompress
    missingok
}
```

If something collects the standard output of your containers already, use `--search-log -` instead. If the disk is full, searches go on without a log, and there is one warning on standard error.

### Cloudflare Workers

A Worker searches with `@shiroemons/silt-wasm`. [`@shiroemons/silt-instantsearch`](../sdks/instantsearch/README.md#search-log--click-analytics) makes the records, and this Worker answers InstantSearch in the browser:

```js
import wasmModule from "@shiroemons/silt-wasm/pkg/silt_wasm_bg.wasm";
import * as pkg from "@shiroemons/silt-wasm/pkg";
import { initSiltWasmSync, SiltWasm } from "@shiroemons/silt-wasm";
import { createSiltWasmSearchClient, parseInsightsEvents } from "@shiroemons/silt-instantsearch";
import shop from "./shop.silt";

initSiltWasmSync(wasmModule, pkg);
const silt = new SiltWasm();
silt.openBytes("shop", shop);
const policy = { preset: "strict-public", allow_empty_query: true, allowed_attributes: ["title", "price_yen"] };

export default {
  async fetch(request, env, ctx) {
    const { pathname } = new URL(request.url);
    const records = [];
    let response;
    try {
      const body = await request.json();
      if (pathname === "/1/events") {
        records.push(...parseInsightsEvents(body, silt.aliases()));
        response = Response.json({ status: 200, message: "OK" });
      } else {
        const onSearch = (record) => void records.push(record);
        const client = createSiltWasmSearchClient(silt, { policy, onSearch });
        response = Response.json(await client.search(body));
      }
    } catch (err) {
      const message = String(err?.message ?? err);
      response = Response.json({ status: 400, message }, { status: 400 });
    }
    writeLog(records, env, ctx);
    return response;
  },
};

function writeLog(records, env, ctx) {
  // Workers Logs makes a field of every key. It needs the object for that, and not a text.
  for (const record of records) console.log(record);
  // Only with Basin Pipelines. The answer does not wait for it.
  if (records.length > 0) ctx.waitUntil(env.STREAM.send(records));
}
```

```jsonc
{
  "main": "src/index.mjs",
  "compatibility_date": "2026-12-01",
  "rules": [{ "type": "Data", "globs": ["**/*.silt"], "fallthrough": true }],
  "observability": { "enabled": true, "head_sampling_rate": 1 },
  "pipelines": [{ "binding": "STREAM", "stream": "<STREAM_ID>" }]
}
```

This is enough if the page comes from the same Worker, such as from its static assets. Pages from another origin need CORS headers, too.

Start with Workers Logs alone. Add one of the others when seven days are not enough:

| Product | Good for | Keeps data for | Cost |
| :--- | :--- | :--- | :--- |
| [Workers Logs](https://developers.cloudflare.com/workers/observability/logs/workers-logs/) | Looking at single searches, and simple counts in the dashboard | 7 days | [0.5 GB per day free, or 50 GB per month in the paid plan](https://developers.cloudflare.com/observability/pricing/) |
| [Basin Pipelines](https://developers.cloudflare.com/basin-pipelines/) (formerly Cloudflare Pipelines) into R2 | The complete log, SQL, and `silt report` | As long as you want | Paid plan with [50 GB per month](https://developers.cloudflare.com/basin-pipelines/platform/pricing/), and storage in R2 |
| [Analytics Engine](https://developers.cloudflare.com/analytics/analytics-engine/) | Dashboards of large sites | 3 months | [100,000 data points per day free, or 10M per month in the paid plan](https://developers.cloudflare.com/analytics/analytics-engine/pricing/) |

- **Basin Pipelines**: Create the stream with a [schema](https://developers.cloudflare.com/basin-pipelines/streams/manage-streams/) that has the keys you want as columns, and none of them as required, because searches and clicks have different keys. A schema cannot be changed later. Without one, each record is in a single column `value`. The [R2 sink](https://developers.cloudflare.com/basin-pipelines/sinks/available-sinks/r2/) with JSON writes files that `silt report` reads, after `jq -c .value` if there is no schema
- **Analytics Engine** takes texts and numbers by position and samples them at high rates, so it cannot replace a log:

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

- The clocks of Workers [stand still while code runs](https://developers.cloudflare.com/workers/runtime-apis/performance/), so `duration_ms` is `0` there. Workers Logs has the CPU time of each request instead

### Your Own Backend

With `log_record: true` in the query, the response has a `log_record`. Add what only your backend knows, and give it to your logger:

```js
// Node.js, Bun
const start = performance.now();
const { log_record, ...response } = silt.search("shop", { ...query, log_record: true, click_analytics: true });
const line = { time: new Date(), ...log_record, index: "shop", duration_ms: performance.now() - start, user_token };
console.log(JSON.stringify(line));
```

```ruby
# Ruby
response = silt.search("shop", q: params[:q], log_record: true, click_analytics: true)
line = response.delete(:log_record).merge(time: Time.now.utc.iso8601(3), index: "shop", user_token: session[:search_id])
SEARCH_LOG.info(line.to_json)
```

Go has `Query.LogRecord` and `SearchResponse.LogRecord`, Rust has `Query::log_record` and `SearchLogRecord`, and in SQL it is a key of the JSON. If a client writes the query, set `log_record` in your backend, and do not send the record back.

### iOS and Android Apps

The search runs on the device, so nobody but the app sees it, and Silt never sends anything. Decide first whether you need the searches at all:

| You want | Do this |
| :--- | :--- |
| Recent searches, or better suggestions on the device | Keep the records in the storage of the app. Nothing leaves the device |
| The most frequent queries, with little work | Send `query_normalized` as `search_term` of [`view_search_results`](https://firebase.google.com/docs/reference/android/com/google/firebase/analytics/FirebaseAnalytics.Event) to Firebase Analytics |
| The same log as on your site | Append the records to a file, and send it to your server in batches |

For the last one, use a background task that waits for a network: a background `URLSession` on iOS, and [WorkManager](https://developer.android.com/develop/background-work/background-tasks/persistent) on Android. Delete the lines once the server has them, and limit the size of the file for devices that stay offline.

```swift
struct SearchLine: Encodable {
    let record: SiltSearchLogRecord
    let time = Date()
    let index: String
    let userToken: String  // UUID that the app made when it was installed

    enum CodingKeys: String, CodingKey {
        case time, index
        case userToken = "user_token"
    }

    func encode(to encoder: Encoder) throws {
        try record.encode(to: encoder)
        var line = encoder.container(keyedBy: CodingKeys.self)
        try line.encode(time.ISO8601Format(.init(includingFractionalSeconds: true)), forKey: .time)
        try line.encode(index, forKey: .index)
        try line.encode(userToken, forKey: .userToken)
    }
}

let response = try index.search(SiltQuery(q: text, clickAnalytics: true, logRecord: true))
```

```kotlin
val query = JSONObject().put("q", text).put("click_analytics", true).put("log_record", true)
val response = JSONObject(index.searchJson(query.toString()))
val line = response.getJSONObject("log_record")
    .put("time", Instant.now().toString())
    .put("index", "shop")
    .put("user_token", installationId)
```

An app that sends searches has to say so in the store: as search history in [App Privacy](https://developer.apple.com/app-store/app-privacy-details/) of Apple, and as in-app search history in [Data safety](https://support.google.com/googleplay/android-developer/answer/10787469) of Google Play. Data that stays on the device does not count in either.

### Browser

If the index is in the browser, collect the records of `onSearch` and send them when the user leaves the page:

```js
const records = [];
const searchClient = createSiltWasmSearchClient(silt, { onSearch: (record) => void records.push(record) });

document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "hidden" && records.length > 0) {
    navigator.sendBeacon("/search-log", JSON.stringify(records.splice(0)));
  }
});
```

A beacon can have about 64 KB. `/search-log` is yours, and anybody can send anything to it, so check the size and the keys before you write a line. [`fetchLater()`](https://developer.mozilla.org/en-US/docs/Web/API/Window/fetchLater) also covers a browser that crashes, but not all browsers have it.

## Clicks and Conversions

Searches without a click show what is missing better than searches without hits. `silt serve --search-log` takes events at `POST /1/events`, and `parseInsightsEvents` reads them for a Worker or a backend in JavaScript. The format is that of [Algolia](https://www.algolia.com/doc/rest-api/insights/).

InstantSearch sends events itself:

```js
instantsearch({
  indexName: "shop",
  searchClient,
  insights: {
    insightsInitParams: {
      appId: "silt", // any text
      apiKey: "<the search API key, or any text if the server has none>",
      host: "https://search.example.com",
    },
  },
});
```

**Do not leave out `host`.** Without it, InstantSearch sends the clicks of your users to Algolia.

InstantSearch reports views and clicks on hits if the template calls [`sendEvent`](https://www.algolia.com/doc/guides/building-search-ui/events/js/). For a purchase, send an event of your own with the `query_id` of the search:

```bash
curl https://search.example.com/1/events -H "X-Algolia-API-Key: $SEARCH_KEY" -d '{"events":[{
  "eventType": "conversion", "eventSubtype": "purchase", "eventName": "Order", "index": "shop",
  "objectIDs": ["100007"], "queryID": "b583ea3ea16bd78b9832b4166837e163",
  "value": 1980, "currency": "JPY", "userToken": "anonymous-1"
}]}'
```

### User Tokens

Search-as-you-type sends a request for every key, and only the `user_token` tells which of them are one search. Without it, there seem to be several times as many searches, and the shares of those without results or with a click are far too low:

| Client | Where the token comes from |
| :--- | :--- |
| InstantSearch with a client of `@shiroemons/silt-instantsearch` | A random token of the page, made by the client. `userToken: false` switches it off |
| InstantSearch with `insights` | A random token, made by InstantSearch. It lasts until the page is loaded again, or for months with `useCookie: true`, for which you may need the consent of the user |
| Everything else | You send it in the header `X-User-Token`, or as `user_token` in a log of your own |

The token of the page is only in the memory of the browser. It is there for one visit to one page, so `silt report` counts user tokens, and not people.

## Reading the Log

`silt report` reads one or more logs. Set `--utc-offset` to your time, because the log is in UTC, and a day would otherwise start at 9:00 in Japan. `--since 7d` keeps to the last week:

```console
$ silt report --utc-offset +09:00 search.jsonl
Period           2026-12-18 09:00 to 2026-12-25 08:53 (UTC+09:00)
Requests         218591: shop (218591)
User tokens      60000
Searches         60000
  no results     15006 (25.0%)
  clicked        22924 (38.2%), at position 3.2 on average
  converted      4549 (7.6%)
...
By day
  day         searches  no results  clicked  position  converted
  2026-12-21      8539       25.5%    35.1%       2.8       7.4%
  2026-12-22      8603       25.1%    39.6%       3.3       7.9%
...
Queries without results: add a synonym, or what is missing
  searches  no results  clicked  position  converted  query
      8988      100.0%     0.0%         -       0.0%  電気ケトル
```

What to do about it:

| The report shows | Try this |
| :--- | :--- |
| Queries without results for things that you have | Add [synonyms or other spellings](schema-guide.md). The query after `->` is what the same users tried next |
| Queries without results for things that you do not have | Add them to the catalog, or show something similar with a rule |
| Queries with results but few clicks | Look at the first hits. Change the weights of the fields, or pin better ones with a rule |
| Clicks at high positions | Boost what users click |

`--query` shows one query in detail: its days, which hits users clicked, and what those without a click searched for next. This tells which hits to pin, and later whether that helped:

```console
$ silt report --query 皿 --utc-offset +09:00 search.jsonl
Query            皿
Searches         6033
  no results     0 (0.0%)
  clicked        2185 (36.2%), at position 9.2 on average
  converted      425 (7.0%)

By day
  day         searches  no results  clicked  position  converted
  2026-12-21       852        0.0%    10.9%      10.2       2.1%
  2026-12-22       845        0.0%    45.8%       8.9       9.5%
  2026-12-23       883        0.0%    67.2%       9.0      11.8%
...
Clicked hits
  clicks  position  object ID
     140       4.0  504
     138       1.0  501
...
```

- **Requests while someone types** count as one search if they have the same `user_token` and at most 4 seconds between them. For Japanese, `searchBox({ ignoreCompositionEvents: true })` of InstantSearch sends fewer of them, because it waits until the conversion to kanji is done
- **Your own searches** and those of monitoring stay out of the log with `analytics: false` in InstantSearch, or `?analytics=false` in the URL of other searches. The playground of `silt serve` does that itself
- **Several sites in one log** can be told apart by `analyticsTags`, which are the `tags` of a line
- Other programs can read the numbers from `silt report --json`

The [query specification](query-spec.md#search-log-report-silt-report) says how everything is counted.

### With SQL

Because the log is lines of JSON, databases read it, too. A plain `COUNT(*)` counts requests, so leave out those after which the same user went on typing. This is for SQLite. BigQuery and DuckDB have `LEAD`, too, but other functions for JSON and times:

```sql
-- sqlite3 log.db
CREATE TABLE lines(line TEXT);
.mode ascii
.separator "\x01" "\n"
.import search.jsonl lines

CREATE VIEW log AS
SELECT line->>'time' AS time, line->>'event' AS event, line->>'index' AS index_name,
       line->>'user_token' AS user_token, line->>'query_id' AS query_id,
       line->>'query_normalized' AS query, line->>'total_hits' AS total_hits, line->>'offset' AS first_hit
FROM lines;

.mode box
WITH requests AS (
  SELECT *, LEAD(time) OVER (PARTITION BY index_name, user_token ORDER BY time) AS next_time
  FROM log WHERE event = 'search' AND first_hit = 0
), searches AS (
  SELECT * FROM requests
  WHERE user_token IS NULL OR next_time IS NULL OR (julianday(next_time) - julianday(time)) * 86400 > 4
)
SELECT query, COUNT(*) AS searches, AVG(total_hits = 0) AS no_results_rate,
       AVG(query_id IN (SELECT query_id FROM log WHERE event = 'click')) AS click_through_rate
FROM searches
GROUP BY query
ORDER BY searches DESC
LIMIT 20;
```

## Privacy

People type names, addresses, and illnesses into search boxes. In 2006, AOL published searches under random numbers instead of names, and [journalists still found a user](https://en.wikipedia.org/wiki/AOL_search_log_release).

- Silt never logs IP addresses, and it leaves out user tokens that could be an e-mail address. It cannot know what a query means
- Use a random `user_token`, and never the ID of an account. In browsers, the clients of `@shiroemons/silt-instantsearch` send one by default, which is not stored and changes with every page load
- Limit who can read the log, and delete it when you do not need it any more, such as after 30 days. Keep the numbers of `silt report --json` for longer comparisons
- Tell users what you collect, for what, and who gets it. The GDPR and the Japanese [rules for sending user data to third parties](https://www.soumu.go.jp/main_sosiki/joho_tsusin/d_syohi/gaibusoushin_kiritsu.html) can apply. This guide is no legal advice

## Compared With Other Engines

| Engine | Search log | Clicks |
| :--- | :--- | :--- |
| [Algolia](https://www.algolia.com/doc/guides/search-analytics/concepts/query-aggregation/) | Analytics in the dashboard. Counts the last request of up to 30 seconds of typing | Insights API, `queryID` |
| [Meilisearch](https://www.meilisearch.com/docs/capabilities/analytics/overview) | Analytics in the cloud version | `POST /events`, `queryUid` |
| [Typesense](https://typesense.org/docs/guide/search-analytics.html) | Off by default. Writes popular queries and those without hits into collections, after a pause of 4 seconds | Events by query |
| [Elasticsearch](https://www.elastic.co/docs/deploy-manage/monitor/logging-configuration/query-logs) | Off by default. One line of JSON per query | None in the log |
| [User Behavior Insights](https://github.com/o19s/ubi) | Open schema for queries and events, with `query_id` | Events by `query_id` |
| Silt | Off by default. One line of JSON per search, in every environment | Format of the Insights API, `query_id` |

Silt keeps the raw requests in the log and puts them together in the report, because the rule for that can change later, and lines that were never written cannot come back.
