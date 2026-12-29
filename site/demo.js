const query = document.querySelector("#query");
const controls = document.querySelector("#search-controls");
const buttons = controls.querySelectorAll("button");
const status = document.querySelector("#result-status");
const results = document.querySelector("#hits");
const count = document.querySelector("#silt-flow .count");
const term = document.querySelector("#silt-flow .term");
const rows = document.querySelector("#silt-flow .matches");
const price = new Intl.NumberFormat("ja-JP", { style: "currency", currency: "JPY" });

const copy = document.querySelector("#copy");
if (navigator.clipboard) {
  copy.hidden = false;
  let reset;
  copy.addEventListener("click", async () => {
    try {
      const commands = document.querySelector("pre code").textContent;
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

function product({ fields, highlights }) {
  const item = document.createElement("li");
  const name = document.createElement("span");
  name.append(highlighted(highlights.title));
  if (!highlights.title.includes("<em>")) {
    const match = [highlights.brand_name, highlights.description].find(text => text.includes("<em>"));
    if (match) {
      const detail = document.createElement("small");
      detail.append(highlighted(match));
      name.append(detail);
    }
  }
  const amount = document.createElement("span");
  amount.className = "price";
  amount.textContent = price.format(fields.price_yen);
  item.append(name, amount);
  return item;
}

function showMatches(q, hits, message) {
  results.replaceChildren(...hits.map(product));
  results.scrollTop = 0;
  for (const button of buttons) {
    if (button.textContent === q) {
      button.setAttribute("aria-current", "true");
      if (hits.length) message += ` · ${button.dataset.match}`;
    } else {
      button.removeAttribute("aria-current");
    }
  }
  status.textContent = message;
  count.textContent = q ? `検索結果 · ${hits.length} 件` : "検索結果";
  term.textContent = q ? `「${q}」` : "検索語の入力待ち";
  // 図の一覧部分に収まるよう、4 件以上では行間を詰めて商品ごとに 1 行描く。
  const spacing = 56 / Math.max(3, hits.length);
  rows.setAttribute("d", hits.map((hit, i) => {
    const y = 60 + (i + 0.5) * spacing;
    return `M16 ${y}h${Math.min(80, hit.fields.title.length * 4)}M106 ${y}h24`;
  }).join(" "));
}

function search(index) {
  const q = query.value.trim();
  if (!q) {
    showMatches("", [], "検索語を入力するか、検索例を選んでください。");
    return;
  }
  try {
    const response = index.searchJson(JSON.stringify({
      q,
      limit: 12,
      attributes_to_retrieve: ["title", "brand_name", "description", "price_yen"],
      highlight: true,
    }));
    const { hits } = JSON.parse(response);
    showMatches(q, hits, hits.length ? `${hits.length} 件の商品` : "該当する商品がありません。");
  } catch (error) {
    console.error(error);
    showMatches("", [], "検索できませんでした。別の言葉を試してください。");
  }
}

try {
  controls.hidden = results.hidden = false;
  controls.inert = true;
  status.textContent = "検索デモの読み込み中…";
  const { default: init, SiltIndex } = await import("./silt_wasm.js");
  const [, response] = await Promise.all([init(), fetch("./catalog.silt")]);
  if (!response.ok) throw new Error(`catalog.silt: HTTP ${response.status}`);
  const index = SiltIndex.fromBytes(new Uint8Array(await response.arrayBuffer()));
  controls.inert = false;
  document.querySelector("#flow a").hidden = false;
  // IME 確定時に compositionend と input が続いても同じ件数を二度通知しない。
  let lastQuery;
  function update(event) {
    if (event?.isComposing || lastQuery === query.value) return;
    lastQuery = query.value;
    search(index);
  }
  query.addEventListener("input", update);
  query.addEventListener("compositionend", update);
  for (const button of buttons) {
    button.addEventListener("click", () => {
      query.value = button.textContent;
      update();
    });
  }
  update();
} catch (error) {
  console.error(error);
  controls.hidden = results.hidden = true;
  status.textContent = "検索デモを読み込めませんでした。ページを再読み込みしてください。";
}
