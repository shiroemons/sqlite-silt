import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const repoRoot = path.resolve(__dirname, "..", "..");
export const dataDir = path.join(__dirname, "data");
export const dbPath = path.join(dataDir, "app.sqlite");
export const siltPath = path.join(dataDir, "catalog.silt");
export const metaJsonPath = path.join(dataDir, "meta.json");
export const wasmPath = path.join(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");

/** Category labels matching `crates/silt-engine/src/synth.rs`. */
export const CATEGORIES = {
  10: "キッチン・食器",
  20: "オーディオ・家電",
  30: "PC・周辺機器",
  40: "ファッション・革小物",
  50: "アウトドア・キャンプ",
};

/** Brand labels matching `crates/silt-engine/src/synth.rs`. */
export const BRANDS = {
  1: "ハリオ HARIO",
  2: "ソニー Sony",
  3: "アップル Apple",
  4: "土屋鞄",
  5: "バーミキュラ Vermicular",
  6: "木曽工芸",
  7: "スノーピーク Snow Peak",
  8: "パナソニック Panasonic",
  9: "無印良品 MUJI",
  10: "ニトリ NITORI",
  11: "バルミューダ BALMUDA",
  12: "アンカー Anker",
  13: "キヤノン Canon",
  14: "アシックス ASICS",
  15: "モンベル mont-bell",
  16: "象印 ZOJIRUSHI",
  17: "タイガー TIGER",
  18: "ロジクール Logicool",
  19: "コールマン Coleman",
  20: "ポーター PORTER",
};

function findSiltCli() {
  for (const profile of ["release", "debug"]) {
    const bin = path.join(repoRoot, "target", profile, "silt");
    if (fs.existsSync(bin)) return bin;
  }
  return null;
}

/**
 * Generates `examples/wasm/data/{app.sqlite, catalog.silt, meta.json}` for the given preset
 * (default: `"10k"` = 10,000 synthetic Japanese + English products) via `silt sample`.
 *
 * Skips regeneration if existing files already match `preset` unless `force` is `true`.
 *
 * @param {string} [preset="10k"]
 * @param {{ force?: boolean }} [options]
 */
export function prepareFixtures(preset = "10k", options = {}) {
  if (!options.force && fs.existsSync(metaJsonPath) && fs.existsSync(siltPath) && fs.existsSync(dbPath)) {
    try {
      const existing = JSON.parse(fs.readFileSync(metaJsonPath, "utf8"));
      if (existing.preset === preset) {
        return existing;
      }
    } catch {
      // Fall through and regenerate if meta.json is corrupt.
    }
  }

  const siltBin = findSiltCli();
  if (!siltBin) {
    throw new Error(
      "Compiled `silt` CLI not found in target/{release,debug}/silt. " +
        "Run `cargo build --release -p silt-cli` first.",
    );
  }
  if (!fs.existsSync(wasmPath)) {
    throw new Error(`Built Wasm bundle not found at ${wasmPath}. Run \`just build-wasm\` first.`);
  }

  fs.mkdirSync(dataDir, { recursive: true });
  const raw = execFileSync(
    siltBin,
    ["sample", "--preset", preset, "--sqlite", dbPath, "--out", siltPath],
    { encoding: "utf8" },
  );
  const stats = JSON.parse(raw);

  const meta = {
    preset,
    doc_count: stats.doc_count,
    term_count: stats.term_count,
    silt_bytes: stats.silt_bytes,
    sqlite_bytes: stats.sqlite_bytes,
    build_ms: stats.elapsed_ms,
    categories: CATEGORIES,
    brands: BRANDS,
  };
  fs.writeFileSync(metaJsonPath, JSON.stringify(meta, null, 2));
  return meta;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const preset = process.argv[2] ?? process.env.PRESET ?? "10k";
  const result = prepareFixtures(preset, { force: true });
  console.log(`Prepared Wasm example fixtures (preset=${result.preset}):`);
  console.log(`  Docs / Terms: ${result.doc_count.toLocaleString("en-US")} docs / ${result.term_count.toLocaleString("en-US")} terms`);
  console.log(`  SQLite DB   : ${dbPath} (${(result.sqlite_bytes / (1024 * 1024)).toFixed(2)} MB)`);
  console.log(`  Silt Index  : ${siltPath} (${(result.silt_bytes / (1024 * 1024)).toFixed(2)} MB)`);
  console.log(`  Build Time  : ${result.build_ms} ms`);
}
