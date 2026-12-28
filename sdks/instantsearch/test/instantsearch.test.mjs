import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { libraryFilename, loadSilt } from "../../js/src/index.mjs";
import {
  buildHierarchicalTree,
  createSiltHttpSearchClient,
  createSiltLocalSearchClient,
  createSiltWasmSearchClient,
  formatSiltResponseForAlgolia,
  getHierarchicalBreadcrumb,
  getHierarchicalFacets,
  parseAlgoliaParams,
  parseInsightsEvents,
  parseIndexNameAndSort,
  translateAlgoliaRequestToSiltQuery,
} from "../src/index.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..", "..", "..");

function findSiltCli() {
  const candidates = ["debug", "release"]
    .map((profile) => path.join(repoRoot, "target", profile, "silt"))
    .filter((bin) => fs.existsSync(bin))
    .map((bin) => ({ bin, mtimeMs: fs.statSync(bin).mtimeMs }))
    .sort((a, b) => b.mtimeMs - a.mtimeMs);
  return candidates[0]?.bin ?? null;
}

function findNewestSiltLib() {
  const filename = libraryFilename();
  const candidates = ["debug", "release", "release-ext"]
    .map((profile) => path.join(repoRoot, "target", profile, filename))
    .filter((lib) => fs.existsSync(lib))
    .map((lib) => ({ lib, mtimeMs: fs.statSync(lib).mtimeMs }))
    .sort((a, b) => b.mtimeMs - a.mtimeMs);
  return candidates[0]?.lib ?? undefined;
}

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      if (!addr || typeof addr === "string") {
        srv.close();
        reject(new Error("failed to allocate free TCP port"));
        return;
      }
      const { port } = addr;
      srv.close(() => resolve(port));
    });
    srv.on("error", reject);
  });
}

async function waitForHealth(url, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`${url}/health`);
      if (res.ok) return;
    } catch {
      // retry until ready
    }
    await new Promise((r) => setTimeout(r, 50));
  }
  throw new Error(`Timed out waiting for ${url}/health`);
}

test("field names from a request cannot change the prototype of other objects", () => {
  const { siltQuery } = translateAlgoliaRequestToSiltQuery({
    params: { numericFilters: ["__proto__>=5"], facetFilters: ["constructor:x"] },
  });
  assert.equal({}.gte, undefined);
  assert.equal(
    JSON.stringify(siltQuery.filter),
    '{"constructor":["x"],"__proto__":{"gte":5}}',
  );
});

test("facet and numeric filters on the same field both apply", () => {
  const { siltQuery } = translateAlgoliaRequestToSiltQuery({
    params: { facetFilters: ["size:10"], numericFilters: ["size>=5", "price<100"] },
  });
  assert.deepEqual(siltQuery.filter, { size: [10], price: { lt: 100 } });
  assert.deepEqual(siltQuery.filter_expr, { op: "numeric", field: "size", cmp: "gte", value: 5 });
});

test("numeric filters accept the same numbers as the server", () => {
  const filterOf = (atom) =>
    translateAlgoliaRequestToSiltQuery({ params: { numericFilters: [atom] } }).siltQuery.filter;
  assert.deepEqual(filterOf("price >= 1e3"), { price: { gte: 1000 } });
  assert.deepEqual(filterOf("price<.5"), { price: { lt: 0.5 } });
  assert.deepEqual(filterOf("price > -2.50"), { price: { gt: -2.5 } });
  assert.deepEqual(filterOf("price:-1 TO 2E1"), { price: { gte: -1, lte: 20 } });
  assert.equal(filterOf("price>=abc"), undefined);
});

test("long texts of digits take no quadratic time", () => {
  const digits = `${"1".repeat(1_000_000)}x`;
  const event = { eventType: "conversion", eventName: "a", index: "shop", objectIDs: ["1"], value: digits };
  assert.throws(() => parseInsightsEvents({ events: [event] }, ["shop"]), /`value` must be a number/);
  for (const atom of [`price>=${digits}`, `price:${digits} to 5`, `price:5 to ${digits}`]) {
    const { siltQuery } = translateAlgoliaRequestToSiltQuery({ params: { numericFilters: [atom] } });
    assert.equal(siltQuery.filter, undefined);
  }
});

test("numeric filters keep integers that JavaScript would round", () => {
  const queryOf = (numericFilters) =>
    translateAlgoliaRequestToSiltQuery({ params: { numericFilters } }).siltQuery;
  const equals = { op: "numeric", field: "id", cmp: "eq", value: "9007199254740993" };

  const simple = queryOf(["id = 9007199254740993", "price<100"]);
  assert.deepEqual(simple.filter, { price: { lt: 100 } });
  assert.deepEqual(simple.filter_expr, equals);

  const either = queryOf([["id=9007199254740993", "id:-9007199254740993 to -9007199254740991"]]);
  assert.deepEqual(either.filter_expr, {
    op: "or",
    filters: [
      equals,
      { op: "numeric_range", field: "id", gte: "-9007199254740993", lte: -9007199254740991 },
    ],
  });
});

test("a batch reads index metadata once and bounds only without statistics", async () => {
  const calls = { info: 0, bounds: 0 };
  const client = createSiltWasmSearchClient({
    aliases: () => ["a"],
    info: () => {
      calls.info += 1;
      return { facet_fields: [], fast_fields: ["price"] };
    },
    fastFieldBounds: () => {
      calls.bounds += 1;
      return { price: { min: 1, max: 3 } };
    },
    search: (_alias, query) => ({
      total_hits: 1,
      hits: [],
      facets_stats: query.q === "stats" ? { price: { min: 1, max: 2, avg: 1.5, sum: 3 } } : {},
    }),
  });
  const request = (query) => ({ indexName: "a", params: { query, facets: ["price"] } });

  const withStats = await client.search([request("stats"), request("stats")]);
  assert.deepEqual(calls, { info: 1, bounds: 0 });
  assert.equal(withStats.results[0].facets_stats.price.max, 2);

  const without = await client.search([request("")]);
  assert.deepEqual(calls, { info: 2, bounds: 1 });
  assert.equal(without.results[0].facets_stats.price.max, 3);
});

test("encoded search text matches JSON params", () => {
  for (const query of ['"cable USB-C"', "true", "false", "[1]", "{}"]) {
    const text = { query, facetQuery: "true", filters: "false" };
    const params = new URLSearchParams({
      ...text,
      advancedSyntax: "true",
      facets: '["brand"]',
    }).toString();
    assert.deepEqual(
      parseAlgoliaParams({ params }),
      parseAlgoliaParams({ params: { ...text, advancedSyntax: true, facets: ["brand"] } }),
    );
  }
});

test("parseIndexNameAndSort & translateAlgoliaRequestToSiltQuery", () => {
  assert.deepEqual(parseIndexNameAndSort("places:population:desc"), {
    alias: "places",
    sort: ["population:desc"],
  });
  assert.deepEqual(parseIndexNameAndSort("places:population:desc", new Set(["places:population:desc"])), {
    alias: "places:population:desc",
    sort: [],
  });

  const parsed = parseAlgoliaParams({
    indexName: "places",
    params:
      "query=%E5%AF%8C%E5%A3%AB%E5%B1%B1&facets=%5B%22prefecture%22%2C%22elevation_m%22%5D&facetFilters=%5B%5B%22prefecture%3A%E9%9D%99%E5%B2%A1%E7%9C%8C%22%5D%5D&numericFilters=%5B%22elevation_m%3E%3D1000%22%2C%22elevation_m%3C%3D4000%22%5D&page=1&hitsPerPage=10",
  });
  assert.equal(parsed.query, "富士山");
  assert.deepEqual(parsed.facets, ["prefecture", "elevation_m"]);

  const translated = translateAlgoliaRequestToSiltQuery(
    { indexName: "places", params: parsed },
    {
      indexInfo: {
        facet_fields: [{ name: "prefecture" }],
        facet_dictionaries: { prefecture: ["静岡県", "東京都"] },
        stored_fields: ["name", "prefecture", "elevation_m"],
      },
      sort: ["elevation_m:desc"],
    },
  );
  assert.equal(translated.siltQuery.q, "富士山");
  assert.equal(translated.siltQuery.offset, 10);
  assert.equal(translated.siltQuery.limit, 10);
  assert.deepEqual(translated.siltQuery.facets, ["prefecture"]);
  assert.deepEqual(translated.siltQuery.filter, {
    prefecture: ["静岡県"],
    elevation_m: { gte: 1000, lte: 4000 },
  });
  assert.deepEqual(translated.siltQuery.sort, ["elevation_m:desc"]);

  const formatted = formatSiltResponseForAlgolia(
    {
      total_hits: 1,
      hits: [
        {
          external_id: 1,
          score: 3.5,
          pinned: false,
          fields: { name: "富士山", elevation_m: 3776, objectID: "shared", id: 42 },
          highlights: { name: "<mark>富士山</mark>" },
        },
      ],
      facets: { prefecture: [{ value: 0, label: "静岡県", count: 1 }] },
    },
    {
      indexName: "places",
      query: "富士山",
      page: 0,
      hitsPerPage: 10,
      processingTimeMS: 1.2,
      preTag: "<mark>",
      requestedFacets: ["prefecture", "elevation_m"],
      fastFieldBounds: { elevation_m: { min: 10, max: 3776 } },
    },
  );
  assert.equal(formatted.nbHits, 1);
  assert.equal(formatted.hits[0].objectID, "1");
  assert.equal(formatted.hits[0].id, 1);
  assert.equal(formatted.hits[0].name, "富士山");
  assert.equal(formatted.hits[0]._highlightResult.name.matchLevel, "full");
  // algoliasearch-helper requires `facets[field]` (even `{}`) alongside `facets_stats[field]`
  // so `rangeInput` / `rangeSlider` widgets receive dynamic min/max bounds.
  assert.deepEqual(formatted.facets, { prefecture: { 静岡県: 1 }, elevation_m: {} });
  assert.equal(formatted.facets_stats.elevation_m.max, 3776);
});

test("createSiltHttpSearchClient E2E against `silt serve`", async () => {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-is-e2e-"));
  const csvPath = path.join(tmpDir, "places.csv");
  const indexPath = path.join(tmpDir, "places.silt");

  fs.writeFileSync(
    csvPath,
    [
      "name,name_ja,prefecture,category,elevation_m",
      "Mount Fuji,富士山 ふじさん,静岡県,山・地形,3776",
      "Mount Takao,高尾山 たかおさん,東京都,山・地形,599",
      "Shibuya,渋谷 しぶや,東京都,都市・集落,35",
      "Kiyomizu-dera,清水寺 きよみずでら,京都府,寺社・施設,150",
    ].join("\n"),
    "utf8",
  );

  execFileSync(siltBin, ["build", "--no-encrypt", "--source", csvPath, "--store", "--out", indexPath]);

  const port = await getFreePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  const child = spawn(
    siltBin,
    ["serve", indexPath, "--alias", "places", "--host", "127.0.0.1", "--port", String(port)],
    { stdio: "ignore" },
  );

  try {
    await waitForHealth(baseUrl);
    const searchClient = createSiltHttpSearchClient({ url: baseUrl });

    // Multi-search batch: main query + disjunctive facet query + sort replica
    const multiResp = await searchClient.search([
      {
        indexName: "places:elevation_m:desc",
        params:
          "query=&facets=%5B%22prefecture%22%2C%22category%22%2C%22elevation_m%22%5D&hitsPerPage=10&page=0&numericFilters=%5B%22elevation_m%3E%3D100%22%5D",
      },
      {
        indexName: "places",
        params: {
          query: "ふじさん",
          facets: ["prefecture"],
          highlightPreTag: "__ais-highlight__",
          highlightPostTag: "__/ais-highlight__",
          hitsPerPage: 5,
        },
      },
    ]);

    assert.equal(multiResp.results.length, 2);
    const sortedRes = multiResp.results[0];
    assert.equal(sortedRes.nbHits, 3);
    assert.equal(sortedRes.hits[0].elevation_m, 3776);
    assert.equal(sortedRes.hits[1].elevation_m, 599);
    assert.equal(sortedRes.hits[2].elevation_m, 150);
    assert.equal(sortedRes.facets_stats.elevation_m.max, 3776);

    const fujiRes = multiResp.results[1];
    assert.equal(fujiRes.nbHits, 1);
    assert.equal(fujiRes.hits[0].prefecture, "静岡県");
    assert.ok(fujiRes.hits[0]._highlightResult.name_ja.value.includes("__ais-highlight__"));

    // searchForFacetValues
    const sffv = await searchClient.searchForFacetValues([
      {
        indexName: "places",
        params: {
          facetName: "prefecture",
          facetQuery: "東京",
          maxFacetHits: 5,
        },
      },
    ]);
    assert.equal(sffv.length, 1);
    assert.equal(sffv[0].facetHits.length, 1);
    assert.equal(sffv[0].facetHits[0].value, "東京都");
    assert.equal(sffv[0].facetHits[0].count, 2);
  } finally {
    child.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("createSiltLocalSearchClient & createSiltWasmSearchClient shape", async () => {
  const mockLocal = {
    info: () => ({
      alias: "demo",
      info: {
        facet_fields: [{ name: "category" }],
        facet_dictionaries: { category: ["山・地形"] },
        stored_fields: ["name", "category"],
      },
    }),
    search: (_alias, query) => ({
      total_hits: 1,
      hits: [
        {
          external_id: 42,
          score: 5.0,
          pinned: false,
          fields: { name: "富士山", category: "山・地形" },
          highlights: query.highlight ? { name: "<em>富士山</em>" } : undefined,
        },
      ],
      facets: { category: [{ value: 0, label: "山・地形", count: 1 }] },
    }),
  };

  const localClient = createSiltLocalSearchClient(mockLocal, {
    defaultAlias: "demo",
    aliases: ["demo"],
  });
  const res = await localClient.search([{ indexName: "demo", params: { query: "富士山", facets: ["*"] } }]);
  assert.equal(res.results[0].hits[0].objectID, "42");
  assert.equal(res.results[0].facets.category["山・地形"], 1);

  const wasmMock = {
    aliases: () => ["demo"],
    info: () => mockLocal.info(),
    fastFieldBounds: () => ({ elevation_m: { min: 10, max: 3776 } }),
    search: (alias, q) => mockLocal.search(alias, q),
  };
  const wasmClient = createSiltWasmSearchClient(wasmMock);
  const wasmRes = await wasmClient.search({
    requests: [{ indexName: "demo", query: "富士山", facets: ["category", "elevation_m"] }],
  });
  assert.equal(wasmRes.results[0].nbHits, 1);
  assert.equal(wasmRes.results[0].facets_stats.elevation_m.max, 3776);

  const sffvRes = await wasmClient.searchForFacetValues([
    { indexName: "demo", params: { facetName: "category", facetQuery: "山" } },
  ]);
  assert.equal(sffvRes[0].facetHits[0].value, "山・地形");
  assert.equal(sffvRes[0].facetHits[0].highlighted, "<em>山</em>・地形");

  // Kana-folded and half-width dakuten facet value highlighting
  const kanaWasmMock = {
    aliases: () => ["demo"],
    info: () => ({
      alias: "demo",
      info: {
        facet_fields: [{ name: "city_kana" }],
        facet_dictionaries: { city_kana: ["ホッカイドウ", "ﾏｸﾞｶｯﾌﾟ", "トキオ トキオ"] },
        stored_fields: ["city_kana"],
      },
    }),
    search: () => ({
      total_hits: 3,
      hits: [],
      facets: {
        city_kana: [
          { value: 0, label: "ホッカイドウ", count: 5 },
          { value: 1, label: "ﾏｸﾞｶｯﾌﾟ", count: 3 },
          { value: 2, label: "トキオ トキオ", count: 2 },
        ],
      },
    }),
  };
  const kanaClient = createSiltWasmSearchClient(kanaWasmMock);
  const kanaSffv = await kanaClient.searchForFacetValues([
    { indexName: "demo", params: { facetName: "city_kana", facetQuery: "ほっかい" } },
    { indexName: "demo", params: { facetName: "city_kana", facetQuery: "まぐ" } },
    { indexName: "demo", params: { facetName: "city_kana", facetQuery: "ときお" } },
  ]);
  assert.equal(kanaSffv[0].facetHits[0].highlighted, "<em>ホッカイ</em>ドウ");
  assert.equal(kanaSffv[1].facetHits[0].highlighted, "<em>ﾏｸﾞ</em>ｶｯﾌﾟ");
  assert.equal(kanaSffv[2].facetHits[0].highlighted, "<em>トキオ</em> <em>トキオ</em>");
});

test("hierarchical helpers: getHierarchicalFacets, getHierarchicalBreadcrumb, buildHierarchicalTree", () => {
  // Explicit metadata
  const fromMeta = getHierarchicalFacets({
    info: {
      hierarchical_facets: [
        { name: "area", attributes: ["area.lvl0", "area.lvl1", "area.lvl2"], separator: " > " },
      ],
    },
  });
  assert.deepEqual(fromMeta, [
    { name: "area", attributes: ["area.lvl0", "area.lvl1", "area.lvl2"], separator: " > " },
  ]);

  // Auto-detection fallback when metadata omits hierarchical_facets
  const detected = getHierarchicalFacets({
    facet_fields: [
      { name: "categories.lvl0" },
      { name: "categories.lvl1" },
      { name: "categories.lvl2" },
      { name: "brand" },
    ],
  });
  assert.deepEqual(detected, [
    {
      name: "categories",
      attributes: ["categories.lvl0", "categories.lvl1", "categories.lvl2"],
      separator: " > ",
    },
  ]);

  // Breadcrumb splitting
  assert.deepEqual(getHierarchicalBreadcrumb("関東 > 東京都 > 施設"), [
    { label: "関東", value: "関東" },
    { label: "東京都", value: "関東 > 東京都" },
    { label: "施設", value: "関東 > 東京都 > 施設" },
  ]);
  assert.deepEqual(getHierarchicalBreadcrumb(null), []);

  // Nested tree from Algolia facets map (showParentLevel: true vs false, rootPath)
  const algoliaFacets = {
    "area.lvl0": { 関東: 3, 近畿: 1 },
    "area.lvl1": { "関東 > 東京都": 2, "関東 > 神奈川県": 1, "近畿 > 京都府": 1 },
    "area.lvl2": { "関東 > 東京都 > 施設": 1, "関東 > 東京都 > 山": 1 },
  };
  const tree = buildHierarchicalTree(algoliaFacets, {
    attributes: ["area.lvl0", "area.lvl1", "area.lvl2"],
    currentPath: "関東 > 東京都",
    showParentLevel: true,
  });
  assert.equal(tree.length, 2);
  assert.equal(tree[0].label, "関東");
  assert.equal(tree[0].isRefined, true);
  assert.equal(tree[0].data.length, 2);
  assert.equal(tree[0].data[0].label, "東京都");
  assert.equal(tree[0].data[0].isRefined, true);
  assert.equal(tree[0].data[0].data.length, 2);

  const subtree = buildHierarchicalTree(algoliaFacets, {
    attributes: ["area.lvl0", "area.lvl1", "area.lvl2"],
    rootPath: "関東",
    currentPath: "関東 > 東京都",
  });
  assert.equal(subtree.length, 2);
  assert.equal(subtree[0].label, "東京都");
  assert.equal(subtree[0].data.length, 2);

  // Also works with native Silt FacetBucket[] responses
  const siltFacets = {
    "area.lvl0": [{ value: 0, label: "関東", count: 3 }],
    "area.lvl1": [{ value: 0, label: "関東 > 東京都", count: 2 }],
  };
  const siltTree = buildHierarchicalTree(siltFacets, {
    attributes: ["area.lvl0", "area.lvl1"],
    currentPath: "関東",
  });
  assert.equal(siltTree[0].data[0].value, "関東 > 東京都");
});

test("translateAlgoliaRequestToSiltQuery handles facet-only subqueries and escaped hyphens", () => {
  const translated = translateAlgoliaRequestToSiltQuery(
    {
      indexName: "places",
      params:
        'analytics=false&attributesToRetrieve=%5B%5D&facets=%22area.lvl0%22&facetFilters=%5B%5B%22area.lvl0%3A%5C%5C-Special%22%5D%5D&hitsPerPage=0&query=%E6%9D%B1%E4%BA%AC',
    },
    {
      indexInfo: {
        facet_fields: [{ name: "area.lvl0" }],
        facet_dictionaries: { "area.lvl0": ["-Special", "関東"] },
        stored_fields: ["name"],
      },
    },
  );
  assert.equal(translated.siltQuery.limit, 0);
  assert.equal(translated.siltQuery.attributes_to_retrieve, undefined);
  assert.equal(translated.siltQuery.highlight, undefined);
  assert.deepEqual(translated.siltQuery.facets, ["area.lvl0"]);
  assert.deepEqual(translated.siltQuery.filter, { "area.lvl0": ["-Special"] });
});

test("the candidate pool covers the pagination window on every page", () => {
  const poolFor = (params, context) =>
    translateAlgoliaRequestToSiltQuery({ indexName: "places", params }, context).siltQuery
      .candidate_limit;

  assert.equal(poolFor({ page: 0 }), 1000);
  assert.equal(poolFor({ page: 49 }), 1000);
  assert.equal(poolFor({ page: 0 }, { maxTotalWindow: 2400 }), 2400);
  // A small window must not leave boosts with fewer candidates to re-rank than the engine default.
  assert.equal(poolFor({ page: 0 }, { maxTotalWindow: 45 }), 500);
  // `candidate_limit: 0` lifts the limit, and JSON has no way to write `Infinity`.
  assert.equal(poolFor({ page: 0 }, { maxTotalWindow: Number.POSITIVE_INFINITY }), 0);
});

test("every page counted by nbPages is full and no record repeats", async () => {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-is-pages-"));
  const jsonlPath = path.join(tmpDir, "catalog.jsonl");
  const schemaPath = path.join(tmpDir, "schema.toml");
  const indexPath = path.join(tmpDir, "catalog.silt");

  const lines = Array.from({ length: 2600 }, (_, i) =>
    JSON.stringify({
      id: i + 1,
      title: `Gadget ${i + 1}`,
      brand: i % 7 === 0 ? "Rare" : "Common",
      price_yen: (i * 37) % 2600,
    }),
  );
  fs.writeFileSync(jsonlPath, `${lines.join("\n")}\n`, "utf8");
  fs.writeFileSync(
    schemaPath,
    `
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 1.0
store = true

[[fields.facet]]
name = "brand"
type = "string"

[[fields.fast]]
name = "price_yen"
type = "i64"
`,
    "utf8",
  );
  execFileSync(siltBin, [
    "build",
    "--no-encrypt",
    "--config",
    schemaPath,
    "--source",
    jsonlPath,
    "--out",
    indexPath,
  ]);

  const port = await getFreePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  // 2400 is above the default `SearchPolicy::max_candidate_limit` of 2000.
  const child = spawn(
    siltBin,
    ["serve", indexPath, "--alias", "catalog", "--port", String(port), "--max-offset", "2400"],
    { stdio: "ignore" },
  );
  const db = new DatabaseSync(":memory:", { allowExtension: true });
  /** @type {any} */
  let wasmRegistry = null;

  try {
    await waitForHealth(baseUrl);
    const siltClient = loadSilt(db, { libraryPath: findNewestSiltLib() });
    siltClient.open("catalog", indexPath);
    const cases = [
      { name: "http", window: 2400, client: createSiltHttpSearchClient({ url: baseUrl }) },
      {
        name: "local",
        window: 2400,
        client: createSiltLocalSearchClient(siltClient, {
          defaultAlias: "catalog",
          aliases: ["catalog"],
          maxTotalWindow: 2400,
        }),
      },
      {
        name: "local with the default window",
        window: 1000,
        client: createSiltLocalSearchClient(siltClient, {
          defaultAlias: "catalog",
          aliases: ["catalog"],
        }),
      },
    ];
    const wasmFilePath = path.resolve(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");
    if (fs.existsSync(wasmFilePath)) {
      const wasmMod = await import("../../wasm/src/index.mjs");
      await wasmMod.initSiltWasm(fs.readFileSync(wasmFilePath));
      wasmRegistry = new wasmMod.SiltWasm();
      wasmRegistry.openBytes("catalog", fs.readFileSync(indexPath));
      cases.push({
        name: "wasm with the default window",
        window: 1000,
        client: createSiltWasmSearchClient(wasmRegistry, { defaultAlias: "catalog" }),
      });
    }

    const hitsPerPage = 100;
    for (const { name, window, client } of cases) {
      for (const [indexName, params] of [
        ["catalog", { query: "" }],
        ["catalog", { query: "gadget" }],
        ["catalog:price_yen:desc", { query: "" }],
        // Boosts re-rank the pool, so a pool that grew with the page would repeat records.
        ["catalog", { query: "gadget", optionalFilters: ["brand:Rare<score=5>"] }],
      ]) {
        const { results } = await client.search(
          Array.from({ length: window / hitsPerPage }, (_, page) => ({
            indexName,
            params: { ...params, page, hitsPerPage },
          })),
        );
        const label = `${name}: ${indexName} ${JSON.stringify(params)}`;
        assert.equal(results[0].nbHits, 2600, label);
        assert.equal(results[0].nbPages, window / hitsPerPage, label);
        assert.deepEqual(
          results.map((r) => r.hits.length),
          results.map(() => hitsPerPage),
          label,
        );
        assert.equal(new Set(results.flatMap((r) => r.hits.map((h) => h.objectID))).size, window, label);
      }
    }
  } finally {
    if (wasmRegistry) wasmRegistry.free();
    db.close();
    child.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("HierarchicalMenu E2E against `silt serve` with [[fields.hierarchical]]", async () => {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-is-hier-e2e-"));
  const csvPath = path.join(tmpDir, "places.csv");
  const schemaPath = path.join(tmpDir, "schema.toml");
  const indexPath = path.join(tmpDir, "places.silt");

  fs.writeFileSync(
    csvPath,
    [
      "id,name,region,prefecture,category",
      "1,東京駅,関東,東京都,施設",
      "2,高尾山,関東,東京都,山",
      "3,鎌倉市,関東,神奈川県,都市",
      "4,清水寺,近畿,京都府,施設",
      "5,特売品,-Special,東京都,施設",
    ].join("\n"),
    "utf8",
  );
  fs.writeFileSync(
    schemaPath,
    `
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "name"
weight = 3.0
store = true

[[fields.hierarchical]]
name = "area"
columns = ["region", "prefecture", "category"]
separator = " > "
store = true
`,
    "utf8",
  );

  execFileSync(siltBin, [
    "build",
    "--no-encrypt",
    "--config",
    schemaPath,
    "--source",
    csvPath,
    "--out",
    indexPath,
  ]);

  const port = await getFreePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  const child = spawn(
    siltBin,
    ["serve", indexPath, "--alias", "places", "--host", "127.0.0.1", "--port", String(port)],
    { stdio: "ignore" },
  );

  try {
    await waitForHealth(baseUrl);

    // Confirm `/indexes/places/info` exposes `hierarchical_facets`
    const infoRes = await fetch(`${baseUrl}/indexes/places/info`).then((r) => r.json());
    assert.deepEqual(getHierarchicalFacets(infoRes), [
      { name: "area", attributes: ["area.lvl0", "area.lvl1", "area.lvl2"], separator: " > " },
    ]);

    const searchClient = createSiltHttpSearchClient({ url: baseUrl });

    // Full HierarchicalMenu drill-down batch (algoliasearch-helper format) at "関東 > 東京都"
    const batch = await searchClient.search([
      {
        indexName: "places",
        params:
          "facets=%5B%22area.lvl0%22%2C%22area.lvl1%22%2C%22area.lvl2%22%5D&facetFilters=%5B%5B%22area.lvl1%3A%E9%96%A2%E6%9D%B1%20%3E%20%E6%9D%B1%E4%BA%AC%E9%83%BD%22%5D%5D&hitsPerPage=10&maxValuesPerFacet=1000&query=",
      },
      {
        indexName: "places",
        params:
          "analytics=false&attributesToRetrieve=%5B%5D&facets=%5B%22area.lvl0%22%2C%22area.lvl1%22%5D&facetFilters=%5B%5B%22area.lvl0%3A%E9%96%A2%E6%9D%B1%22%5D%5D&hitsPerPage=0&maxValuesPerFacet=1000&query=",
      },
      {
        indexName: "places",
        params:
          "analytics=false&attributesToRetrieve=%5B%5D&facets=%5B%22area.lvl0%22%5D&hitsPerPage=0&maxValuesPerFacet=1000&query=",
      },
    ]);

    assert.equal(batch.results.length, 3);
    assert.equal(batch.results[0].nbHits, 2);
    assert.equal(batch.results[0].facets["area.lvl2"]["関東 > 東京都 > 施設"], 1);
    assert.equal(batch.results[0].facets["area.lvl2"]["関東 > 東京都 > 山"], 1);
    assert.equal(batch.results[1].hits.length, 0);
    assert.equal(batch.results[1].facets["area.lvl1"]["関東 > 神奈川県"], 1);
    assert.equal(batch.results[2].facets["area.lvl0"]["近畿"], 1);

    // Combine merged facets into nested tree via `buildHierarchicalTree`
    const mergedFacets = {
      "area.lvl0": batch.results[2].facets["area.lvl0"],
      "area.lvl1": batch.results[1].facets["area.lvl1"],
      "area.lvl2": batch.results[0].facets["area.lvl2"],
    };
    const tree = buildHierarchicalTree(mergedFacets, {
      attributes: ["area.lvl0", "area.lvl1", "area.lvl2"],
      currentPath: "関東 > 東京都",
    });
    assert.equal(tree[0].label, "関東");
    assert.equal(tree[0].count, 3);
    assert.equal(tree[0].data[0].label, "東京都");
    assert.equal(tree[0].data[0].data.length, 2);
  } finally {
    child.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("Phase 1 tri-mode parity: HTTP (silt serve), Wasm (SiltWasm), and Local (SiltClient)", async () => {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-is-phase1-tri-"));
  const jsonlPath = path.join(tmpDir, "catalog.jsonl");
  const schemaPath = path.join(tmpDir, "schema.toml");
  const indexPath = path.join(tmpDir, "catalog.silt");

  // 140 docs so `city` has 140 distinct facet buckets (> default policy max_facet_limit = 100).
  const lines = [];
  for (let i = 0; i < 140; i += 1) {
    const id = i + 1;
    const brand = i % 3 === 0 ? "Apple" : i % 3 === 1 ? "Sony" : "Hario";
    const status = i % 4 === 0 ? "sold" : "active";
    const sale = i % 2 === 0 ? "true" : "false";
    const tags =
      i % 5 === 0
        ? ["gift", "sale"]
        : i % 5 === 1
          ? ["gift", "new"]
          : i % 5 === 2
            ? ["sale", "archived"]
            : i % 5 === 3
              ? ["gift", "sale", "featured"]
              : ["standard"];
    const city =
      i === 135
        ? "ホッカイドウ札幌"
        : i === 136
          ? "A & <Special> City"
          : `City-${String(i).padStart(3, "0")}`;
    const priceYen = (i + 1) * 100;
    const title =
      i === 0
        ? "<b>Apple & MacBook</b> Pro 14"
        : i === 1
          ? "Sony Headphones"
          : i === 2
            ? "Apple MacBook Air"
            : `${brand} Gadget ${id}`;

    const record = JSON.stringify({
      title,
      brand,
      status,
      sale,
      tags,
      _tags: tags,
      city: i === 14 ? "1" : i === 15 ? "001" : city,
      price_yen: priceYen,
      author: {
        name: i === 0 ? "Apple Team" : "Editor",
        bio: i === 0 ? "MacBook specialist & <reviewer>" : "Catalog writer",
      },
      secret: `internal-cost-${id}`,
    });
    // Only a `BigInt` holds these exactly, and `JSON.stringify` does not take one.
    const itemNo = 2n ** 53n + BigInt(i);
    const exactId = i === 130 || i === 131 ? 2n ** 53n + BigInt(i - 130) : BigInt(id);
    lines.push(`{"id":${exactId},"item_no":${itemNo},${record.slice(1)}`);
  }
  fs.writeFileSync(jsonlPath, `${lines.join("\n")}\n`, "utf8");
  fs.writeFileSync(
    schemaPath,
    `
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.facet]]
name = "brand"
type = "string"

[[fields.facet]]
name = "status"
type = "string"

[[fields.facet]]
name = "sale"
type = "string"

[[fields.facet]]
name = "tags"
type = "string[]"

[[fields.facet]]
name = "_tags"
type = "string[]"

[[fields.facet]]
name = "city"
type = "string"

[[fields.fast]]
name = "price_yen"
type = "i64"

[[fields.fast]]
name = "item_no"
type = "i64"

[fields]
stored = ["brand", "status", "tags", "author", "secret", "price_yen"]
`,
    "utf8",
  );

  execFileSync(siltBin, [
    "build",
    "--no-encrypt",
    "--config",
    schemaPath,
    "--source",
    jsonlPath,
    "--out",
    indexPath,
  ]);

  const port = await getFreePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  const child = spawn(
    siltBin,
    [
      "serve",
      indexPath,
      "--alias",
      "catalog",
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--max-limit",
      "20",
      "--max-offset",
      "45",
    ],
    { stdio: "ignore" },
  );

  const db = new DatabaseSync(":memory:", { allowExtension: true });
  /** @type {any} */
  let wasmRegistry = null;

  try {
    await waitForHealth(baseUrl);

    // 1. HTTP client (`silt serve`)
    const httpClient = createSiltHttpSearchClient({ url: baseUrl });

    // 2. Local SQLite extension client (`@shiroemons/silt`)
    const siltClient = loadSilt(db, { libraryPath: findNewestSiltLib() });
    siltClient.open("catalog", indexPath);
    const localClient = createSiltLocalSearchClient(siltClient, {
      defaultAlias: "catalog",
      aliases: ["catalog"],
      maxTotalWindow: 45,
    });

    // 3. Real Wasm client (`@shiroemons/silt-wasm`) when pkg is built
    const wasmFilePath = path.resolve(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");
    /** @type {Array<{ name: string; client: import("../src/index.d.ts").InstantSearchClient }>} */
    const clients = [
      { name: "http", client: httpClient },
      { name: "local", client: localClient },
    ];
    if (fs.existsSync(wasmFilePath)) {
      const wasmMod = await import("../../wasm/src/index.mjs");
      await wasmMod.initSiltWasm(fs.readFileSync(wasmFilePath));
      wasmRegistry = new wasmMod.SiltWasm();
      wasmRegistry.openBytes("catalog", fs.readFileSync(indexPath));
      clients.push({
        name: "wasm",
        client: createSiltWasmSearchClient(wasmRegistry, {
          defaultAlias: "catalog",
          maxTotalWindow: 45,
        }),
      });
    }

    /** @type {Record<string, any>} */
    const snapshots = {};

    for (const { name, client } of clients) {
      const exactIds = await client.search([
        {
          indexName: "catalog",
          params: { numericFilters: ["price_yen>=13100", "price_yen<=13200"] },
        },
      ]);
      assert.deepEqual(
        exactIds.results[0].hits.map((hit) => hit.objectID).sort(),
        ["9007199254740992", "9007199254740993"],
        `${name}: adjacent 64-bit IDs must remain distinct`,
      );

      // A) Conjunctive AND + NOT `facetFilters`, `numericFilters` (`!=` + nested OR),
      //    Algolia `filters` boolean AST, `tagFilters`, and dynamic `facets_stats`.
      const batchA = await client.search({
        requests: [
          {
            indexName: "catalog",
            params: {
              query: "",
              facets: ["brand", "price_yen"],
              facetFilters: ["tags:gift", "tags:sale", "-status:sold"],
              hitsPerPage: 10,
            },
          },
          {
            indexName: "catalog",
            params: {
              query: "",
              facets: ["price_yen"],
              numericFilters: [["price_yen<500", "price_yen>13800"], "price_yen!=300"],
              hitsPerPage: 20,
            },
          },
          {
            indexName: "catalog",
            params: {
              query: "",
              facets: ["brand", "price_yen"],
              filters: "brand:Apple AND NOT status:sold AND (price_yen < 2000 OR sale:true)",
              hitsPerPage: 20,
            },
          },
          {
            indexName: "catalog",
            params: {
              query: "",
              facets: ["price_yen"],
              tagFilters: ["sale", "-archived"],
              hitsPerPage: 10,
            },
          },
          // Algolia v5 unified batch `type: "facet"` scanning all 140 buckets (> max_facet_limit)
          {
            type: "facet",
            indexName: "catalog",
            facet: "city",
            facetQuery: "ほっかい",
            maxFacetHits: 5,
          },
        ],
      });

      assert.equal(batchA.results.length, 5, `${name}: expected 5 batch results`);

      // Check conjunctive AND + NOT facetFilters + dynamic facets_stats
      const rAnd = batchA.results[0];
      assert.ok(rAnd.nbHits > 0, `${name}: conjunctive tags AND should match docs`);
      for (const h of rAnd.hits) {
        assert.ok(h.tags.includes("gift") && h.tags.includes("sale"), `${name}: must have both tags`);
        assert.notEqual(h.status, "sold", `${name}: must exclude sold`);
      }
      assert.ok(rAnd.facets_stats?.price_yen, `${name}: expected dynamic facets_stats`);
      assert.ok(rAnd.facets_stats.price_yen.sum > 0, `${name}: expected real non-zero sum`);

      // Check numericFilters `!=` and nested OR (`price_yen` in {100, 200, 400, 13900, 14000})
      const rNum = batchA.results[1];
      assert.equal(rNum.nbHits, 5, `${name}: numericFilters != + nested OR count`);
      const prices = rNum.hits.map((h) => h.price_yen).sort((a, b) => a - b);
      assert.deepEqual(prices, [100, 200, 400, 13900, 14000], `${name}: exact numeric OR/!= prices`);
      assert.equal(rNum.facets_stats.price_yen.min, 100);
      assert.equal(rNum.facets_stats.price_yen.max, 14000);
      assert.equal(rNum.facets_stats.price_yen.sum, 28600);
      assert.equal(rNum.facets_stats.price_yen.avg, 28600 / 5);

      // An ID that JavaScript would round must not find its neighbor
      const byItemNo = await client.search([
        {
          indexName: "catalog",
          params: { query: "", numericFilters: ["item_no=9007199254740995"] },
        },
      ]);
      assert.deepEqual(byItemNo.results[0].hits.map((h) => h.objectID), ["4"], `${name}: long ID`);

      // Check Algolia `filters` boolean AST
      const rFilters = batchA.results[2];
      assert.ok(rFilters.nbHits > 0, `${name}: filters AST should match`);
      for (const h of rFilters.hits) {
        assert.equal(h.brand, "Apple");
        assert.notEqual(h.status, "sold");
      }

      // Check `tagFilters`
      const rTags = batchA.results[3];
      assert.ok(rTags.nbHits > 0, `${name}: tagFilters should match`);
      for (const h of rTags.hits) {
        assert.ok(h.tags.includes("sale") && !h.tags.includes("archived"));
      }

      // Check Algolia v5 `type: "facet"` batch item found bucket #135 beyond max_facet_limit=100
      const rV5Facet = batchA.results[4];
      assert.equal(rV5Facet.facetHits.length, 1, `${name}: v5 type:facet must find bucket #135`);
      assert.equal(rV5Facet.facetHits[0].value, "ホッカイドウ札幌");
      assert.equal(rV5Facet.facetHits[0].highlighted, "<em>ホッカイ</em>ドウ札幌");
      assert.equal(rV5Facet.facetHits[0].count, 1);

      // B) `optionalFilters` with `sumOrFiltersScores: false` vs `true`
      const optBatch = await client.search([
        {
          indexName: "catalog",
          params: {
            query: "gadget",
            optionalFilters: [["brand:Hario<score=5>", "tags:featured<score=4>"]],
            sumOrFiltersScores: false,
            hitsPerPage: 5,
          },
        },
        {
          indexName: "catalog",
          params: {
            query: "gadget",
            optionalFilters: [["brand:Hario<score=5>", "tags:featured<score=4>"]],
            sumOrFiltersScores: true,
            hitsPerPage: 5,
          },
        },
      ]);
      const maxTopScore = optBatch.results[0].hits[0]._score;
      const sumTopScore = optBatch.results[1].hits[0]._score;
      const codes = await client.search(
        ["001", '"001"'].map((label) => ({
          indexName: "catalog",
          params: {
            numericFilters: ["price_yen>=1500", "price_yen<=1600"],
            optionalFilters: [`city:${label}<score=10>`],
          },
        })),
      );
      for (const result of codes.results) {
        assert.deepEqual(result.hits.map((hit) => hit.objectID), ["16", "15"], name);
      }
      assert.ok(
        sumTopScore > maxTopScore + 3.0,
        `${name}: sumOrFiltersScores=true (${sumTopScore}) must exceed false (${maxTopScore})`,
      );

      // C) Pagination: `nbPages` capped to `maxTotalWindow = 45` (ceil(45/20) = 3),
      //    final partial page (page 2) succeeds with 5 hits, and direct `offset` + `length` works.
      const pageBatch = await client.search([
        { indexName: "catalog", params: { query: "", page: 0, hitsPerPage: 20 } },
        { indexName: "catalog", params: { query: "", page: 2, hitsPerPage: 20 } },
        { indexName: "catalog", params: { query: "", offset: 5, length: 3 } },
      ]);
      assert.equal(pageBatch.results[0].nbHits, 140);
      assert.equal(pageBatch.results[0].nbPages, 3, `${name}: nbPages capped by max_total_window=45`);
      assert.equal(pageBatch.results[1].hits.length, 5, `${name}: partial final page within window`);
      assert.equal(pageBatch.results[2].offset, 5);
      assert.equal(pageBatch.results[2].length, 3);
      assert.equal(pageBatch.results[2].hits.length, 3);
      assert.equal(pageBatch.results[2].hits[0].objectID, "6");

      // D) `_highlightResult` & attribute retrieval parity (`-secret`, `attributesToHighlight`,
      //    `string[]`, nested `author.bio`, `matchedWords`, `matchLevel` full/partial/none, HTML escape)
      const hlResp = await client.search([
        {
          indexName: "catalog",
          params: {
            query: "apple macbook pro",
            attributesToRetrieve: ["*", "-secret"],
            attributesToHighlight: ["title", "tags", "author.bio"],
            hitsPerPage: 5,
          },
        },
      ]);
      const topHit = hlResp.results[0].hits[0];
      assert.equal(topHit.objectID, "1");
      assert.equal(topHit.secret, undefined, `${name}: -secret must exclude secret field`);
      assert.equal(topHit._highlightResult.brand, undefined, `${name}: non-highlighted attr omitted`);
      assert.equal(topHit._highlightResult.title.matchLevel, "full");
      assert.deepEqual(topHit._highlightResult.title.matchedWords, ["apple", "macbook", "pro"]);
      assert.equal(
        topHit._highlightResult.title.value,
        "&lt;b&gt;<em>Apple</em> &amp; <em>MacBook</em>&lt;/b&gt; <em>Pro</em> 14",
      );
      assert.ok(Array.isArray(topHit._highlightResult.tags), `${name}: string[] highlight array`);
      assert.equal(topHit._highlightResult.tags[0].matchLevel, "none");
      assert.equal(topHit._highlightResult.author.name, undefined);
      assert.equal(topHit._highlightResult.author.bio.matchLevel, "partial");
      assert.deepEqual(topHit._highlightResult.author.bio.matchedWords, ["macbook"]);
      assert.equal(
        topHit._highlightResult.author.bio.value,
        "<em>MacBook</em> specialist &amp; &lt;reviewer&gt;",
      );

      // E) Standalone `searchForFacetValues` full-bucket scan beyond policy limit + HTML escape + scoped query
      const sffv = await client.searchForFacetValues([
        {
          indexName: "catalog",
          params: { facetName: "city", facetQuery: "ほっかい", maxFacetHits: 5 },
        },
        {
          indexName: "catalog",
          params: { facetName: "city", facetQuery: "special", maxFacetHits: 5 },
        },
        {
          indexName: "catalog",
          params: { facetName: "brand", facetQuery: "", filters: "status:sold", maxFacetHits: 5 },
        },
        {
          indexName: "catalog",
          params: { facetName: "brand", facetQuery: "", maxFacetHits: 0 },
        },
      ]);
      assert.equal(sffv[0].facetHits.length, 1);
      assert.equal(sffv[0].facetHits[0].value, "ホッカイドウ札幌");
      assert.equal(sffv[1].facetHits.length, 1);
      assert.equal(sffv[1].facetHits[0].value, "A & <Special> City");
      assert.equal(
        sffv[1].facetHits[0].highlighted,
        "A &amp; &lt;<em>Special</em>&gt; City",
        `${name}: searchForFacetValues must HTML-escape label`,
      );
      // InstantSearch.js escapes what comes with its own tags, and would show `&amp;` for escaped text.
      const widgetTags = {
        highlightPreTag: "__ais-highlight__",
        highlightPostTag: "__/ais-highlight__",
      };
      const mark = (text) => `${widgetTags.highlightPreTag}${text}${widgetTags.highlightPostTag}`;
      const widgetParams = {
        query: "apple macbook pro",
        attributesToHighlight: ["title", "tags", "author.bio"],
        attributesToSnippet: ["title:10"],
        ...widgetTags,
      };
      const [widgetHits, otherTags] = (
        await client.search(
          [widgetParams, { ...widgetParams, highlightPostTag: "</b>" }].map((params) => ({
            indexName: "catalog",
            params,
          })),
        )
      ).results.map((result) => result.hits[0]);
      const plainTitle = `<b>${mark("Apple")} & ${mark("MacBook")}</b> ${mark("Pro")} 14`;
      assert.equal(widgetHits._highlightResult.title.value, plainTitle, name);
      assert.equal(widgetHits._snippetResult.title.value, plainTitle, name);
      assert.equal(widgetHits._highlightResult.tags[0].value, "gift", name);
      assert.equal(
        widgetHits._highlightResult.author.bio.value,
        `${mark("MacBook")} specialist & <reviewer>`,
        name,
      );
      assert.ok(otherTags._highlightResult.title.value.includes(" &amp; "), name);
      assert.ok(otherTags._snippetResult.title.value.startsWith("&lt;b&gt;"), name);
      const widgetFacets = await client.searchForFacetValues(
        ["special", ""].map((facetQuery) => ({
          indexName: "catalog",
          params: { facetName: "city", facetQuery, filters: "price_yen=13700", ...widgetTags },
        })),
      );
      assert.deepEqual(
        widgetFacets.map(({ facetHits }) => facetHits.map((hit) => hit.highlighted)),
        [[`A & <${mark("Special")}> City`], ["A & <Special> City"]],
        name,
      );

      const soldTotal = sffv[2].facetHits.reduce((acc, h) => acc + h.count, 0);
      assert.equal(soldTotal, 35, `${name}: searchForFacetValues must respect active filters`);
      assert.deepEqual(sffv[3].facetHits, [], `${name}: maxFacetHits=0 returns empty facetHits`);

      // F) Edge cases: Algolia helper `field:-value` negation, nested OR+AND `facetFilters`,
      //    string-form `tagFilters`, 0-hit `facets_stats` omission, `attributesToHighlight: []`,
      //    exclusions-only `attributesToRetrieve: ["-secret"]`, and empty-query `_highlightResult`.
      const edgeBatch = await client.search([
        {
          indexName: "catalog",
          params: {
            query: "",
            facetFilters: [["brand:Apple", "brand:Sony"], "tags:gift", "status:-sold"],
            hitsPerPage: 20,
          },
        },
        {
          indexName: "catalog",
          params: {
            query: "",
            tagFilters: "sale,(featured,new),-archived",
            hitsPerPage: 20,
          },
        },
        {
          indexName: "catalog",
          params: {
            query: "",
            tagFilters: ["sale", ["featured", "new"], "-archived"],
            hitsPerPage: 20,
          },
        },
        {
          indexName: "catalog",
          params: {
            query: "nonexistent_term_xyz_999",
            facets: ["*"],
            hitsPerPage: 5,
          },
        },
        {
          indexName: "catalog",
          params: {
            query: "apple macbook",
            attributesToRetrieve: ["-secret"],
            attributesToHighlight: [],
            hitsPerPage: 3,
          },
        },
        {
          indexName: "catalog",
          params: {
            query: "",
            filters: "brand:Apple AND price_yen = 100",
            attributesToRetrieve: ["title", "tags", "author"],
            hitsPerPage: 1,
          },
        },
        {
          indexName: "catalog",
          params: {
            query: "gadget",
            optionalFilters: ["brand:-Sony<score=3>", "tags:featured<score=2>"],
            hitsPerPage: 3,
          },
        },
      ]);

      // `field:-value` + nested OR + AND
      const rHelperNeg = edgeBatch.results[0];
      assert.ok(rHelperNeg.nbHits > 0, `${name}: nested OR + field:-value should match`);
      for (const h of rHelperNeg.hits) {
        assert.ok(h.brand === "Apple" || h.brand === "Sony");
        assert.ok(h.tags.includes("gift"));
        assert.notEqual(h.status, "sold", `${name}: status:-sold must exclude sold`);
      }

      // String-form vs nested-array `tagFilters` must agree 100%
      assert.equal(
        edgeBatch.results[1].nbHits,
        edgeBatch.results[2].nbHits,
        `${name}: string and array tagFilters must agree`,
      );
      assert.ok(edgeBatch.results[1].nbHits > 0);

      // Zero-hit query MUST omit `facets_stats` (never return stale index-wide bounds)
      assert.equal(edgeBatch.results[3].nbHits, 0);
      assert.equal(
        edgeBatch.results[3].facets_stats,
        undefined,
        `${name}: 0-hit query must omit facets_stats`,
      );

      // `attributesToRetrieve: ["-secret"]` (exclusions only) + `attributesToHighlight: []`
      const rNoHl = edgeBatch.results[4].hits[0];
      assert.ok(rNoHl.title, `${name}: exclusions-only attributesToRetrieve keeps other fields`);
      assert.equal(rNoHl.secret, undefined, `${name}: -secret excluded`);
      assert.equal(
        rNoHl._highlightResult,
        undefined,
        `${name}: attributesToHighlight: [] must omit _highlightResult`,
      );

      // Empty query still produces HTML-escaped `matchLevel: "none"` `_highlightResult` for string/array/object
      const rEmptyQHit = edgeBatch.results[5].hits[0];
      assert.equal(rEmptyQHit._highlightResult.title.matchLevel, "none");
      assert.deepEqual(rEmptyQHit._highlightResult.title.matchedWords, []);
      assert.equal(rEmptyQHit._highlightResult.title.value, "&lt;b&gt;Apple &amp; MacBook&lt;/b&gt; Pro 14");
      assert.ok(Array.isArray(rEmptyQHit._highlightResult.tags));
      assert.equal(rEmptyQHit._highlightResult.author.bio.value, "MacBook specialist &amp; &lt;reviewer&gt;");

      // Negative `optionalFilters` `brand:-Sony<score=3>` boosts non-Sony docs
      assert.notEqual(
        edgeBatch.results[6].hits[0].brand,
        "Sony",
        `${name}: brand:-Sony optional filter should rank non-Sony first`,
      );

      // HTTP-specific policy enforcement check: out-of-window page=3 (offset 60 >= 45) returns 400
      if (name === "http") {
        await assert.rejects(
          () => client.search([{ indexName: "catalog", params: { query: "", page: 3, hitsPerPage: 20 } }]),
          /HTTP error \(400\)/,
          "http: out-of-window page must be rejected with 400",
        );
      }

      snapshots[name] = {
        rAndNbHits: rAnd.nbHits,
        rAndStats: rAnd.facets_stats,
        rNumIds: rNum.hits.map((h) => h.objectID),
        rFiltersNbHits: rFilters.nbHits,
        rTagsNbHits: rTags.nbHits,
        v5Facet: rV5Facet.facetHits,
        hlTop: topHit._highlightResult,
        offsetIds: pageBatch.results[2].hits.map((h) => h.objectID),
        helperNegIds: rHelperNeg.hits.map((h) => h.objectID),
        tagStrNbHits: edgeBatch.results[1].nbHits,
        emptyQHitHl: rEmptyQHit._highlightResult,
        sffvEscaped: sffv[1].facetHits,
      };
    }

    // Verify 100% cross-environment agreement across HTTP, Local, and Wasm!
    assert.deepEqual(snapshots.local, snapshots.http, "Local and HTTP responses must match 100%");
    if (snapshots.wasm) {
      assert.deepEqual(snapshots.wasm, snapshots.http, "Wasm and HTTP responses must match 100%");
    }
  } finally {
    if (wasmRegistry) wasmRegistry.free();
    db.close();
    child.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("Phase 2 tri-mode parity: HTTP (silt serve), Wasm (SiltWasm), and Local (SiltClient) + single-index endpoint", async () => {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-is-phase2-tri-"));
  const jsonlPath = path.join(tmpDir, "catalog.jsonl");
  const schemaPath = path.join(tmpDir, "schema.toml");
  const indexPath = path.join(tmpDir, "catalog.silt");

  const docs = [
    {
      id: 101,
      title: "Ceramic Coffee Mug Blue",
      sku: "SKU1001",
      description:
        "Handcrafted <ceramic> & stoneware vessel designed for morning coffee lovers across Japan with durable glaze finish",
      product_group: "grp-mug",
      brand: "AlphaLab",
      rating_int: 5,
      price: 2200,
      rating: 4.8,
      tags: ["coffee", "ceramic", "gift"],
      author: { bio: "Master potter specializing in coffee mugs and <artisan> tableware" },
    },
    {
      id: 102,
      title: "Ceramic Coffee Mug Red",
      sku: "SKU1002",
      description: "Classic ceramic mug in crimson red for everyday espresso and drip coffee rituals",
      product_group: "grp-mug",
      brand: "AlphaLab",
      rating_int: 4,
      price: 1800,
      rating: 4.2,
      tags: ["coffee", "red"],
      author: { bio: "Studio designer" },
    },
    {
      id: 103,
      title: "Ceramic Coffee Mug Green",
      sku: "SKU1003",
      description: "Minimalist ceramic coffee cup with matte green glaze and ergonomic handle",
      product_group: "grp-mug",
      brand: "BetaWorks",
      rating_int: 3,
      price: 1600,
      rating: 3.6,
      tags: ["coffee", "green"],
      author: { bio: "Industrial craft" },
    },
    {
      id: 201,
      title: "Artisan Coffee Grinder Pro",
      sku: "SKU2001",
      description: "Precision burr grinder built for specialty coffee beans and uniform extraction",
      product_group: "grp-grinder",
      brand: "ZenCraft",
      rating_int: 5,
      price: 9800,
      rating: 5.0,
      tags: ["coffee", "grinder"],
      author: { bio: "Barista engineer" },
    },
    {
      id: 202,
      title: "Travel Mug Insulated Steel",
      sku: "SKU2002",
      description: "Double wall vacuum insulated travel mug keeping beverages warm for eight hours",
      product_group: "grp-travel",
      brand: "DeltaGear",
      rating_int: 4,
      price: 3400,
      rating: 4.0,
      tags: ["travel", "mug"],
      author: { bio: "Outdoor gear lab" },
    },
    {
      id: 301,
      title: "Ultralight Laptop 14",
      sku: "SKU3001",
      description: "Portable developer laptop computer with silent cooling and bright display",
      product_group: "grp-laptop",
      brand: "CobaltTech",
      rating_int: 5,
      price: 145000,
      rating: 4.9,
      tags: ["computer", "laptop"],
      author: { bio: "Hardware architect" },
    },
    {
      id: 302,
      title: "手作り 陶器 カップ 美濃焼",
      sku: "SKU3002",
      description: "岐阜県 の 工房 で 職人が 丁寧に 焼き上げた 温かみのある 陶器 カップ と 珈琲 の 時間 を 楽しむ 器",
      product_group: "grp-jp-cup",
      brand: "ZenCraft",
      rating_int: 4,
      price: 3200,
      rating: 4.4,
      tags: ["陶器", "カップ"],
      author: { bio: "美濃焼 窯元" },
    },
    {
      id: 303,
      title: "Cozy Espresso Machine",
      sku: "SKX1001",
      description: "Compact home espresso brewer with steam wand and copper boiler",
      product_group: "grp-espresso",
      brand: "BetaWorks",
      rating_int: 3,
      price: 42000,
      rating: 3.1,
      tags: ["espresso"],
      author: { bio: "Coffee roaster" },
    },
  ];
  fs.writeFileSync(jsonlPath, `${docs.map((d) => JSON.stringify(d)).join("\n")}\n`, "utf8");
  fs.writeFileSync(
    schemaPath,
    `
attribute_for_distinct = "product_group"

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.text]]
name = "sku"
weight = 2.0
store = true

[[fields.text]]
name = "description"
weight = 1.0
store = true

[[fields.facet]]
name = "product_group"
type = "string"

[[fields.facet]]
name = "brand"
type = "string"

[[fields.facet]]
name = "rating_int"
type = "i64"

[[fields.fast]]
name = "price"
type = "i64"

[[fields.fast]]
name = "rating"
type = "f32"

[fields]
stored = ["product_group", "brand", "tags", "author"]

[synonyms]
"notebook" = ["laptop"]

[rendering_content.facetOrdering.facets]
order = ["brand", "rating_int", "product_group"]

[rendering_content.facetOrdering.values.brand]
order = ["ZenCraft", "AlphaLab"]
sortRemainingBy = "alpha"

[[rules]]
id = "rule-promo-banner"
when_query_contains = "coffee"
contexts = ["homepage"]
action = "none"
user_data = { banner = "Autumn Coffee Sale" }

[[rules]]
id = "rule-boost-mug"
when_query_contains = "mug"
external_ids = [202]
action = { boost = 25.0 }
user_data = { badge = "Editor Pick" }
`,
    "utf8",
  );

  execFileSync(siltBin, [
    "build",
    "--no-encrypt",
    "--config",
    schemaPath,
    "--source",
    jsonlPath,
    "--out",
    indexPath,
  ]);

  const port = await getFreePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  const child = spawn(
    siltBin,
    ["serve", indexPath, "--alias", "shop", "--host", "127.0.0.1", "--port", String(port)],
    { stdio: "ignore" },
  );

  const db = new DatabaseSync(":memory:", { allowExtension: true });
  /** @type {any} */
  let wasmRegistry = null;

  try {
    await waitForHealth(baseUrl);

    const httpClient = createSiltHttpSearchClient({ url: baseUrl });
    const siltClient = loadSilt(db, { libraryPath: findNewestSiltLib() });
    siltClient.open("shop", indexPath);
    const localClient = createSiltLocalSearchClient(siltClient, {
      defaultAlias: "shop",
      aliases: ["shop"],
    });

    const wasmFilePath = path.resolve(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");
    const clients = [
      { name: "http", client: httpClient },
      { name: "local", client: localClient },
    ];
    if (process.env.SILT_REQUIRE_WASM === "1") {
      assert.ok(
        fs.existsSync(wasmFilePath),
        "SILT_REQUIRE_WASM=1 but sdks/wasm/pkg/silt_wasm_bg.wasm was not found",
      );
    }
    if (fs.existsSync(wasmFilePath)) {
      const wasmMod = await import("../../wasm/src/index.mjs");
      await wasmMod.initSiltWasm(fs.readFileSync(wasmFilePath));
      wasmRegistry = new wasmMod.SiltWasm();
      wasmRegistry.openBytes("shop", fs.readFileSync(indexPath));
      clients.push({
        name: "wasm",
        client: createSiltWasmSearchClient(wasmRegistry, { defaultAlias: "shop" }),
      });
    }

    /** @type {Record<string, any>} */
    const snapshots = {};

    for (const { name, client } of clients) {
      const batch = await client.search([
        // 0: snippet (`_snippetResult`) + HTML escape safety + custom ellipsis
        {
          indexName: "shop",
          params: {
            query: "coffee ceramic",
            attributesToSnippet: ["description:8", "author.bio:5"],
            snippetEllipsisText: "... <more>",
            hitsPerPage: 5,
          },
        },
        // 1: distinct: true (schema default `product_group`) + facets + facets_stats + ratingFacets
        {
          indexName: "shop",
          params: {
            query: "coffee",
            distinct: true,
            facets: ["brand", "product_group", "price"],
            ratingFacets: ["rating"],
            hitsPerPage: 10,
          },
        },
        // 2: distinct: 2
        {
          indexName: "shop",
          params: {
            query: "coffee",
            distinct: 2,
            facets: ["product_group"],
            hitsPerPage: 10,
          },
        },
        // 3: restrictSearchableAttributes (title only -> miss `stoneware` in description)
        {
          indexName: "shop",
          params: {
            query: "stoneware",
            restrictSearchableAttributes: ["title"],
            hitsPerPage: 5,
          },
        },
        // 4: typoTolerance: false + queryType: prefixNone
        {
          indexName: "shop",
          params: {
            query: "coffe",
            typoTolerance: false,
            queryType: "prefixNone",
            hitsPerPage: 5,
          },
        },
        // 5: disableTypoToleranceOnAttributes: ["sku"]
        {
          indexName: "shop",
          params: {
            query: "sku1009",
            disableTypoToleranceOnAttributes: ["sku"],
            queryType: "prefixNone",
            hitsPerPage: 5,
          },
        },
        // 6: multi-word AND + removeWordsIfNoResults: "lastWords"
        {
          indexName: "shop",
          params: {
            query: "coffee nonexistentword",
            removeWordsIfNoResults: "lastWords",
            typoTolerance: false,
            queryType: "prefixNone",
            hitsPerPage: 10,
          },
        },
        // 7: optionalWords + enableSynonyms: false vs true
        {
          indexName: "shop",
          params: {
            query: "notebook",
            enableSynonyms: true,
            typoTolerance: false,
            queryType: "prefixNone",
            hitsPerPage: 5,
          },
        },
        // 8: enableSynonyms: false
        {
          indexName: "shop",
          params: {
            query: "notebook",
            enableSynonyms: false,
            typoTolerance: false,
            queryType: "prefixNone",
            hitsPerPage: 5,
          },
        },
        // 9: sortFacetValuesBy: "alpha" + ratingFacets + renderingContent
        {
          indexName: "shop",
          params: {
            query: "",
            facets: ["brand"],
            maxValuesPerFacet: 3,
            sortFacetValuesBy: "alpha",
            ratingFacets: ["rating"],
            hitsPerPage: 1,
          },
        },
        // 10: rules (`ruleContexts`, `userData`, `appliedRules`), `getRankingInfo`, `clickAnalytics`
        {
          indexName: "shop",
          params: {
            query: "coffee mug",
            ruleContexts: ["homepage"],
            enableRules: true,
            getRankingInfo: true,
            clickAnalytics: true,
            hitsPerPage: 5,
          },
        },
        // 11: enableRules: false
        {
          indexName: "shop",
          params: {
            query: "coffee mug",
            ruleContexts: ["homepage"],
            enableRules: false,
            hitsPerPage: 5,
          },
        },
      ]);

      assert.equal(batch.results.length, 12, `${name}: expected 12 results`);

      // 0: snippet
      const snipHit = batch.results[0].hits.find((h) => h.objectID === "101");
      assert.ok(snipHit, `${name}: expected hit 101`);
      assert.equal(snipHit._snippetResult.description.matchLevel, "full");
      assert.ok(snipHit._snippetResult.description.value.includes("&lt;<em>ceramic</em>&gt;"));
      assert.ok(snipHit._snippetResult.description.value.includes("&lt;more&gt;"));
      assert.ok(!snipHit._snippetResult.description.value.includes("<ceramic>"));
      assert.equal(snipHit._snippetResult.author.bio.matchLevel, "partial");

      // 1 & 2: distinct
      assert.equal(batch.results[1].nbHits, 2, `${name}: distinct=1 collapses 3 mugs + grinder = 2`);
      assert.equal(batch.results[2].nbHits, 3, `${name}: distinct=2 keeps 2 mugs + grinder = 3`);
      assert.deepEqual(
        batch.results[1].ratingFacets.rating,
        { 1: 2, 2: 2, 3: 2, 4: 1, 5: 1 },
        `${name}: ratingFacets consistent with distinct=1`,
      );
      assert.deepEqual(
        batch.results[1].facets.rating,
        { 5: 1, 3: 1 },
        `${name}: non-cumulative per-star facets.rating synthesized for ratingMenu`,
      );

      // 3..8: query controls
      assert.equal(batch.results[3].nbHits, 0, `${name}: restrictSearchableAttributes`);
      assert.equal(batch.results[4].nbHits, 0, `${name}: typoTolerance=false`);
      assert.equal(batch.results[5].nbHits, 0, `${name}: disableTypoToleranceOnAttributes`);
      assert.equal(batch.results[6].nbHits, 4, `${name}: removeWordsIfNoResults=lastWords`);
      assert.equal(batch.results[7].nbHits, 1, `${name}: enableSynonyms=true`);
      assert.equal(batch.results[8].nbHits, 0, `${name}: enableSynonyms=false`);

      // 9: sortFacetValuesBy=alpha key order + renderingContent
      assert.deepEqual(
        Object.keys(batch.results[9].facets.brand),
        ["AlphaLab", "BetaWorks", "CobaltTech"],
        `${name}: alpha facet key order must be preserved`,
      );
      assert.deepEqual(
        batch.results[9].renderingContent?.facetOrdering?.facets?.order,
        ["brand", "rating_int", "product_group"],
        `${name}: renderingContent.facetOrdering.facets.order`,
      );
      assert.equal(
        batch.results[9].renderingContent?.facetOrdering?.values?.brand?.sortRemainingBy,
        "alpha",
      );

      // 10 & 11: rules + rankingInfo + clickAnalytics
      const rulesRes = batch.results[10];
      assert.deepEqual(rulesRes.userData, [
        { banner: "Autumn Coffee Sale" },
        { badge: "Editor Pick" },
      ]);
      assert.deepEqual(rulesRes.appliedRules, [
        { objectID: "rule-promo-banner" },
        { objectID: "rule-boost-mug" },
      ]);
      assert.match(rulesRes.queryID, /^[0-9a-f]{32}$/, `${name}: queryID must be 32 lowercase hex`);
      assert.ok(rulesRes.hits[0]._rankingInfo, `${name}: expected _rankingInfo`);
      assert.equal(typeof rulesRes.hits[0]._rankingInfo.nbTypos, "number");
      assert.equal(typeof rulesRes.hits[0]._rankingInfo.words, "number");

      assert.equal(batch.results[11].userData, undefined, `${name}: enableRules=false omits userData`);
      assert.equal(
        batch.results[11].appliedRules,
        undefined,
        `${name}: enableRules=false omits appliedRules`,
      );

      snapshots[name] = {
        snippet: snipHit._snippetResult,
        distinct1: {
          nbHits: batch.results[1].nbHits,
          ids: batch.results[1].hits.map((h) => h.objectID),
          facets: batch.results[1].facets,
          facetsStats: batch.results[1].facets_stats,
          ratingFacets: batch.results[1].ratingFacets,
        },
        distinct2NbHits: batch.results[2].nbHits,
        rwLastIds: batch.results[6].hits.map((h) => h.objectID),
        alphaFacetKeys: Object.keys(batch.results[9].facets.brand),
        renderingContent: batch.results[9].renderingContent,
        userData: rulesRes.userData,
        appliedRules: rulesRes.appliedRules,
        rankingInfo0: {
          ...rulesRes.hits[0]._rankingInfo,
          score: Number(rulesRes.hits[0]._rankingInfo.score.toFixed(5)),
        },
      };
    }

    assert.deepEqual(snapshots.local, snapshots.http, "Phase 2: Local and HTTP must match 100%");
    if (snapshots.wasm) {
      assert.deepEqual(snapshots.wasm, snapshots.http, "Phase 2: Wasm and HTTP must match 100%");
    }

    // Verify single-index HTTP endpoint `POST /1/indexes/:indexName/query`
    const singleRes = await fetch(`${baseUrl}/1/indexes/shop/query`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        query: "coffee mug",
        ruleContexts: ["homepage"],
        getRankingInfo: true,
        clickAnalytics: true,
        hitsPerPage: 3,
      }),
    });
    assert.equal(singleRes.status, 200, "POST /1/indexes/shop/query must return 200");
    const singleJson = await singleRes.json();
    assert.equal(singleJson.index, "shop");
    assert.ok(Array.isArray(singleJson.hits) && singleJson.hits.length > 0);
    assert.deepEqual(singleJson.userData, snapshots.http.userData);
    assert.deepEqual(singleJson.appliedRules, snapshots.http.appliedRules);
    assert.match(singleJson.queryID, /^[0-9a-f]{32}$/);
    assert.ok(singleJson.hits[0]._rankingInfo);
  } finally {
    if (wasmRegistry) wasmRegistry.free();
    db.close();
    child.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("Phase 3 tri-mode parity: HTTP (silt serve), Wasm, and Local (geoSearch, advancedSyntax, relevantSort, language)", async (t) => {
  const siltBin = findSiltCli();
  if (!siltBin) {
    t.skip("silt CLI binary not built; run `cargo build --workspace` first");
    return;
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "silt-is-phase3-"));
  const jsonlPath = path.join(tmpDir, "catalog.jsonl");
  const schemaPath = path.join(tmpDir, "schema.toml");
  const indexPath = path.join(tmpDir, "catalog.silt");

  const docs = [
    {
      id: 101,
      title: "Handcrafted Coffee Mug Tokyo",
      description: "Artisan ceramic coffee mug for travel and daily pour over",
      category: "drinkware",
      brand: "KuroCraft",
      price: 2800,
      rating: 4.8,
      _geoloc: { lat: 35.6812, lng: 139.7671 },
    },
    {
      id: 102,
      title: "Coffee Beans Grinder Set",
      description: "Stainless mug coffee bundle with ceramic burr grinder and knives",
      category: "drinkware",
      brand: "KuroCraft",
      price: 6500,
      rating: 4.5,
      _geoloc: { lat: 35.658, lng: 139.7016 },
    },
    {
      id: 103,
      title: "Travel Tea Box Set",
      description: "Portable tea boxes and travel cup for outdoor camping",
      category: "drinkware",
      brand: "MoriGear",
      price: 1800,
      rating: 4.2,
      _geoloc: { lat: 35.6896, lng: 139.7006 },
    },
    {
      id: 104,
      title: "WH-1000XM5 Wireless Headphones",
      description: "Flagship noise cancelling headphones for children and adults",
      category: "audio",
      brand: "SonicJP",
      price: 42000,
      rating: 4.9,
      _geoloc: { lat: 35.4658, lng: 139.6223 },
    },
    {
      id: 105,
      title: "陶器 コーヒー サーバー",
      description: "職人達 が 作る 陶器 の ドリップ サーバ と カップ",
      category: "drinkware",
      brand: "KansaiKiln",
      price: 3900,
      rating: 4.6,
      _geoloc: { lat: 34.6937, lng: 135.5023 },
    },
    {
      id: 106,
      title: "職人 手作り バイオリン ケース",
      description: "人々 に 愛される 軽量 ヴァイオリン 収納 ボックス",
      category: "music",
      brand: "KyotoStrings",
      price: 15000,
      rating: 4.7,
      _geoloc: { lat: 35.0116, lng: 135.7681 },
    },
    {
      id: 107,
      title: "Minimalist Coffee Mug",
      description: "Budget plain mug without handle",
      category: "drinkware",
      brand: "KitaHome",
      price: 900,
      rating: 3.2,
      _geoloc: { lat: 43.0618, lng: 141.3545 },
    },
    {
      id: 108,
      title: "Digital Coffee Brewing Guide",
      description: "Online guide covering coffee mug care and espresso ratios",
      category: "books",
      brand: "PressLab",
      price: 1200,
      rating: 4.1,
    },
  ];

  fs.writeFileSync(jsonlPath, `${docs.map((d) => JSON.stringify(d)).join("\n")}\n`, "utf8");
  fs.writeFileSync(
    schemaPath,
    `
attribute_for_distinct = "brand"
store_positions = true

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.text]]
name = "description"
weight = 1.0
store = true

[[fields.facet]]
name = "category"
type = "string"

[[fields.facet]]
name = "brand"
type = "string"

[[fields.fast]]
name = "price"
type = "i64"

[[fields.fast]]
name = "rating"
type = "f32"

[fields.geo]
source = "_geoloc"
store = true

[fields]
stored = ["category", "brand", "price", "rating"]
`,
    "utf8",
  );

  execFileSync(siltBin, [
    "build",
    "--no-encrypt",
    "--positions",
    "--config",
    schemaPath,
    "--source",
    jsonlPath,
    "--out",
    indexPath,
  ]);

  const port = await getFreePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  const child = spawn(
    siltBin,
    ["serve", indexPath, "--alias", "places", "--host", "127.0.0.1", "--port", String(port)],
    { stdio: "ignore" },
  );

  const db = new DatabaseSync(":memory:", { allowExtension: true });
  /** @type {any} */
  let wasmRegistry = null;

  try {
    await waitForHealth(baseUrl);

    const httpClient = createSiltHttpSearchClient({ url: baseUrl });
    const siltClient = loadSilt(db, { libraryPath: findNewestSiltLib() });
    siltClient.open("places", indexPath);
    const localClient = createSiltLocalSearchClient(siltClient, {
      defaultAlias: "places",
      aliases: ["places"],
    });

    const wasmFilePath = path.resolve(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");
    const clients = [
      { name: "http", client: httpClient },
      { name: "local", client: localClient },
    ];
    if (process.env.SILT_REQUIRE_WASM === "1") {
      assert.ok(
        fs.existsSync(wasmFilePath),
        "SILT_REQUIRE_WASM=1 but sdks/wasm/pkg/silt_wasm_bg.wasm was not found",
      );
    }
    if (fs.existsSync(wasmFilePath)) {
      const wasmMod = await import("../../wasm/src/index.mjs");
      await wasmMod.initSiltWasm(fs.readFileSync(wasmFilePath));
      wasmRegistry = new wasmMod.SiltWasm();
      wasmRegistry.openBytes("places", fs.readFileSync(indexPath));
      clients.push({
        name: "wasm",
        client: createSiltWasmSearchClient(wasmRegistry, { defaultAlias: "places" }),
      });
    }

    /** @type {Record<string, any>} */
    const snapshots = {};

    for (const { name, client } of clients) {
      const batch = await client.search([
        // 0: geoSearch aroundLatLng + aroundRadius (10km) + _rankingInfo.geoDistance/matchedGeoLocation
        {
          indexName: "places",
          params: {
            query: "",
            aroundLatLng: "35.6812, 139.7671",
            aroundRadius: 10000,
            aroundPrecision: 500,
            getRankingInfo: true,
            hitsPerPage: 10,
          },
        },
        // 1: geoSearch aroundRadius: "all" + explicit _geo:desc virtual replica sort
        {
          indexName: "places:_geo:desc",
          params: {
            query: "",
            aroundLatLng: "35.6812, 139.7671",
            aroundRadius: "all",
            getRankingInfo: true,
            hitsPerPage: 10,
          },
        },
        // 2: geoSearch minimumAroundRadius expansion (5km floor, hitsPerPage=4 -> includes Yokohama)
        {
          indexName: "places",
          params: {
            query: "",
            aroundLatLng: "35.6812, 139.7671",
            minimumAroundRadius: 5000,
            hitsPerPage: 4,
          },
        },
        // 3: geoSearch insideBoundingBox (Kansai)
        {
          indexName: "places",
          params: {
            query: "",
            insideBoundingBox: [[35.1, 135.9, 34.5, 135.4]],
            getRankingInfo: true,
            hitsPerPage: 10,
          },
        },
        // 4: geoSearch insidePolygon (Sapporo)
        {
          indexName: "places",
          params: {
            query: "",
            insidePolygon: [[42.8, 141.0, 42.8, 141.7, 43.3, 141.7, 43.3, 141.0]],
            hitsPerPage: 10,
          },
        },
        // 5: advancedSyntax exact phrase + -term exclusion
        {
          indexName: "places",
          params: {
            query: '"coffee mug" -budget',
            advancedSyntax: true,
            hitsPerPage: 10,
          },
        },
        // 6: advancedSyntax excluded phrase
        {
          indexName: "places",
          params: {
            query: 'coffee -"coffee mug"',
            advancedSyntax: true,
            hitsPerPage: 10,
          },
        },
        // 7: relevantSort virtual replica price:asc with relevancyStrictness: 0 vs 85
        {
          indexName: "places:price:asc",
          params: {
            query: "coffee mug",
            relevancyStrictness: 0,
            facets: ["brand", "price"],
            hitsPerPage: 10,
          },
        },
        {
          indexName: "places:price:asc",
          params: {
            query: "coffee mug",
            relevancyStrictness: 85,
            facets: ["brand", "price"],
            hitsPerPage: 10,
          },
        },
        // 9: EN removeStopWords + ignorePlurals
        {
          indexName: "places",
          params: {
            query: "the coffee mugs for",
            removeStopWords: true,
            ignorePlurals: ["en"],
            typoTolerance: false,
            queryType: "prefixNone",
            hitsPerPage: 10,
          },
        },
        // 10: JA removeStopWords + ignorePlurals (長音揺れ + 粒子除去)
        {
          indexName: "places",
          params: {
            query: "陶器 の サーバ を",
            removeStopWords: true,
            ignorePlurals: true,
            queryLanguages: ["ja"],
            typoTolerance: false,
            queryType: "prefixNone",
            hitsPerPage: 10,
          },
        },
      ]);

      assert.equal(batch.results.length, 11, `${name}: expected 11 Phase 3 results`);

      // 0: aroundRadius 10km + aroundPrecision 500 (Shibuya 102 & Shinjuku 103 both quantize to 6000m bucket, tie-breaking by doc_id)
      assert.deepEqual(
        batch.results[0].hits.map((h) => h.objectID),
        ["101", "102", "103"],
        `${name}: aroundRadius 10km order with aroundPrecision 500`,
      );
      assert.equal(batch.results[0].hits[0]._rankingInfo.geoDistance, 0);
      assert.equal(batch.results[0].hits[0]._rankingInfo.geoPrecision, 500);
      assert.equal(batch.results[0].hits[1]._rankingInfo.geoDistance, 6000);
      assert.equal(batch.results[0].hits[2]._rankingInfo.geoDistance, 6000);
      assert.deepEqual(batch.results[0].hits[0]._rankingInfo.matchedGeoLocation, {
        lat: 35.6812,
        lng: 139.7671,
        distance: 0,
      });
      assert.deepEqual(batch.results[0].hits[0]._geoloc, { lat: 35.6812, lng: 139.7671 });

      // 1: _geo:desc with aroundRadius="all"
      assert.equal(batch.results[1].nbHits, 8, `${name}: aroundRadius=all`);
      assert.equal(batch.results[1].hits[0].objectID, "107", `${name}: farthest Sapporo first`);
      assert.equal(batch.results[1].hits[7].objectID, "108", `${name}: missing-geo last`);
      assert.equal(batch.results[1].hits[7]._rankingInfo.geoDistance, undefined);

      // 2: minimumAroundRadius expansion
      assert.deepEqual(
        batch.results[2].hits.map((h) => h.objectID),
        ["101", "103", "102", "104"],
        `${name}: minimumAroundRadius expands to include Yokohama`,
      );

      // 3: insideBoundingBox (Kansai)
      assert.deepEqual(
        batch.results[3].hits.map((h) => h.objectID).sort(),
        ["105", "106"],
        `${name}: insideBoundingBox Kansai`,
      );

      // 4: insidePolygon (Sapporo)
      assert.deepEqual(
        batch.results[4].hits.map((h) => h.objectID),
        ["107"],
        `${name}: insidePolygon Sapporo`,
      );

      // 5 & 6: advancedSyntax
      assert.deepEqual(
        batch.results[5].hits.map((h) => h.objectID).sort(),
        ["101", "108"],
        `${name}: exact phrase "coffee mug" -budget`,
      );
      assert.deepEqual(
        batch.results[6].hits.map((h) => h.objectID),
        ["102"],
        `${name}: excluded phrase coffee -"coffee mug"`,
      );

      // 7 & 8: relevantSort
      assert.equal(batch.results[7].appliedRelevancyStrictness, 0);
      assert.equal(batch.results[7].nbHits, 4);
      assert.equal(batch.results[8].appliedRelevancyStrictness, 85);
      assert.ok(
        batch.results[8].nbHits >= 1 && batch.results[8].nbHits < batch.results[7].nbHits,
        `${name}: relevancyStrictness=85 must prune weaker hits`,
      );
      const [brands] = await client.searchForFacetValues([
        {
          indexName: "places:price:asc",
          params: { query: "coffee mug", relevancyStrictness: 85, facetName: "brand" },
        },
      ]);
      assert.deepEqual(
        Object.fromEntries(brands.facetHits.map(({ value, count }) => [value, count])),
        batch.results[8].facets.brand,
        `${name}: facet search must apply the replica's relevance threshold`,
      );

      // 9 & 10: language processing
      assert.deepEqual(
        batch.results[9].hits.map((h) => h.objectID).sort(),
        ["101", "102", "107", "108"],
        `${name}: EN removeStopWords + ignorePlurals`,
      );
      assert.deepEqual(
        batch.results[10].hits.map((h) => h.objectID),
        ["105"],
        `${name}: JA removeStopWords + ignorePlurals`,
      );

      snapshots[name] = {
        geoRadius: {
          ids: batch.results[0].hits.map((h) => h.objectID),
          ri0: batch.results[0].hits[0]._rankingInfo,
          ri1: batch.results[0].hits[1]._rankingInfo,
        },
        geoDescIds: batch.results[1].hits.map((h) => h.objectID),
        minAroundIds: batch.results[2].hits.map((h) => h.objectID),
        bboxIds: batch.results[3].hits.map((h) => h.objectID),
        polyIds: batch.results[4].hits.map((h) => h.objectID),
        advPhraseIds: batch.results[5].hits.map((h) => h.objectID),
        advExclIds: batch.results[6].hits.map((h) => h.objectID),
        relSort0: {
          nbHits: batch.results[7].nbHits,
          applied: batch.results[7].appliedRelevancyStrictness,
          ids: batch.results[7].hits.map((h) => h.objectID),
          facets: batch.results[7].facets,
          facetsStats: batch.results[7].facets_stats,
        },
        relSort85: {
          nbHits: batch.results[8].nbHits,
          applied: batch.results[8].appliedRelevancyStrictness,
          ids: batch.results[8].hits.map((h) => h.objectID),
          facets: batch.results[8].facets,
          facetsStats: batch.results[8].facets_stats,
        },
        langEnIds: batch.results[9].hits.map((h) => h.objectID),
        langJaIds: batch.results[10].hits.map((h) => h.objectID),
      };
    }

    assert.deepEqual(snapshots.local, snapshots.http, "Phase 3: Local and HTTP must match 100%");
    if (snapshots.wasm) {
      assert.deepEqual(snapshots.wasm, snapshots.http, "Phase 3: Wasm and HTTP must match 100%");
    }
  } finally {
    if (wasmRegistry) wasmRegistry.free();
    db.close();
    child.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

/**
 * Lines for `[search]`, the same parameters of InstantSearch if there are any, those that opt out of the
 * default again, and a request whose result depends on it.
 */
const SEARCH_DEFAULTS = [
  ["limit = 2", { hitsPerPage: 2 }, { hitsPerPage: 20 }, { query: "mug" }],
  ["facet_limit = 1", { maxValuesPerFacet: 1 }, { maxValuesPerFacet: 20 }, { query: "mug", facets: ["brand"] }],
  ['sort_facet_values_by = "alpha"', { sortFacetValuesBy: "alpha" }, { sortFacetValuesBy: "count" }, { query: "mug", facets: ["brand"] }],
  ['attributes_to_retrieve = ["title", "price"]', { attributesToRetrieve: ["title", "price"] }, { attributesToRetrieve: ["*"] }, { query: "mug" }],
  ["attributes_to_retrieve = []", { attributesToRetrieve: [] }, { attributesToRetrieve: ["*"] }, { query: "mug" }],
  ["highlight = false", { attributesToHighlight: [] }, { attributesToHighlight: ["*"] }, { query: "mug" }],
  ['highlight = true\nattributes_to_highlight = ["title"]', { attributesToHighlight: ["title"] }, { attributesToHighlight: [] }, { query: "mug" }],
  ['attributes_to_snippet = ["title:1"]', { attributesToSnippet: ["title:1"] }, { attributesToSnippet: [] }, { query: "mug", snippetEllipsisText: "..." }],
  ["match_all_terms = false", null, null, { query: "blue mug" }],
  ['match_all_terms = false\nremove_words_if_no_results = "lastWords"', { removeWordsIfNoResults: "lastWords" }, { removeWordsIfNoResults: "none" }, { query: "blue mug sofa" }],
  ['query_type = "prefixNone"', { queryType: "prefixNone" }, { queryType: "prefixLast" }, { query: "stone" }],
  ["typo_tolerance = false", { typoTolerance: false }, { typoTolerance: true }, { query: "grean" }],
  ["min_word_size_for_1_typo = 6", { minWordSizefor1Typo: 6 }, { minWordSizefor1Typo: 4 }, { query: "grean" }],
  ["min_word_size_for_2_typos = 12", { minWordSizefor2Typos: 12 }, { minWordSizefor2Typos: 8 }, { query: "stanewara" }],
  ['disable_typo_tolerance_on_attributes = ["title"]', { disableTypoToleranceOnAttributes: ["title"] }, { disableTypoToleranceOnAttributes: [] }, { query: "grean" }],
  ['remove_stop_words = ["en"]', { removeStopWords: ["en"] }, { removeStopWords: false }, { query: "the mug" }],
  ["ignore_plurals = true", { ignorePlurals: true }, { ignorePlurals: false }, { query: "cups", typoTolerance: false }],
  ['query_languages = ["ja"]', { queryLanguages: ["ja"] }, { queryLanguages: [] }, { query: "the mug", removeStopWords: true }],
  ["boost = { price = 1.5 }", null, null, { query: "mug" }],
  ["relevancy_strictness = 95", { relevancyStrictness: 95 }, { relevancyStrictness: 0 }, { query: "mug", indexSuffix: ":price:asc" }],
  ["distinct = 1", { distinct: 1 }, { distinct: false }, { query: "mug", facets: ["brand"] }],
];

test("defaults of the index apply between the request and the adapter: HTTP, Wasm, and Local", async () => {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");
  const tmpDir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "silt-is-defaults-")));
  const rows = [
    { id: 1, title: "blue mug", body: "the green cup", brand: "Kinto", price: 10 },
    { id: 2, title: "red mug", body: "a present", brand: "Kinto", price: 900 },
    { id: 3, title: "green mug mug", body: "glass", brand: "Hario", price: 40 },
    { id: 4, title: "mug", body: "stoneware", brand: "Hario", price: 3000 },
    { id: 5, title: "yellow mug tree", body: "holds six mugs", brand: "Kinto", price: 70 },
    { id: 6, title: "blue stoneware plate", body: "goes with the mug", brand: "Arita", price: 5 },
  ];
  const jsonlPath = path.join(tmpDir, "rows.jsonl");
  fs.writeFileSync(jsonlPath, rows.map((row) => JSON.stringify(row)).join("\n"), "utf8");
  const indexPath = (alias) => path.join(tmpDir, `${alias}.silt`);
  const build = (alias, search) => {
    const schemaPath = path.join(tmpDir, `${alias}.toml`);
    const schema = `
attribute_for_distinct = "brand"

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[fields]
stored = ["price"]

[[fields.text]]
name = "title"
weight = 2.0
store = true

[[fields.text]]
name = "body"
weight = 1.0
store = true

[[fields.facet]]
name = "brand"
type = "string"

[[fields.fast]]
name = "price"
type = "i64"

[search]
${search}
`;
    fs.writeFileSync(schemaPath, schema, "utf8");
    const args = ["--config", schemaPath, "--source", jsonlPath, "--out", indexPath(alias)];
    execFileSync(siltBin, ["build", "--no-encrypt", ...args], { stdio: "pipe" });
  };
  const aliases = SEARCH_DEFAULTS.map((_, i) => `defaults${i}`);
  build("plain", "");
  SEARCH_DEFAULTS.forEach(([search], i) => build(aliases[i], search));
  aliases.push("plain");

  const port = await getFreePort();
  const url = `http://127.0.0.1:${port}`;
  const reload = ["--allow-reload", "--reload-dir", tmpDir];
  const args = ["serve", indexPath("plain"), "--alias", "plain", "--port", String(port), ...reload];
  const child = spawn(siltBin, args, { stdio: "ignore" });
  const db = new DatabaseSync(":memory:", { allowExtension: true });
  let wasmRegistry = null;
  try {
    await waitForHealth(url);
    const silt = loadSilt(db, { libraryPath: findNewestSiltLib() });
    for (const alias of aliases) {
      silt.open(alias, indexPath(alias));
      const body = JSON.stringify({ path: indexPath(alias) });
      const res = await fetch(`${url}/indexes/${alias}/reload`, { method: "POST", body });
      assert.equal(res.status, 200, await res.text());
    }
    const clients = {
      http: createSiltHttpSearchClient({ url }),
      local: createSiltLocalSearchClient(silt, { aliases }),
    };
    const wasmFilePath = path.resolve(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");
    if (process.env.SILT_REQUIRE_WASM === "1" || fs.existsSync(wasmFilePath)) {
      const wasmMod = await import("../../wasm/src/index.mjs");
      await wasmMod.initSiltWasm(fs.readFileSync(wasmFilePath));
      wasmRegistry = new wasmMod.SiltWasm();
      for (const alias of aliases) wasmRegistry.openBytes(alias, fs.readFileSync(indexPath(alias)));
      clients.wasm = createSiltWasmSearchClient(wasmRegistry);
    }

    const search = async (client, alias, { indexSuffix = "", ...params }) => {
      const { results } = await client.search([{ indexName: `${alias}${indexSuffix}`, params }]);
      const { index, params: _, processingTimeMS, ...result } = results[0];
      return result;
    };
    for (const [i, [name, same, other, request]] of SEARCH_DEFAULTS.entries()) {
      const answers = {};
      for (const [mode, client] of Object.entries(clients)) {
        const message = `${mode}: ${name}`;
        const byDefault = await search(client, aliases[i], request);
        const without = await search(client, "plain", request);
        assert.notDeepEqual(byDefault, without, `${message} changes nothing`);
        answers[mode] = { byDefault };
        if (!same) continue;
        const requested = await search(client, "plain", { ...request, ...same });
        assert.deepEqual(byDefault, requested, message);
        const replaced = await search(client, aliases[i], { ...request, ...other });
        const expected = await search(client, "plain", { ...request, ...other });
        // The neighbor of this key in the index has no parameter that replaces it.
        if (!name.startsWith("match_all_terms")) assert.deepEqual(replaced, expected, message);
        answers[mode].replaced = replaced;
      }
      for (const mode of Object.keys(clients)) {
        assert.deepEqual(answers[mode], answers.http, `${mode} and http: ${name}`);
      }
    }
  } finally {
    wasmRegistry?.free();
    db.close();
    child.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

// Options of `silt serve`, and the policy that means the same.
const POLICIES = [
  [
    ["--strict-public", "--allowed-attributes", "title,brand", "--allowed-query-attributes", "price"],
    { preset: "strict-public", allowed_attributes: ["title", "brand"], allowed_query_attributes: ["price"] },
  ],
  [
    ["--strict-public", "--allow-empty-query", "--max-offset", "5"],
    { preset: "strict-public", allow_all_attributes: true, allow_empty_query: true, max_offset: 5 },
  ],
  [["--max-limit", "3"], { max_limit: 3 }],
  [["--max-facet-limit", "1"], { max_facet_limit: 1 }],
  [["--allowed-attributes", "price"], { allowed_attributes: ["price"] }],
];

// What InstantSearch.js sends unless `escapeHTML` is off.
const WIDGET_TAGS = {
  highlightPreTag: "__ais-highlight__",
  highlightPostTag: "__/ais-highlight__",
};

// Requests that a policy limits, changes, or refuses.
const POLICY_REQUESTS = [
  { query: "mug", ...WIDGET_TAGS },
  { query: "mug", attributesToSnippet: ["title:2"], ...WIDGET_TAGS },
  { query: "mug", ...WIDGET_TAGS, highlightPostTag: "</b>" },
  { query: "mug" },
  { query: "" },
  { query: "mug", hitsPerPage: 2, page: 1 },
  { query: "mug", hitsPerPage: 2, page: 2 },
  { query: "mug", hitsPerPage: 2, page: 3 },
  { query: "mug", hitsPerPage: 4, page: 1 },
  { query: "mug", hitsPerPage: 51 },
  { query: "mug", hitsPerPage: 0 },
  { query: "mug", offset: 1 },
  { query: "mug", offset: 1, length: 2 },
  { query: "mug", offset: 200 },
  { query: "mug", facets: ["*"] },
  { query: "mug", facets: ["brand", "price"] },
  { query: "mug", facets: ["brand", "unknown"] },
  { query: "mug", facets: ["supplier"] },
  { query: "mug", facets: ["cost"] },
  { query: "mug", facets: ["brand"], maxValuesPerFacet: 1 },
  { query: "mug", facets: ["brand"], maxValuesPerFacet: 5000 },
  { query: "mug", highlightPreTag: "<b>", highlightPostTag: "</b>" },
  { query: "mug", attributesToRetrieve: ["title", "note"] },
  { query: "mug", attributesToRetrieve: ["price"], attributesToHighlight: [] },
  { query: "mug", attributesToSnippet: ["title:2"] },
  { query: "mug", facetFilters: ["supplier:acme"] },
  { query: "mug", facetFilters: ["brand:Kinto"] },
  { query: "mug", numericFilters: ["price>50"] },
  { query: "mug", filters: "cost > 1" },
  { query: "mug", getRankingInfo: true },
  { query: "mug", indexSuffix: ":price:asc" },
  { query: "mug", indexSuffix: ":cost:asc" },
];

const POLICY_FACET_REQUESTS = [
  { facetName: "brand", facetQuery: "" },
  { facetName: "brand", facetQuery: "ki" },
  { facetName: "brand", facetQuery: "ki", ...WIDGET_TAGS },
  { facetName: "brand", facetQuery: "ki", highlightPreTag: "<b>", highlightPostTag: "</b>" },
  { facetName: "brand", facetQuery: "ki", highlightPreTag: "<".repeat(5000) },
  { facetName: "brand", facetQuery: "", maxFacetHits: 5000 },
  { facetName: "brand", facetQuery: "", maxFacetHits: 1 },
  { facetName: "supplier", facetQuery: "a" },
  { facetName: "unknown", facetQuery: "a" },
];

test("a policy means the same as the options of `silt serve`: HTTP, Wasm, and Local", async () => {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");
  const tmpDir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "silt-is-policy-")));
  const rows = Array.from({ length: 12 }, (_, i) => ({
    id: i + 1,
    title: `mug & lid ${i + 1}`,
    note: `internal note ${i + 1}`,
    brand: ["Kinto", "Hario", "Arita"][i % 3],
    supplier: ["acme", "apex"][i % 2],
    price: (i + 1) * 10,
    cost: i + 1,
  }));
  const jsonlPath = path.join(tmpDir, "rows.jsonl");
  fs.writeFileSync(jsonlPath, rows.map((row) => JSON.stringify(row)).join("\n"), "utf8");
  const schemaPath = path.join(tmpDir, "schema.toml");
  const text = ["title", "note"].map((name) => `[[fields.text]]\nname = "${name}"\nweight = 1.0\nstore = true\n`);
  const facet = ["brand", "supplier"].map((name) => `[[fields.facet]]\nname = "${name}"\ntype = "string"\n`);
  const fast = ["price", "cost"].map((name) => `[[fields.fast]]\nname = "${name}"\ntype = "i64"\n`);
  const schema = [
    '[source]\nid_column = "id"\n',
    '[tokenizer]\npreset = "ja_en_default"\n',
    '[fields]\nstored = ["price", "cost"]\n',
    ...text,
    ...facet,
    ...fast,
  ];
  fs.writeFileSync(schemaPath, schema.join("\n"), "utf8");
  const indexPath = path.join(tmpDir, "shop.silt");
  const buildArgs = ["--config", schemaPath, "--source", jsonlPath, "--out", indexPath];
  execFileSync(siltBin, ["build", "--no-encrypt", ...buildArgs], { stdio: "pipe" });

  const db = new DatabaseSync(":memory:", { allowExtension: true });
  const children = [];
  const owned = [];
  try {
    const silt = loadSilt(db, { libraryPath: findNewestSiltLib() });
    silt.open("shop", indexPath);
    let clients = {};
    let wasmMod = null;
    const wasmFilePath = path.resolve(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");
    if (process.env.SILT_REQUIRE_WASM === "1" || fs.existsSync(wasmFilePath)) {
      wasmMod = await import("../../wasm/src/index.mjs");
      await wasmMod.initSiltWasm(fs.readFileSync(wasmFilePath));
      owned.push(new wasmMod.SiltWasm(), wasmMod.SiltSingleIndex.fromBytes(fs.readFileSync(indexPath)));
      owned[0].openBytes("shop", fs.readFileSync(indexPath));
    }

    // The answer without what differs between any two searches, or else why it was refused.
    const answer = async (search) => {
      try {
        const { processingTimeMS, params: _, ...result } = await search();
        return { result };
      } catch (err) {
        return { refusal: err.message };
      }
    };
    const assertSame = async (request, search) => {
      const http = await answer(() => search(clients.http));
      const reason = http.refusal && JSON.parse(http.refusal.slice(http.refusal.indexOf("{"))).error;
      for (const [mode, client] of Object.entries(clients)) {
        const message = `${mode}: ${JSON.stringify(request).slice(0, 200)}`;
        const { result, refusal } = await answer(() => search(client));
        assert.deepEqual(result, http.result, message);
        if (reason) assert.ok(refusal.includes(reason) || mode === "http", `${message}: ${refusal}, not ${reason}`);
      }
      return reason;
    };

    for (const [args, policy] of POLICIES) {
      const port = await getFreePort();
      const url = `http://127.0.0.1:${port}`;
      const serveArgs = ["serve", indexPath, "--alias", "shop", "--port", String(port), ...args];
      children.push(spawn(siltBin, serveArgs, { stdio: "ignore" }));
      await waitForHealth(url);
      clients = {
        http: createSiltHttpSearchClient({ url }),
        local: createSiltLocalSearchClient(silt, { aliases: ["shop"], policy }),
      };
      if (wasmMod) {
        clients.wasm = createSiltWasmSearchClient(owned[0], { policy });
        clients.single = createSiltWasmSearchClient(owned[1], { defaultAlias: "shop", policy });
      }

      const reasons = [];
      for (const { indexSuffix = "", ...params } of POLICY_REQUESTS) {
        const request = { indexName: `shop${indexSuffix}`, params };
        reasons.push(await assertSame(request, async (client) => (await client.search([request])).results[0]));
      }
      for (const { facetName, ...params } of POLICY_FACET_REQUESTS) {
        const request = { indexName: "shop", params: { facetName, ...params } };
        reasons.push(await assertSame(request, async (client) => (await client.searchForFacetValues([request]))[0]));
      }
      // Widgets show their matches even if the policy keeps the tags of requests from the engine.
      if (policy.allowed_attributes?.includes("title") ?? true) {
        const params = { query: "mug", attributesToSnippet: ["title:5"], ...WIDGET_TAGS };
        const { results } = await clients.http.search([{ indexName: "shop", params }]);
        const [hit] = results[0].hits;
        const expected = `__ais-highlight__mug__/ais-highlight__ & lid ${hit.objectID}`;
        assert.equal(hit._highlightResult.title.value, expected, args.join(" "));
        assert.equal(hit._snippetResult.title.value, expected, args.join(" "));
      }
      const refusals = reasons.filter(Boolean).length;
      assert.ok(refusals > 0 && refusals < reasons.length, `${refusals} refusals`);
    }
  } finally {
    for (const it of owned) it.free();
    db.close();
    for (const child of children) child.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("a client never ignores its policy", () => {
  const engine = { search: () => ({}), info: () => ({}), aliases: () => ["shop"] };
  const enforcing = { ...engine, searchWithPolicy: () => ({}), infoWithPolicy: () => ({}) };
  const policy = { preset: "strict-public", allowed_attributes: ["title"] };
  for (const create of [createSiltWasmSearchClient, createSiltLocalSearchClient]) {
    assert.ok(create(enforcing, { policy }));
    assert.throws(() => create(engine, { policy }), /cannot enforce a `policy`/);
    for (const lost of [undefined, null, "", "{}", [], new Map(), Promise.resolve(policy)]) {
      assert.throws(() => create(enforcing, { policy: lost }), /must be a search policy/);
    }
  }
  for (const given of [policy, undefined]) {
    const options = { url: "http://127.0.0.1:7700", policy: given };
    assert.throws(() => createSiltHttpSearchClient(options), /takes no `policy`/);
  }
});

const EVENT_CASES = JSON.parse(
  fs.readFileSync(path.join(repoRoot, "sdks", "testdata", "events.json"), "utf8"),
);

test("the records of `onSearch` are the lines of `silt serve --search-log`", async () => {
  const siltBin = findSiltCli();
  assert.ok(siltBin, "expected compiled silt CLI in target/{release,debug}/silt");
  const tmpDir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "silt-is-log-")));
  const rows = [
    { id: 1, title: "マグカップ", brand: "Kinto", price: 1200 },
    { id: 2, title: "マグカップ 大", brand: "Hario", price: 1800 },
    { id: 3, title: "陶器の皿", brand: "Hario", price: 900 },
  ];
  const jsonlPath = path.join(tmpDir, "rows.jsonl");
  fs.writeFileSync(jsonlPath, rows.map((row) => JSON.stringify(row)).join("\n"), "utf8");
  const schemaPath = path.join(tmpDir, "schema.toml");
  const schema = `
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 1.0
store = true

[[fields.facet]]
name = "brand"
type = "string"

[[fields.fast]]
name = "price"
type = "i64"
`;
  fs.writeFileSync(schemaPath, schema, "utf8");
  const indexPath = path.join(tmpDir, "shop.silt");
  const buildArgs = ["--config", schemaPath, "--source", jsonlPath, "--out", indexPath];
  execFileSync(siltBin, ["build", "--no-encrypt", ...buildArgs], { stdio: "pipe" });

  const logPath = path.join(tmpDir, "search.jsonl");
  const port = await getFreePort();
  const url = `http://127.0.0.1:${port}`;
  const policy = { max_limit: 50 };
  const serveArgs = ["serve", indexPath, "--alias", "shop", "--port", String(port)];
  const logArgs = ["--max-limit", "50", "--search-log", logPath];
  const child = spawn(siltBin, [...serveArgs, ...logArgs], { stdio: "ignore" });
  const db = new DatabaseSync(":memory:", { allowExtension: true });
  let wasmRegistry = null;
  try {
    await waitForHealth(url);
    const silt = loadSilt(db, { libraryPath: findNewestSiltLib() });
    silt.open("shop", indexPath);
    const records = { local: [] };
    const keep = (mode) => ({ policy, onSearch: (record) => void records[mode].push(record) });
    const clients = {
      http: createSiltHttpSearchClient({ url }),
      local: createSiltLocalSearchClient(silt, { aliases: ["shop"], ...keep("local") }),
    };
    const wasmFilePath = path.resolve(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");
    if (process.env.SILT_REQUIRE_WASM === "1" || fs.existsSync(wasmFilePath)) {
      const wasmMod = await import("../../wasm/src/index.mjs");
      await wasmMod.initSiltWasm(fs.readFileSync(wasmFilePath));
      wasmRegistry = new wasmMod.SiltWasm();
      wasmRegistry.openBytes("shop", fs.readFileSync(indexPath));
      records.wasm = [];
      clients.wasm = createSiltWasmSearchClient(wasmRegistry, keep("wasm"));
    }

    const search = (params, indexName = "shop") => ({ indexName, params });
    const user = { userToken: "anonymous-1", clickAnalytics: true };
    const requests = [
      search({ query: "ﾏｸﾞｶｯﾌﾟ", hitsPerPage: 1, ...user, analyticsTags: ["app", "x".repeat(101)] }),
      search({ query: "マグ", page: 1, hitsPerPage: 1, userToken: "taro@example.com" }),
      search(
        { query: "", facetFilters: [["brand:Hario", "brand:Kinto"]], numericFilters: ["price>=1000"] },
        "shop:price:asc",
      ),
      search("query=%E7%84%A1%E3%81%84&analyticsTags=a,b&clickAnalytics=true"),
      search({ query: "マグ", analytics: false }),
      search("query=x&analytics=false"),
      { type: "facet", indexName: "shop", facet: "brand", params: { facetQuery: "ki" } },
    ];
    const refused = search({ query: "マグ", hitsPerPage: 51, ...user });
    for (const client of Object.values(clients)) {
      await client.search(requests);
      await assert.rejects(client.search([refused]), /max_limit/);
    }

    const readLog = () => {
      const lines = fs.readFileSync(logPath, "utf8").trim().split("\n");
      return lines.map((line) => JSON.parse(line));
    };
    // What differs between any two searches, and what only a server knows.
    const comparable = ({ time, duration_ms, query_id, status, ...record }) => {
      assert.match(time, /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/);
      return { ...record, isTimed: typeof duration_ms, hasId: /^[0-9a-f]{32}$/.test(query_id) };
    };
    const logged = readLog();
    assert.equal(logged.length, 5);
    const expected = logged.slice(0, 4).map(comparable);
    assert.deepEqual(
      expected.map(({ hasId, tags, user_token }) => [hasId, tags, user_token]),
      [
        [true, ["app"], "anonymous-1"],
        [false, undefined, undefined],
        [false, undefined, undefined],
        [true, ["a", "b"], undefined],
      ],
    );
    for (const [mode, all] of Object.entries(records)) {
      assert.deepEqual(all.slice(0, 4).map(comparable), expected, mode);
      const { time, ...failed } = all[4];
      assert.ok(logged[4].error && failed.error.includes(logged[4].error), `${mode}: ${failed.error}`);
      const { event, index, query, severity, user_token } = logged[4];
      assert.deepEqual(failed, { event, index, query, severity, user_token, error: failed.error });
      assert.equal(all.length, 5);
    }

    // The report reads both, although a record of a client has no status.
    const recordsPath = path.join(tmpDir, "records.jsonl");
    fs.writeFileSync(recordsPath, records.local.map((record) => JSON.stringify(record)).join("\n"));
    const report = (file) => {
      const text = execFileSync(siltBin, ["report", "--json", file], { encoding: "utf8" });
      const { from, to, duration_ms, errors, ...counts } = JSON.parse(text);
      return counts;
    };
    assert.deepEqual(report(recordsPath), report(logPath));

    const post = (body) => fetch(`${url}/1/events`, { method: "POST", body: JSON.stringify(body) });
    for (const { events } of EVENT_CASES.accepted) {
      const before = readLog().length;
      assert.equal((await post({ events })).status, 200);
      const lines = readLog().slice(before);
      const parsed = parseInsightsEvents({ events }, ["shop"]);
      const withoutTime = ({ time, ...record }) => record;
      assert.deepEqual(parsed.map(withoutTime), lines.map(withoutTime));
    }
    const unknown = { eventType: "view", eventName: "a", index: "other:price:asc", objectIDs: ["1"] };
    const { message } = await (await post({ events: [unknown] })).json();
    assert.throws(() => parseInsightsEvents({ events: [unknown] }, ["shop"]), { message });
  } finally {
    wasmRegistry?.free();
    db.close();
    child.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("parseInsightsEvents reads the events that all implementations share", () => {
  for (const { events, records } of EVENT_CASES.accepted) {
    const parsed = parseInsightsEvents({ events }, new Set(["shop"]));
    const withoutEnvelope = parsed.map(({ time, severity, ...record }) => record);
    assert.deepEqual(withoutEnvelope, records);
  }
  for (const { body, reason } of EVENT_CASES.refused) {
    assert.throws(() => parseInsightsEvents(body, ["shop"]), { name: "TypeError", message: reason });
  }
  for (const body of [undefined, null, "", { events: [null] }, { events: Array(1001).fill({}) }]) {
    assert.throws(() => parseInsightsEvents(body, ["shop"]), TypeError);
  }
});

test("a search goes on if its log fails", async (t) => {
  const engine = {
    aliases: () => ["shop"],
    info: () => ({ facet_fields: [], fast_fields: [] }),
    search: () => ({ total_hits: 0, hits: [], facets: {} }),
  };
  const { mock } = t.mock.method(console, "error", () => {});
  const failures = [
    () => {
      throw new Error("disk full");
    },
    () => Promise.reject(new Error("offline")),
  ];
  for (const onSearch of failures) {
    const client = createSiltWasmSearchClient(engine, { onSearch });
    const { results } = await client.search([{ indexName: "shop", params: { query: "a" } }]);
    assert.equal(results[0].nbHits, 0);
  }
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(mock.callCount(), failures.length);
  assert.throws(() => createSiltWasmSearchClient(engine, { onSearch: "log" }), /`onSearch` must be/);
});

test("browsers send a token by which a log can tell what belongs to one search", async (t) => {
  const bodies = [];
  const fetchMock = async (_url, { body }) => {
    bodies.push(JSON.parse(body));
    return Response.json({ results: [] });
  };
  const tokens = async (options, requests) => {
    const client = createSiltHttpSearchClient({ url: "http://127.0.0.1:1", fetch: fetchMock, ...options });
    await client.search(requests);
    return bodies.pop().requests.map((request) => parseAlgoliaParams(request).userToken);
  };
  const records = [];
  const engine = {
    aliases: () => ["shop"],
    info: () => ({ facet_fields: [], fast_fields: [] }),
    search: () => ({ total_hits: 0, hits: [], facets: {} }),
  };
  const search = [{ indexName: "shop", params: { query: "a" } }];
  // One client of a server searches for many users.
  assert.deepEqual(await tokens({}, search), [undefined]);

  globalThis.document = {};
  t.after(() => delete globalThis.document);
  const [token] = await tokens({}, search);
  assert.match(token, /^anonymous-[0-9a-f]{32}$/);
  const own = [
    { indexName: "shop", params: { query: "a", userToken: "u1" } },
    { indexName: "shop", params: "query=a&userToken=u2" },
    { indexName: "shop", query: "a", userToken: "u3" },
  ];
  assert.deepEqual(await tokens({}, [...search, ...own]), [token, "u1", "u2", "u3"]);
  assert.deepEqual(await tokens({ userToken: "session-1" }, search), ["session-1"]);
  assert.deepEqual(await tokens({ userToken: false }, search), [undefined]);

  const onSearch = (record) => void records.push(record.user_token);
  await createSiltWasmSearchClient(engine, { onSearch }).search([...search, ...own]);
  await createSiltWasmSearchClient(engine, { onSearch, userToken: false }).search(search);
  assert.deepEqual(records, [token, "u1", "u2", "u3", undefined]);
  for (const userToken of ["", "taro@example.com", null]) {
    assert.throws(() => createSiltHttpSearchClient({ url: "http://127.0.0.1:1", userToken }), /`userToken` must/);
    assert.throws(() => createSiltWasmSearchClient(engine, { userToken }), /`userToken` must/);
  }
});
