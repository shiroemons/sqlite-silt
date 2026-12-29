import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { createPlacesClient, examples } from "../target/pages/places-client.mjs";
import { initSync, SiltIndex } from "../target/pages/silt_wasm.js";

initSync({ module: readFileSync("target/pages/silt_wasm_bg.wasm") });
const index = SiltIndex.fromBytes(readFileSync("target/pages/places.silt"));

function request(params, indexName = "places") {
  return { indexName, params: { hitsPerPage: 5, ...params } };
}

async function run(...requests) {
  const calls = [];
  const client = createPlacesClient(index, (input, query, result) => calls.push({ input, query, result }));
  const { results } = await client.search(requests);
  assert.equal(results.length, requests.length);
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].input, requests[0]);
  assert.deepEqual(calls[0].result, results[0]);
  return calls[0];
}

test("地名の一覧は5件ずつで、次のページの先頭は6件目になる", async () => {
  const first = await run(request({ page: 0 }));
  const next = await run(request({ page: 1 }));
  assert.equal(first.result.nbHits, 40);
  assert.equal(first.result.nbPages, 8);
  assert.equal(next.query.offset, 5);
  const hits = [...first.result.hits, ...next.result.hits];
  assert.equal(new Set(hits.map(hit => hit.objectID)).size, 10);
});

test("ひらがなの同義語と英字の打ち間違いを検索できる", async () => {
  const airports = await run(request(examples.airport));
  assert.equal(airports.result.nbHits, 4);
  assert.ok(airports.result.hits.every(hit => hit.name_ja.includes("空港")));
  const typo = await run(request(examples.typo));
  assert.deepEqual(typo.result.hits.map(hit => hit.name_ja), ["渋谷"]);
});

test("関東の駅を表示し、集計を併用しても一覧用の条件を表示する", async () => {
  const { query, hierarchicalMenu } = examples.rail;
  const area = hierarchicalMenu["area.lvl0"][0];
  const selected = await run(
    request({ query, facets: ["area.lvl1"], facetFilters: [[`area.lvl0:${area}`]] }),
    request({ query, facets: ["area.lvl0"], hitsPerPage: 0 }),
  );
  assert.deepEqual(selected.query.filter, { "area.lvl0": ["関東"] });
  assert.equal(selected.query.limit, 5);
  assert.deepEqual(selected.result.hits.map(hit => hit.name_ja).sort(), ["新宿駅", "東京駅"]);
});

test("標高の下限と並び順を同じ索引に適用する", async () => {
  const { range, sortBy } = examples.mountains;
  const min = range.elevation_m.split(":")[0];
  const { result, query } = await run(request({ numericFilters: [`elevation_m>=${min}`] }, sortBy));
  assert.deepEqual(query.sort, ["elevation_m:desc"]);
  assert.deepEqual(query.filter, { elevation_m: { gte: 1500 } });
  assert.deepEqual(result.hits.map(hit => hit.name_ja), ["富士山", "北岳", "旭岳", "阿蘇山"]);
});

test("種別の複数選択と標高の範囲指定を組み合わせられる", async () => {
  const { result } = await run(request({
    facetFilters: [["category:河川・湖沼", "category:山・島・地形"]],
    numericFilters: ["elevation_m>=80", "elevation_m<=600"],
  }));
  assert.deepEqual(result.hits.map(hit => hit.name_ja).sort(), ["厳島", "琵琶湖", "高尾山"]);
});

test("候補が空でも検索語をそのまま比較できる", async () => {
  const { query, result } = await run(request({ query: "存在しない地名abcxyz" }));
  assert.equal(result.nbHits, 0);
  assert.equal(query.q, "存在しない地名abcxyz");
});
