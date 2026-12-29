const query = document.querySelector("#query");
const examples = document.querySelector("fieldset");
const status = document.querySelector('[role="status"]');
const results = document.querySelector("#hits");
const count = document.querySelector("#silt-flow .count");
const term = document.querySelector("#silt-flow .term");
const rows = document.querySelectorAll("#silt-flow .matches path");
const price = new Intl.NumberFormat("ja-JP", { style: "currency", currency: "JPY" });

const copy = document.querySelector("#copy");
if (navigator.clipboard) {
  copy.hidden = false;
  copy.addEventListener("click", async () => {
    try {
      const commands = document.querySelector("pre code").textContent;
      await navigator.clipboard.writeText(commands.replace(/^#.*\n/gm, ""));
      copy.textContent = "コピー済み";
    } catch (error) {
      console.error(error);
      copy.textContent = "コピー失敗";
    }
    setTimeout(() => { copy.textContent = "コピー"; }, 2500);
  });
}

function showMatches(q, hits) {
  count.textContent = q ? `検索結果 · ${hits.length} 件` : "検索結果";
  term.textContent = q ? `「${q}」` : "検索語の入力待ち";
  rows.forEach((row, i) => { row.style.display = i < hits.length ? "" : "none"; });
}

function search(index) {
  results.replaceChildren();
  results.scrollTop = 0;
  const q = query.value.trim();
  if (!q) {
    showMatches("", []);
    status.textContent = "商品名を入力するか、検索例を選んでください。";
    return;
  }
  try {
    const response = index.searchJson(JSON.stringify({
      q,
      limit: 12,
      attributes_to_retrieve: ["title", "price_yen"],
    }));
    const { hits } = JSON.parse(response);
    showMatches(q, hits);
    status.textContent = hits.length ? `${hits.length} 件の商品` : "該当する商品がありません。";
    for (const { fields } of hits) {
      const item = document.createElement("li");
      const amount = document.createElement("span");
      amount.textContent = price.format(fields.price_yen);
      item.append(fields.title, amount);
      results.append(item);
    }
  } catch (error) {
    console.error(error);
    showMatches("", []);
    status.textContent = "検索できませんでした。別の言葉を試してください。";
  }
}

try {
  status.textContent = "検索デモの読み込み中…";
  const { default: init, SiltIndex } = await import("./silt_wasm.js");
  const [, response] = await Promise.all([init(), fetch("./catalog.silt")]);
  if (!response.ok) throw new Error(`catalog.silt: HTTP ${response.status}`);
  const index = SiltIndex.fromBytes(new Uint8Array(await response.arrayBuffer()));
  query.disabled = examples.disabled = false;
  query.addEventListener("input", () => search(index));
  for (const button of examples.querySelectorAll("button")) {
    button.addEventListener("click", () => {
      query.value = button.textContent;
      search(index);
    });
  }
  search(index);
} catch (error) {
  console.error(error);
  status.textContent = "検索デモを読み込めませんでした。ページを再読み込みしてください。";
}
