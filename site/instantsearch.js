const byId = id => document.getElementById(id);
const buttons = document.querySelectorAll("[data-code]");
function chooseCode(button) {
  for (const other of buttons) {
    other.setAttribute("aria-pressed", String(other === button));
    byId(other.dataset.code).hidden = other !== button;
  }
  byId("usage").hidden = button.dataset.code !== "js";
}
for (const button of buttons) button.addEventListener("click", () => chooseCode(button));
chooseCode(buttons[0]);
document.querySelector(".choices").hidden = false;

if (navigator.clipboard) {
  for (const pre of document.querySelectorAll(".snippet pre")) {
    const copy = document.createElement("button");
    copy.textContent = "コピー";
    copy.setAttribute("aria-live", "polite");
    let timer;
    copy.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(pre.querySelector("code").textContent);
        copy.textContent = "コピー済み";
      } catch (error) {
        console.error(error);
        copy.textContent = "コピー失敗";
      }
      clearTimeout(timer);
      timer = setTimeout(() => { copy.textContent = "コピー"; }, 2000);
    });
    pre.prepend(copy);
  }
}

function inspect(request, query, result) {
  byId("before").textContent = JSON.stringify(request, null, 2);
  byId("after").textContent = JSON.stringify(query, null, 2);
  const filters = Object.keys(query.filter ?? {});
  let input = "最初のページ";
  let translated = `limit = ${query.limit}`;
  if (query.offset) {
    input = `${result.page + 1} ページ目`;
    translated = `offset = ${query.offset}`;
  } else if (filters.length) {
    input = filters.map(key => key.startsWith("area.") ? "地域" : names[key]).join("・");
    translated = "filter";
  } else if (query.sort?.length) {
    input = "並べ替え";
    translated = "sort";
  } else if (query.q) {
    input = `「${query.q}」`;
    translated = "q";
  }
  byId("diagram-input").textContent = input;
  byId("diagram-query").textContent = translated;
  byId("diagram-result").textContent = `${result.nbHits} 件が一致`;
}

const names = { "area.lvl0": "地域", category: "種別", elevation_m: "標高" };

function makeWidgets(widgets) {
  return [
    widgets.configure({ hitsPerPage: 5, attributesToHighlight: ["name_ja", "name"] }),
    widgets.searchBox({
      container: "#box",
      placeholder: "地名を検索　例：東京、くうこう",
      ignoreCompositionEvents: true,
      showLoadingIndicator: false,
    }),
    widgets.hierarchicalMenu({
      container: "#area",
      attributes: ["area.lvl0", "area.lvl1"],
      sortBy: ["isRefined:desc", "count:desc", "name:asc"],
      separator: " > ",
      limit: 4,
      showMore: true,
      showMoreLimit: 16,
      templates: { showMoreText: ({ isShowingMore }) => isShowingMore ? "閉じる" : "もっと見る" },
    }),
    widgets.refinementList({ container: "#category", attribute: "category" }),
    widgets.rangeInput({
      container: "#altitude",
      attribute: "elevation_m",
      templates: { separatorText: "〜", submitText: "適用" },
    }),
    widgets.currentRefinements({
      container: "#selected",
      transformItems: items => items.map(item => ({ ...item, label: names[item.attribute] ?? item.label })),
    }),
    widgets.stats({
      container: "#count",
      templates: {
        text({ nbHits, page, hitsPerPage }, { html }) {
          const start = page * hitsPerPage;
          const range = nbHits > hitsPerPage ? `（${start + 1}〜${Math.min(start + hitsPerPage, nbHits)}件）` : "";
          return html`<strong>${nbHits} 件</strong>${range}`;
        },
      },
    }),
    widgets.sortBy({
      container: "#order",
      items: [
        { label: "関連度順", value: "places" },
        { label: "標高の高い順", value: "places:elevation_m:desc" },
        { label: "標高の低い順", value: "places:elevation_m:asc" },
      ],
    }),
    widgets.hits({
      container: "#locations",
      templates: {
        item(hit, { html, components }) {
          return html`
            <div class="place">
              <strong>${components.Highlight({ attribute: "name_ja", hit })}</strong>
              <small lang="en">${components.Highlight({ attribute: "name", hit })}</small>
            </div>
            <div class="kind">${hit.prefecture}<small>${hit.category}</small></div>
            <span class="elevation">標高 ${hit.elevation_m.toLocaleString("ja-JP")} m</span>`;
        },
        empty: () => "一致する地名がありません。検索語を変えるか、条件をリセットしてください。",
      },
    }),
    widgets.pagination({
      container: "#pager",
      padding: 1,
      showFirst: false,
      showLast: false,
      scrollTo: false,
      templates: { previous: "前へ", next: "次へ" },
    }),
  ];
}

function failed(error) {
  console.error(error);
  byId("loading").textContent = "検索デモを実行できませんでした。再読み込みしてお試しください。導入例と設定一覧は引き続きご覧いただけます。";
  byId("loading").hidden = false;
  byId("lab").hidden = true;
}

async function start() {
  byId("loading").textContent = "地名の索引を読み込み中…";
  const [{ default: init, SiltIndex }, { createPlacesClient, examples }, response] = await Promise.all([
    import("./silt_wasm.js"),
    import("./places-client.mjs"),
    fetch("./places.silt"),
  ]);
  if (!response.ok) throw new Error(`places.silt: HTTP ${response.status}`);
  await init();
  const index = SiltIndex.fromBytes(new Uint8Array(await response.arrayBuffer()));
  const search = window.instantsearch({
    indexName: "places",
    searchClient: createPlacesClient(index, inspect),
    insights: false,
    future: { preserveSharedStateOnUnmount: true },
  });
  search.addWidgets(makeWidgets(window.instantsearch.widgets));
  search.on("error", failed);
  search.on("render", () => {
    const state = search.getUiState().places;
    const filtered = state && (state.hierarchicalMenu || state.refinementList || state.range);
    byId("active").textContent = filtered ? "適用中" : "";
    const fields = {
      "#box input": "地名を検索",
      "#order select": "並び順",
      "#altitude .ais-RangeInput-input--min": "標高の下限（m）",
      "#altitude .ais-RangeInput-input--max": "標高の上限（m）",
    };
    for (const [selector, label] of Object.entries(fields)) {
      document.querySelector(selector)?.setAttribute("aria-label", label);
    }
    const submit = document.querySelector("#box button[type=submit]");
    const reset = document.querySelector("#box button[type=reset]");
    if (submit) submit.title = "検索";
    if (reset) reset.title = "検索語を消去";
    for (const link of document.querySelectorAll("#pager .ais-Pagination-link")) {
      const text = link.textContent;
      link.setAttribute("aria-label", /^\d+$/.test(text) ? text + "ページ" : text);
    }
    for (const button of document.querySelectorAll("#selected button")) {
      const value = button.parentElement.querySelector(".ais-CurrentRefinements-categoryLabel");
      if (value) button.setAttribute("aria-label", value.textContent + " の絞り込みを解除");
    }
  });
  for (const button of document.querySelectorAll("[data-example]")) {
    button.addEventListener("click", () => {
      search.setUiState({ places: examples[button.dataset.example] });
    });
  }
  const compact = matchMedia("(max-width: 760px)");
  byId("filters").open = !compact.matches;
  compact.addEventListener("change", () => { byId("filters").open = !compact.matches; });
  search.start();
  byId("loading").hidden = true;
  byId("lab").hidden = false;
}

start().catch(failed);
