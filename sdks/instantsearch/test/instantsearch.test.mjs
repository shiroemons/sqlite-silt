import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  createSiltHttpSearchClient,
  createSiltLocalSearchClient,
  createSiltWasmSearchClient,
  formatSiltResponseForAlgolia,
  parseAlgoliaParams,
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
          fields: { name: "富士山", elevation_m: 3776 },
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
  assert.equal(formatted.hits[0]._highlightResult.name.matchLevel, "full");
  assert.deepEqual(formatted.facets, { prefecture: { 静岡県: 1 } });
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
