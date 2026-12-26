# Configuration Guide

Silt has three places for settings. This guide says what belongs where, and how to limit what the clients of your server may search for.

| Place | Who writes it | What it decides | Changes take effect |
| :--- | :--- | :--- | :--- |
| [`schema.toml`](schema-guide.md) | You, when you build the index | Fields, ranking, synonyms, and the defaults of a search | After `silt build` and a reload |
| Search policy | You, on the server | What callers may ask for at most | At once, or when `silt serve` starts again |
| [Query](query-spec.md) | The caller | This one search | At once |

A search takes a value from the query, or else from `[search]` in `schema.toml`, or else from Silt. Defaults that are too large for the policy are lowered to what it allows. The policy then refuses the query if anything in it is beyond a limit.

```mermaid
flowchart LR
    query["Query"] --> merged["Complete query"]
    index["[search] of the index"] -->|"what the query leaves out"| merged
    merged --> policy{"Policy"}
    policy -->|"within the limits"| hits["Hits"]
    policy -->|"beyond a limit"| error["Error"]
```

## Which Setting for Which Purpose

| You want to | Write |
| :--- | :--- |
| Show 24 hits per page everywhere | `[search]` `limit = 24` in `schema.toml` |
| Return the title and the price unless a query says otherwise | `[search]` `attributes_to_retrieve = ["title", "price_yen"]` in `schema.toml` |
| Keep the purchase price from everyone who can search | `allowed_attributes` in the policy, without this attribute. Better: leave it out of the index |
| Allow at most 50 hits per request | `max_limit` in the policy |
| List more than 100 values of a facet | `max_facet_limit` in the policy, and `maxValuesPerFacet` or `facet_limit` in the query |
| Sort this one search by price | `"sort": ["price_yen:asc"]` in the query |

Defaults are not limits: a query can replace each of them. Whatever callers must not do belongs in the policy.

## Limit What Callers May Search For

You need a policy if your server passes on queries, or parts of them, that come from a client. If your own code writes the whole query and only fills in the search words, you do not.

`silt serve` applies its policy to every request. Everywhere else, call the function that takes one:

| You use | Functions with a policy |
| :--- | :--- |
| `silt serve` | [Options of the command](#silt-serve) |
| SQL | `silt_search(alias, query, policy)`, `silt_hits(alias, query, policy)`, `silt_info(alias, policy)` |
| Node.js, Bun | `searchWithPolicy`, `hitsWithPolicy`, `queryJoinWithPolicy`, `infoWithPolicy` |
| WebAssembly, Cloudflare Workers | The same, and `searchAndJoinWithPolicyAsync` |
| InstantSearch without `silt serve` | The `policy` option of `createSiltWasmSearchClient` and `createSiltLocalSearchClient` |
| Go | `SearchWithPolicy`, `SearchJSONWithPolicy`, `HitsWithPolicy`, `HitsJSONWithPolicy`, `QueryJoinWithPolicy`, `InfoWithPolicy` |
| Ruby | `search_with_policy`, `hits_with_policy`, `query_join_with_policy`, `info_with_policy` |
| Rust | `Index::search_with_policy`, and `search_with_policy`, `hits_with_policy`, `info_with_policy` of `silt-rusqlite` |
| Swift, Kotlin | The `policy` argument of `search` |

The functions without a policy still exist and limit nothing. Never pass them a query from a client.

### Write a Policy

```json
{
  "preset": "strict-public",
  "allowed_attributes": ["title", "brand", "price_yen"],
  "max_limit": 24
}
```

- `preset` has the values for everything that the policy leaves out: `"strict-public"` for clients that you do not know, or `"default"`, which also applies without a `preset`. The [query specification](query-spec.md#search-policy-searchpolicy) lists all keys and both sets of values.
- `allowed_attributes` lists what callers may see and use. With `"strict-public"` you have to write it. If everything in the index is public, write `"allow_all_attributes": true` instead.
- `allowed_query_attributes` lists what queries may also use, although hits leave it out, such as a popularity to sort by. It does not keep a value secret.
- `max_offset` alone is enough to change how far callers can page. The window and the number of candidates follow it, unless the policy has `max_total_window` or `max_candidate_limit`, too.

The [security guide](security.md#what-a-searchpolicy-cannot-do) says what a policy cannot do.

### `silt serve`

| Option | Key of the policy |
| :--- | :--- |
| `--strict-public` | `"preset": "strict-public"` |
| `--allowed-attributes title,brand` | `"allowed_attributes": ["title", "brand"]` |
| `--allowed-query-attributes sales_30d` | `"allowed_query_attributes": ["sales_30d"]` |
| `--max-limit 24` | `"max_limit": 24` |
| `--max-offset 500` | `"max_offset": 500` |
| `--max-facet-limit 200` | `"max_facet_limit": 200` |
| `--allow-empty-query`, `--disable-empty-query` | `"allow_empty_query": true`, `false` |
| `--disable-explain` | `"allow_explain": false` |

`silt serve --strict-public` also starts without `--allowed-attributes`. All attributes are public then, and it says so when it starts.

### SQL

```sql
SELECT silt_search('catalog', :query, '{"preset":"strict-public","allowed_attributes":["title","brand"]}');

SELECT h.rank, i.id, i.title, i.stock
FROM silt_hits('catalog', :query, :policy) AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0
ORDER BY h.rank;
```

### Node.js

```js
const policy = { preset: "strict-public", allowed_attributes: ["title", "brand"] };
const response = silt.searchWithPolicy("catalog", JSON.parse(body), policy);
```

For Bun and WebAssembly the call is the same. A Cloudflare Worker can answer the searches of InstantSearch without another server:

```js
const client = createSiltWasmSearchClient(silt, { policy: { ...policy, allow_empty_query: true } });
return Response.json(await client.search(await request.json()));
```

`allow_empty_query` lets InstantSearch fill its first page, for which it sends an empty query.

### Go

```go
policy := silt.SearchPolicy{Preset: silt.PresetStrictPublic, AllowedAttributes: []string{"title", "brand"}}
res, err := client.SearchJSONWithPolicy(ctx, "catalog", string(body), policy)
```

### Ruby

```ruby
policy = { preset: "strict-public", allowed_attributes: %w[title brand] }
res = silt.search_with_policy("catalog", JSON.parse(body), policy)
```

### Rust

```rust
let policy = SearchPolicy::from_strict_json_str(
    r#"{"preset":"strict-public","allowed_attributes":["title","brand"]}"#,
)?;
let query = index.query_from_json_with_policy(body, &policy)?;
let res = index.search_with_policy(&query, &policy)?;
```

### If Something Is Wrong With a Policy

- A search beyond a limit is an error with the reason, such as `limit 51 exceeds policy max_limit 50`. The message is the same everywhere.
- InstantSearch requests are the exception for facets: with a larger `maxValuesPerFacet` they get as many values as `max_facet_limit` allows, without an error. If a list of values ends too early, raise the limit.
- A policy that is missing by mistake is an error, too: `NULL` in SQL, `undefined` or `null` in JavaScript, `nil` in Ruby, or an empty text. So is an unknown key.
- In Swift and Kotlin the policy is an optional argument, and a search without it has no limits. In the C ABI, `NULL` stands for the default policy.
- In Go, an empty `SearchPolicy{}` is the default policy, under which every attribute is public. So is every attribute if `AllowedAttributes` is `nil`, but `PresetStrictPublic` refuses that. An empty list allows no attribute.
- SQL for `queryJoinWithPolicy` and its counterparts in Go and Ruby has to contain `silt_hits(?, ?, ?)`. Without the third argument the search would have no limits, so these functions refuse it.
- The defaults in `[search]` may only use attributes that the policy allows. Otherwise every query that relies on them fails. Call the function for the index information with the policy when your server starts: it returns the limits and defaults that apply.

## Which Settings for Which Setup

| Setup | Settings |
| :--- | :--- |
| Shop with InstantSearch and `silt serve` | `[search]` for the page. `--strict-public --allow-empty-query --allowed-attributes ... --api-key ... --disable-playground --disable-introspection` |
| Your own API in Node.js, Go, or Ruby | `[search]` for the page. A policy with `"strict-public"` if clients send queries |
| Cloudflare Worker | The same. The `.silt` file has to stay where clients cannot download it |
| Search in the browser or in an app | `[search]` only. Users have the file, so no policy can hide anything in it |
| Internal tools | `[search]`. The default policy of `silt serve` is enough |

To see what users search for in each of these setups, read the [search log guide](search-log.md).
