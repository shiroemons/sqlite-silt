import { defaultKeys, policy, query, schema } from "./settings-data.js";

const scopes = [
  {
    title: "検索条件", topics: query, file: "query-spec.md",
    note: "検索ごとに JSON で指定します。省略した項目は索引の [search]、次に Silt の既定値を使います。ここでは Silt に直接渡す場合の既定値を示しています。",
  },
  {
    title: "索引の構築", topics: schema, file: "schema-guide.md",
    note: "例は schema.toml の一部です。手元の設定に追加し、silt build で索引を作り直してから読み込みます。先に --check を付けて実行すると、ファイルを作らずに設定とデータを検査できます。",
  },
  {
    title: "検索ポリシー", topics: policy, file: "configuration.md",
    note: "サーバー側で silt serve やポリシー対応の検索関数に適用します。この例はブラウザ内で動作を確認するためのものです。配布した索引の内容をポリシーで隠すことはできません。",
  },
];
const topics = scopes.flatMap(scope => scope.topics);
const keys = new Set(query.flatMap(topic => topic.fields.map(([key]) => key)));
const byId = id => document.getElementById(id);
const find = byId("find");
const picker = byId("topic");
const params = byId("params");
const message = byId("message");
const preview = byId("preview");
const response = byId("response");
const copy = byId("copy-example");
let current;
let original;
let copyTimer;

function element(tag, text) {
  const node = document.createElement(tag);
  node.textContent = text;
  return node;
}

function link(label, path, active = false) {
  const anchor = element("a", label);
  anchor.href = "#" + path;
  if (active) anchor.setAttribute("aria-current", "page");
  return anchor;
}

function option([key, type, initial, description, strict]) {
  const item = document.createElement("div");
  const name = link(key, current.id + "/" + key);
  const meta = element("span", type);
  let values = String(initial).includes("必須") ? initial : `既定値  ${initial}`;
  if (strict !== undefined) values = `default  ${initial}　strict-public  ${strict}`;
  const heading = document.createElement("div");
  heading.append(name, meta);
  item.append(heading, element("code", values), element("p", description));
  if (query.includes(current) && defaultKeys.has(key)) meta.textContent += "　[search] 対応";
  item.tabIndex = -1;
  return item;
}

function showTopic(navigate = false) {
  const [id, key] = location.hash.slice(1).split("/");
  const previous = current;
  current = topics.find(topic => topic.id === id) ?? query[0];
  const scope = scopes.find(group => group.topics.includes(current));
  document.title = current.title + " — Silt 設定リファレンス";
  find.value = "";
  byId("found").hidden = true;
  byId("reference").hidden = false;
  byId("scopes").replaceChildren(...scopes.map(group =>
    link(group.title, group.topics[0].id, group === scope)));
  byId("topics").replaceChildren(...scope.topics.map(topic =>
    link(topic.title, topic.id, topic === current)));
  picker.replaceChildren(...scope.topics.map(topic => new Option(topic.title, topic.id)));
  picker.value = current.id;
  byId("title").textContent = current.title;
  byId("jump").textContent = `設定項目 ${current.fields.length}件 ↓`;
  byId("intro").textContent = current.intro;
  byId("note").textContent = scope.note;
  byId("guide").textContent = `${scope.title}の仕様を読む（英語）↗`;
  byId("guide").href = "https://github.com/shiroemons/sqlite-silt/blob/main/docs/" + scope.file;
  byId("options").replaceChildren(...current.fields.map(option));
  byId("widgets").hidden = !["matching", "filter", "sort", "pagination", "facets", "highlight", "numeric", "hierarchy"].includes(current.id);
  byId("save-default").hidden = !query.includes(current) || !current.fields.some(([name]) => defaultKeys.has(name));
  byId("defaults-list").hidden = id !== "defaults";
  if (previous !== current) setupExample();

  const row = byId("options").children[current.fields.findIndex(([name]) => name === key)];
  if (row) {
    row.classList.add("selected");
    row.scrollIntoView({ block: "start" });
    if (navigate) row.focus({ preventScroll: true });
  } else if (navigate) {
    byId("title").focus({ preventScroll: true });
    if (byId("scopes").getBoundingClientRect().top < 0) window.scrollTo(0, 0);
  }
}

function searchSettings() {
  const term = find.value.trim().normalize("NFKC").toLowerCase();
  byId("reference").hidden = Boolean(term);
  byId("found").hidden = !term;
  if (!term) return;
  const words = term.split(/\s+/);
  const matches = [];
  for (const group of scopes) {
    for (const topic of group.topics) {
      for (const [key, type, , description] of topic.fields) {
        const defaults = group.topics === query && defaultKeys.has(key) ? "[search] 既定値" : "";
        const text = [key, group.title, topic.title, type, description, defaults].join(" ").normalize("NFKC").toLowerCase();
        if (!words.every(word => text.includes(word))) continue;
        const result = link("", topic.id + "/" + key);
        result.append(element("code", key), element("span", group.title + " / " + topic.title), element("p", description));
        let priority = 2;
        if (key === term) priority = 0;
        else if (key.split(/[._]/).includes(term) || topic.title.includes(term)) priority = 1;
        matches.push({ priority, result });
      }
    }
  }
  matches.sort((a, b) => a.priority - b.priority);
  byId("matches").replaceChildren(...matches.map(match => match.result));
  byId("summary").textContent = matches.length ? `${matches.length} 件の設定` : "該当する設定がありません。別の言葉で検索してください。";
}

const indexes = new Map();
let wasm;
async function loadIndex(name) {
  if (!wasm) {
    wasm = import("./silt_wasm.js").then(async module => {
      await module.default();
      return module.SiltIndex;
    });
  }
  const SiltIndex = await wasm;
  const res = await fetch(`./${name}.silt`);
  if (!res.ok) throw new Error(`${name}.silt: HTTP ${res.status}`);
  return SiltIndex.fromBytes(new Uint8Array(await res.arrayBuffer()));
}

function clearResult(text) {
  preview.replaceChildren();
  response.hidden = true;
  response.querySelector("pre").textContent = "";
  if (message.textContent !== text) message.textContent = text;
  message.className = "";
}

function showResult(data) {
  const { hits, total_hits } = data;
  message.textContent = `${total_hits} 件が一致` + (hits.length !== total_hits ? `（${hits.length} 件取得）` : "");
  for (const { fields, external_id } of hits.slice(0, 3)) {
    const row = document.createElement("div");
    row.append(element("span", fields?.title ?? fields?.name_ja ?? `ID ${external_id}`));
    if (fields?.price_yen != null) row.append(element("span", fields.price_yen.toLocaleString("ja-JP") + "円"));
    preview.append(row);
  }
  if (hits.length > 3) preview.append(element("small", `ほか ${hits.length - 3} 件`));
  response.querySelector("pre").textContent = JSON.stringify(data, null, 2);
  response.hidden = false;
}

// 例の切り替えや編集後に、前の索引の読み込み完了で結果を上書きしない。
let revision = 0;
async function run() {
  const version = ++revision;
  const name = current.places ? "places" : "catalog";
  clearResult("読み込み中…");
  let index;
  try {
    if (!indexes.has(name)) indexes.set(name, loadIndex(name));
    index = await indexes.get(name);
  } catch (error) {
    indexes.delete(name);
    wasm = undefined;
    console.error(error);
    if (version === revision) clearResult("サンプルを読み込めませんでした。再実行してください。");
    return;
  }
  if (version !== revision) return;
  try {
    const input = JSON.parse(params.value);
    if (!input || typeof input !== "object" || Array.isArray(input)) throw new Error("JSON オブジェクトを指定してください。");
    if (!current.request) {
      const unknown = Object.keys(input).find(key => !keys.has(key));
      if (unknown !== undefined) throw new Error(`検索条件「${unknown}」は設定一覧にありません。`);
    }
    const result = current.request
      ? index.searchWithPolicyJson(JSON.stringify(current.request), params.value)
      : index.searchJson(params.value);
    showResult(JSON.parse(result));
  } catch (error) {
    message.className = "error";
    message.textContent = error instanceof SyntaxError ? "JSON の形式を確認してください。" : `実行できませんでした。 ${error.message}`;
  }
}

function setupExample() {
  revision++;
  const isToml = schema.includes(current);
  const dataset = current.places ? "地名" : "商品";
  clearTimeout(copyTimer);
  copy.textContent = "コピー";
  byId("toml").hidden = !isToml;
  byId("runner").hidden = byId("reset-example").hidden = params.hidden = isToml;
  byId("given").hidden = !current.request;
  response.open = false;
  if (isToml) {
    byId("format").textContent = "schema.toml の記述例";
    original = current.example;
    byId("toml").textContent = original;
    return;
  }
  byId("format").textContent = current.request ? "ポリシー JSON" : `${dataset}検索の JSON`;
  if (current.request) byId("given").querySelector("code").textContent = JSON.stringify(current.request);
  const lines = Object.entries(current.example).map(([key, value]) => `  "${key}": ${JSON.stringify(value)}`);
  original = "{\n" + lines.join(",\n") + "\n}";
  params.value = original;
  params.rows = lines.length + 2;
  run();
}

const defaultsList = byId("defaults-list").querySelector("div");
for (const topic of query) {
  for (const [key] of topic.fields) {
    if (defaultKeys.has(key)) defaultsList.append(link(key, topic.id + "/" + key));
  }
}

find.addEventListener("input", event => {
  if (!event.isComposing) searchSettings();
});
find.addEventListener("compositionend", searchSettings);
byId("clear").addEventListener("click", () => {
  find.value = "";
  searchSettings();
  find.focus();
});
picker.addEventListener("change", () => { location.hash = picker.value; });
byId("jump").addEventListener("click", () => {
  byId("option-title").scrollIntoView();
  byId("option-title").focus({ preventScroll: true });
});
window.addEventListener("hashchange", () => showTopic(true));
byId("matches").addEventListener("click", event => {
  if (event.target.closest("a")?.hash === location.hash) showTopic(true);
});
params.addEventListener("input", () => {
  revision++;
  clearResult("編集した内容を実行してください。");
});
byId("reset-example").addEventListener("click", setupExample);
byId("run").addEventListener("click", run);
if (navigator.clipboard) {
  copy.hidden = false;
  copy.addEventListener("click", async () => {
    const example = current;
    try {
      await navigator.clipboard.writeText(params.hidden ? original : params.value);
      if (example !== current) return;
      copy.textContent = "コピー済み";
    } catch (error) {
      console.error(error);
      copy.textContent = "コピー失敗";
    }
    clearTimeout(copyTimer);
    copyTimer = setTimeout(() => { copy.textContent = "コピー"; }, 2200);
  });
}
byId("reference").hidden = false;
showTopic();
byId("fallback").hidden = true;
document.querySelector("search").hidden = false;
