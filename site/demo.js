const query = document.querySelector("#query");
const controls = document.querySelector("#search-controls");
const samples = document.querySelector("#samples");
const datasets = document.querySelectorAll("#datasets input");
const examples = document.querySelector("#examples");
const hint = document.querySelector("#hint");
const filter = document.querySelector("#filter");
const sort = document.querySelector("#sort");
const typo = document.querySelector("#typo");
const status = document.querySelector("#result-status");
const results = document.querySelector("#hits");
const request = document.querySelector("#request");
const pages = document.querySelector("#pages");
const prev = document.querySelector("#prev");
const next = document.querySelector("#next");
const count = document.querySelector("#silt-flow .count");
const term = document.querySelector("#silt-flow .term");
const rows = document.querySelector("#silt-flow .matches");
const price = new Intl.NumberFormat("ja-JP", { style: "currency", currency: "JPY" });

const catalogs = {
  catalog: {
    name: "商品",
    source: "catalog.jsonl",
    placeholder: "商品名・ブランド名・説明文",
    fields: ["title", "brand_name", "description", "price_yen"],
    filterLabel: "価格の上限",
    filters: [["3,000円", 3000], ["5,000円", 5000], ["50,000円", 50000]],
    where: value => ({ price_yen: { lte: Number(value) } }),
    sorts: [["価格の安い順", "price_yen:asc"], ["価格の高い順", "price_yen:desc"]],
    examples: [
      ["まぐかっぷ", "ひらがなで入力しても、カタカナの「マグカップ」が見つかります。"],
      ["カップ", "「マグカップ」も「コーヒーカップ」も、語の一部で探せます。"],
      ["ハリオ", "商品名に含まれないブランド名でも検索できます。"],
      ["キャンプ", "説明文の「キャンプ」に一致した商品が見つかります。"],
      ["mabcook", "タイプミスの許容を切り替えて、MacBook が見つかるか試せます。"],
      ["ワイヤレス", "価格の安い順に並べて、イヤホンとヘッドホンを比べてみましょう。"],
      ["WH-1000XM5", "タイプミスの許容をオフにすると、似た型番の WF-1000XM5 が外れます。"],
      ["ＭＡＣＢＯＯＫ", "全角の大文字で入力しても、半角の MacBook と一致します。"],
    ],
    render({ fields, highlights }) {
      const matchInDescription = !highlights.title.includes("<em>") && highlights.description.includes("<em>");
      const detail = matchInDescription ? highlights.description : highlights.brand_name;
      return resultItem(highlights.title, detail, price.format(fields.price_yen));
    },
  },
  places: {
    name: "地名",
    source: "sample_jp_places.tsv",
    placeholder: "地名・別名・都道府県",
    fields: ["name_ja", "name", "alternatenames", "prefecture", "elevation_m"],
    filterLabel: "種別",
    filters: ["都市・集落", "施設・駅・寺社", "山・島・地形", "河川・湖沼"].map(name => [name, name]),
    where: value => ({ category: [value] }),
    sorts: [["標高の高い順", "elevation_m:desc"], ["標高の低い順", "elevation_m:asc"]],
    examples: [
      ["空港", "「空港」と英語の airport を同義語として登録しています。"],
      ["ふじさん", "「ふじさん」を同義語に登録して、「富士山」も検索できるようにしています。"],
      ["駅", "日本語の駅名と英語の Station の両方に一致します。"],
      ["新宿", "種別を「施設・駅・寺社」にすると、新宿駅に絞り込めます。"],
      ["Mount", "英語名に Mount を含む山を、標高の高い順に並べてみましょう。"],
      ["温泉", "別名に「箱根温泉」があるので、「箱根」も見つかります。"],
      ["NRT", "空港コードの NRT を別名に持つ成田国際空港を探せます。"],
      ["shibyua", "Shibuya の文字を入れ替えた例です。タイプミスの許容を切り替えてみましょう。"],
    ],
    render({ fields, highlights }, q) {
      const aliases = highlights.alternatenames.split(",").filter(text => text.includes("<em>"));
      const alias = aliases.find(text => text.includes(`<em>${q}</em>`)) ?? aliases[0];
      const name = highlights.name.includes("<em>") ? highlights.name : alias ?? highlights.name;
      const altitude = fields.elevation_m.toLocaleString("ja-JP");
      return resultItem(highlights.name_ja, `${highlights.prefecture} · ${name}`, `標高 ${altitude} m`);
    },
  },
};
let current;
let lastQuery;

const copy = document.querySelector("#copy");
if (navigator.clipboard) {
  copy.hidden = false;
  let reset;
  copy.addEventListener("click", async () => {
    try {
      const commands = document.querySelector(".commands code").textContent;
      await navigator.clipboard.writeText(commands.replace(/^#.*\n/gm, ""));
      copy.textContent = "コピー済み";
    } catch (error) {
      console.error(error);
      copy.textContent = "コピー失敗";
    }
    clearTimeout(reset);
    reset = setTimeout(() => { copy.textContent = "コピー"; }, 2500);
  });
}

// 索引の文字列を HTML として解釈せず、Silt の強調箇所だけをマークする。
function highlighted(text) {
  const fragment = document.createDocumentFragment();
  text.split(/<em>(.*?)<\/em>/g).forEach((part, i) => {
    if (i % 2 === 0) {
      fragment.append(part);
    } else {
      const mark = document.createElement("mark");
      mark.textContent = part;
      fragment.append(mark);
    }
  });
  return fragment;
}

function resultItem(title, description, value) {
  const item = document.createElement("li");
  const name = document.createElement("span");
  const detail = document.createElement("small");
  detail.append(highlighted(description));
  name.append(highlighted(title), detail);
  const amount = document.createElement("span");
  amount.className = "value";
  amount.textContent = value;
  item.append(name, amount);
  return item;
}

function showMatches(q, hits, message) {
  const pageSize = 4;
  let offset = 0;
  function showPage(start) {
    if (start < 0 || (start > 0 && start >= hits.length)) return;
    offset = start;
    const visible = hits.slice(start, start + pageSize);
    results.replaceChildren(...visible.map(hit => current.render(hit, q)));
    pages.hidden = hits.length <= pageSize;
    prev.setAttribute("aria-disabled", String(start === 0));
    next.setAttribute("aria-disabled", String(start + pageSize >= hits.length));
    status.textContent = pages.hidden ? message : `全${hits.length}件中 ${start + 1}〜${start + visible.length}件`;
  }
  prev.onclick = () => showPage(offset - pageSize);
  next.onclick = () => showPage(offset + pageSize);
  showPage(0);
  hint.textContent = "検索例を選ぶか、検索語を自由に入力してください。";
  for (const button of examples.children) {
    if (button.textContent === q) {
      button.setAttribute("aria-current", "true");
      hint.textContent = button.dataset.hint;
    } else {
      button.removeAttribute("aria-current");
    }
  }
  updateDiagram(q, hits);
}

function updateDiagram(q, hits) {
  count.textContent = `検索結果 · ${hits.length} 件`;
  term.textContent = q ? `「${q}」` : "検索語なし";
  // 図でも結果を 1 件ずつ数えられるように、10 行ごとに列を分ける。
  const width = 120 / Math.max(1, Math.ceil(hits.length / 10));
  const spacing = 56 / Math.min(10, Math.max(3, hits.length));
  rows.setAttribute("d", hits.map((hit, i) => {
    const x = 16 + Math.floor(i / 10) * width;
    const y = 60 + (i % 10 + 0.5) * spacing;
    const length = (hit.fields.title ?? hit.fields.name_ja).length;
    return `M${x} ${y}h${width * Math.min(.65, .26 + length * .02)}M${x + width * .72} ${y}h${width * .18}`;
  }).join(" "));
}

function search() {
  lastQuery = query.value;
  const q = lastQuery.trim();
  const params = {
    q,
    limit: current.index.docCount,
    attributes_to_retrieve: current.fields,
    highlight: true,
    typo_tolerance: typo.checked,
    filter: filter.value ? current.where(filter.value) : undefined,
    sort: sort.value ? [sort.value] : undefined,
  };
  request.querySelector("code").textContent = JSON.stringify(params, null, 2);
  try {
    const response = current.index.searchJson(JSON.stringify(params));
    const { hits } = JSON.parse(response);
    const empty = filter.value ? "絞り込みを解除してみてください。" : "検索語を変えてみてください。";
    showMatches(q, hits, hits.length ? `${hits.length} 件の${current.name}` : `0 件です。${empty}`);
  } catch (error) {
    console.error(error);
    showMatches(q, [], "検索できませんでした。別の言葉を試してください。");
  }
}

function resetSearch(q) {
  filter.value = sort.value = "";
  typo.checked = true;
  query.value = q;
  search();
}

function selectDataset(input) {
  current = catalogs[input.value];
  query.placeholder = current.placeholder;
  document.querySelector("label[for=query]").textContent = `${current.placeholder}を検索`;
  document.querySelector("#filter-label").textContent = current.filterLabel;
  filter.replaceChildren(new Option("指定なし", ""), ...current.filters.map(([label, value]) => new Option(label, value)));
  sort.replaceChildren(new Option("関連度順", ""), ...current.sorts.map(([label, value]) => new Option(label, value)));
  examples.replaceChildren(...current.examples.map(([q, description]) => {
    const button = document.createElement("button");
    button.textContent = q;
    button.dataset.hint = description;
    button.addEventListener("click", () => {
      query.value = q;
      search();
    });
    return button;
  }));
  document.querySelector("#silt-flow .source").textContent = input.labels[0].textContent;
  document.querySelector("#silt-flow .filename").textContent = current.source;
  document.querySelector("#silt-flow .index").textContent = `${input.value}.silt`;
  resetSearch(current.examples[0][0]);
}

try {
  status.textContent = "検索デモの読み込み中…";
  const { default: init, SiltIndex } = await import("./silt_wasm.js");
  await init();
  // 一方の索引を取得できなくても、もう一方のデモは利用できるようにする。
  await Promise.all(Array.from(datasets, async input => {
    try {
      const response = await fetch(`./${input.value}.silt`);
      if (!response.ok) throw new Error(`${input.value}.silt: HTTP ${response.status}`);
      const index = SiltIndex.fromBytes(new Uint8Array(await response.arrayBuffer()));
      catalogs[input.value].index = index;
      input.labels[0].append(` ${index.docCount}件`);
      input.addEventListener("change", () => selectDataset(input));
    } catch (error) {
      console.error(error);
      input.disabled = true;
      input.labels[0].append("（読込失敗）");
    }
  }));
  const first = document.querySelector("#datasets input:enabled");
  if (!first) throw new Error("利用できる索引がありません。");
  first.checked = true;
  selectDataset(first);
  samples.hidden = controls.hidden = results.hidden = request.hidden = false;
  document.querySelector("#flow > a").hidden = false;
  for (const element of [filter, sort, typo]) element.addEventListener("change", search);
  document.querySelector("#reset").addEventListener("click", () => resetSearch(""));
  // IME 確定時に compositionend と input が続いても同じ件数を二度通知しない。
  function update(event) {
    if (!event.isComposing && lastQuery !== query.value) search();
  }
  query.addEventListener("input", update);
  query.addEventListener("compositionend", update);
} catch (error) {
  console.error(error);
  samples.hidden = controls.hidden = results.hidden = true;
  status.textContent = "検索デモを読み込めませんでした。ページを再読み込みしてください。";
}
