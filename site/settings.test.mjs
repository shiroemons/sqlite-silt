import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { defaultKeys, policy, query, schema } from "../target/pages/settings-data.js";
import { initSync, SiltIndex } from "../target/pages/silt_wasm.js";

initSync({ module: readFileSync("target/pages/silt_wasm_bg.wasm") });
const catalog = SiltIndex.fromBytes(readFileSync("target/pages/catalog.silt"));
const places = SiltIndex.fromBytes(readFileSync("target/pages/places.silt"));

test("各テーマに固有のリンクがあり、検索の既定値はスキーマと一致する", () => {
  const topics = [...query, ...schema, ...policy];
  assert.equal(new Set(topics.map(topic => topic.id)).size, topics.length);
  const { properties } = JSON.parse(readFileSync("schemas/schema.toml.json", "utf8"));
  assert.deepEqual([...defaultKeys].sort(), Object.keys(properties.search.properties).sort());
  const available = query.flatMap(topic => topic.fields.map(([key]) => key));
  for (const key of defaultKeys) assert.ok(available.includes(key), key);
});

test("2種類のプリセットの上限と許可設定は実際のポリシーと一致する", () => {
  const normal = JSON.parse(catalog.infoWithPolicyJson("{}")).policy;
  const strict = JSON.parse(catalog.infoWithPolicyJson('{"preset":"strict-public","allowed_attributes":["title"]}')).policy;
  for (const [key, , value, , restriction] of policy.flatMap(topic => topic.fields)) {
    if (restriction === undefined) continue;
    assert.equal(normal[key], value, key);
    assert.equal(strict[key], restriction, key);
  }
});

for (const topic of [...query, ...policy]) {
  test(`公開する索引で「${topic.title}」の例に一致するデータがある`, () => {
    const index = topic.places ? places : catalog;
    const sample = JSON.stringify(topic.example);
    const result = topic.request
      ? index.searchWithPolicyJson(JSON.stringify(topic.request), sample)
      : index.searchJson(sample);
    const { hits, total_hits, facets } = JSON.parse(result);
    assert.ok(total_hits > 0);
    if ((topic.request ?? topic.example).limit === 0) assert.ok(Object.keys(facets).length > 0);
    else assert.ok(hits.length > 0);
  });
}

test("タイプミスの許容と取得上限を変えると説明どおりに結果が変わる", () => {
  const { example } = query.find(topic => topic.id === "typo");
  const exact = catalog.searchJson(JSON.stringify({ ...example, typo_tolerance: false }));
  assert.equal(JSON.parse(exact).total_hits, 0);
  const limits = policy.find(topic => topic.id === "limits");
  const reduced = JSON.stringify({ ...limits.example, max_limit: 2 });
  assert.throws(() => catalog.searchWithPolicyJson(JSON.stringify(limits.request), reduced), /max_limit/);
});

test("索引の設定例を組み合わせて商品と地名のスキーマを検査できる", t => {
  const dir = mkdtempSync(join(tmpdir(), "silt-pages-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const config = join(dir, "schema.toml");
  const examples = Object.fromEntries(schema.map(topic => [topic.id, topic.example]));
  const check = (source, parts) => {
    writeFileSync(config, parts.join("\n\n"));
    execFileSync("target/debug/silt", ["build", "--config", config, "--source", source, "--check", "--deny-warnings"]);
  };
  // テーブルの外に書く設定を先頭にし、列名が異なる地名の例は別の入力で検査する。
  check("examples/data/catalog.jsonl", [
    examples.size, examples.partial, examples.source, examples.text, examples.numeric,
    examples.defaults, examples.ranking, examples.rules,
  ]);
  check("examples/open-data/data/sample_jp_places.tsv", [
    '[source]\nid_column = "geonameid"\n[tokenizer]\npreset = "ja_en_default"\n[[fields.text]]\nname = "name_ja"\nweight = 1.0',
    examples.hierarchy, examples.coordinates,
  ]);
});
