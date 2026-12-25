/**
 * Prepares public open-data snapshots for Silt (.tsv / .csv -> .silt).
 *
 * Datasets:
 * - `sample` (default): Bundled 40-place CC BY 4.0 GeoNames Japan excerpt (instant offline start).
 * - `geonames-jp`: Downloads the live ~104,000-row GeoNames Japan TSV (`JP.zip`, CC BY 4.0)
 *                  from https://download.geonames.org/export/dump/JP.zip and compiles `places_jp.silt`.
 * - `japan-post`:  Downloads the live ~124,000-row Japan Post UTF-8 Postal Code CSV (`utf_ken_all.zip`)
 *                  from https://www.post.japanpost.jp/service/search/zipcode/download/utf/zip/utf_ken_all.zip and compiles `japan_post.silt`.
 *
 * Usage:
 *   node examples/open-data/prepare.mjs                     # sample (offline instant)
 *   node examples/open-data/prepare.mjs --dataset geonames-jp
 *   node examples/open-data/prepare.mjs --dataset japan-post
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const repoRoot = path.resolve(__dirname, "..", "..");
export const workDir = path.join(repoRoot, "target", "open-data");

const GEONAMES_JP_URL = "https://download.geonames.org/export/dump/JP.zip";
const JAPAN_POST_URL = "https://www.post.japanpost.jp/service/search/zipcode/download/utf/zip/utf_ken_all.zip";

/** What the elevation model of GeoNames has for places without data, most of them on or near the sea. */
const NO_ELEVATION = "-9999";

/** GeoNames Japan admin1 code -> Japanese prefecture name */
const JP_ADMIN1_PREFECTURES = {
  "01": "愛知県",
  "02": "秋田県",
  "03": "青森県",
  "04": "千葉県",
  "05": "愛媛県",
  "06": "福井県",
  "07": "福岡県",
  "08": "福島県",
  "09": "岐阜県",
  "10": "群馬県",
  "11": "広島県",
  "12": "北海道",
  "13": "兵庫県",
  "14": "茨城県",
  "15": "石川県",
  "16": "岩手県",
  "17": "香川県",
  "18": "鹿児島県",
  "19": "神奈川県",
  "20": "高知県",
  "21": "熊本県",
  "22": "京都府",
  "23": "三重県",
  "24": "宮城県",
  "25": "宮崎県",
  "26": "長野県",
  "27": "長崎県",
  "28": "奈良県",
  "29": "新潟県",
  "30": "大分県",
  "31": "岡山県",
  "32": "大阪府",
  "33": "佐賀県",
  "34": "埼玉県",
  "35": "滋賀県",
  "36": "島根県",
  "37": "静岡県",
  "38": "栃木県",
  "39": "徳島県",
  "40": "東京都",
  "41": "鳥取県",
  "42": "富山県",
  "43": "和歌山県",
  "44": "山形県",
  "45": "山口県",
  "46": "山梨県",
  "47": "沖縄県",
};

const JP_PREFECTURE_REGIONS = {
  北海道: "北海道",
  青森県: "東北",
  岩手県: "東北",
  宮城県: "東北",
  秋田県: "東北",
  山形県: "東北",
  福島県: "東北",
  茨城県: "関東",
  栃木県: "関東",
  群馬県: "関東",
  埼玉県: "関東",
  千葉県: "関東",
  東京都: "関東",
  神奈川県: "関東",
  新潟県: "中部",
  富山県: "中部",
  石川県: "中部",
  福井県: "中部",
  山梨県: "中部",
  長野県: "中部",
  岐阜県: "中部",
  静岡県: "中部",
  愛知県: "中部",
  三重県: "近畿",
  滋賀県: "近畿",
  京都府: "近畿",
  大阪府: "近畿",
  兵庫県: "近畿",
  奈良県: "近畿",
  和歌山県: "近畿",
  鳥取県: "中国",
  島根県: "中国",
  岡山県: "中国",
  広島県: "中国",
  山口県: "中国",
  徳島県: "四国",
  香川県: "四国",
  愛媛県: "四国",
  高知県: "四国",
  福岡県: "九州・沖縄",
  佐賀県: "九州・沖縄",
  長崎県: "九州・沖縄",
  熊本県: "九州・沖縄",
  大分県: "九州・沖縄",
  宮崎県: "九州・沖縄",
  鹿児島県: "九州・沖縄",
  沖縄県: "九州・沖縄",
};

const FEATURE_CLASS_LABELS = {
  P: "都市・集落",
  T: "山・島・地形",
  S: "施設・駅・寺社",
  H: "河川・湖沼",
  A: "行政区画",
  L: "公園・地域",
  R: "道路・鉄道",
  V: "森林・自然",
  U: "海底地形",
};

export function findSiltCli() {
  for (const profile of ["release", "debug"]) {
    const bin = path.join(repoRoot, "target", profile, "silt");
    if (fs.existsSync(bin)) {
      return bin;
    }
  }
  throw new Error("Could not find `silt` CLI binary. Run `cargo build --release -p silt-cli` first.");
}

async function downloadFile(url, destPath) {
  console.log(`Downloading ${url} ...`);
  const res = await fetch(url);
  if (!res.ok) {
    throw new Error(`Download failed (${res.status} ${res.statusText}): ${url}`);
  }
  const buf = Buffer.from(await res.arrayBuffer());
  fs.mkdirSync(path.dirname(destPath), { recursive: true });
  fs.writeFileSync(destPath, buf);
  console.log(`Saved ${(buf.length / (1024 * 1024)).toFixed(2)} MB -> ${destPath}`);
}

/**
 * Builds JIS X 0208 Level-1 (modern Japanese Joyo/Jinmei kanji) and Level-2 sets using Node's
 * built-in `euc-jp` decoder (zero dependencies). Used to distinguish Japanese place names from
 * Simplified Chinese (non-JIS) and Traditional Chinese / Kyujitai (Level-2) entries in GeoNames
 * `alternatenames`.
 */
function buildJisKanjiSets() {
  const decoder = new TextDecoder("euc-jp", { fatal: true });
  const level1 = new Set();
  const level2 = new Set();
  for (let b1 = 0xb0; b1 <= 0xf4; b1 += 1) {
    for (let b2 = 0xa1; b2 <= 0xfe; b2 += 1) {
      try {
        const ch = decoder.decode(new Uint8Array([b1, b2]));
        if (ch.length === 1) {
          if (b1 <= 0xcf) level1.add(ch);
          else level2.add(ch);
        }
      } catch {
        // unassigned EUC-JP code point
      }
    }
  }
  return { level1, level2 };
}

const { level1: JIS_KANJI_L1, level2: JIS_KANJI_L2 } = buildJisKanjiSets();

/** Explicit Chinese-only geographic terms that should not be chosen as Japanese display names. */
const CHINESE_ONLY_GEO_RE =
  /機場|机场|車站|车站|站$|國際|国际|地鐵|地铁|火車|火车|飛機場|飞机场|鐵路|铁路|高鐵|高铁/;

/** Non-Japanese/non-Latin scripts (Hangul, Cyrillic, Arabic, Hebrew, Thai, Devanagari, Greek). */
const NON_JA_EN_SCRIPT_RE =
  /[\u0370-\u03ff\u0400-\u052f\u0590-\u06ff\u0900-\u097f\u0e00-\u0e7f\uac00-\ud7af]/;

/** Preferred canonical Japanese suffixes per GeoNames `feature_code`. */
const JP_FEATURE_SUFFIX_RE = {
  AIRP: /(?:空港|飛行場)$/,
  RSTN: /(?:駅|停留場|停車場)$/,
  ADM1: /[都道府県]$/,
  ADM2: /[市区町村郡]$/,
  MT: /[山岳峰嶺森]$/,
  SHRN: /(?:神社|神宮|大社|稲荷|天満宮|八幡宮)$/,
  TMPL: /[寺院堂]$/,
};

/**
 * Scores a GeoNames alternate name candidate for how likely it is to be the canonical Japanese
 * name. Returns `null` for non-Japanese scripts or non-CJK/kana strings.
 * @param {string} candidate
 * @param {string} featureCode
 * @returns {number | null}
 */
function scoreJapaneseCandidate(candidate, featureCode) {
  if (NON_JA_EN_SCRIPT_RE.test(candidate)) return null;

  let hasKanji = false;
  let hasKana = false;
  let nonJisKanji = 0;
  let l2Kanji = 0;

  for (const ch of candidate) {
    const cp = ch.codePointAt(0);
    if ((cp >= 0x3040 && cp <= 0x309f) || (cp >= 0x30a0 && cp <= 0x30ff) || cp === 0x30fc) {
      hasKana = true;
    } else if ((cp >= 0x4e00 && cp <= 0x9fff) || (cp >= 0x3400 && cp <= 0x4dbf)) {
      hasKanji = true;
      if (JIS_KANJI_L1.has(ch)) {
        // Modern Japanese JIS X 0208 Level 1 kanji
      } else if (JIS_KANJI_L2.has(ch)) {
        l2Kanji += 1;
      } else {
        nonJisKanji += 1;
      }
    }
  }

  if (!hasKanji && !hasKana) return null;

  let score = 0;
  if (hasKanji) score += 20;
  if (hasKana && hasKanji) score += 15; // Mixed kanji + kana is uniquely Japanese
  if (hasKana && !hasKanji) score += 5; // Pure kana (e.g. さいたま, つくば)

  score -= nonJisKanji * 100;
  score -= l2Kanji * 15;

  if (CHINESE_ONLY_GEO_RE.test(candidate)) {
    score -= 120;
  }

  const featureSuffix = JP_FEATURE_SUFFIX_RE[featureCode];
  if (featureSuffix && featureSuffix.test(candidate)) {
    score += 25;
  }
  if (/(?:空港|駅|温泉|神社|神宮|大社|[都道府県市区町村])$/.test(candidate)) {
    score += 6;
  }

  return score;
}

/**
 * Extracts the best Japanese display name from GeoNames comma-separated `alternatenames`.
 *
 * GeoNames sorts `alternatenames` by Unicode code point without language tags, so Simplified
 * Chinese entries (e.g. `八丈岛机场`, `东京`, `冲绳县`) often precede Japanese entries
 * (`八丈島空港`, `東京都`, `沖縄県`). This scorer prefers JIS X 0208 Level-1 kanji, kana, and
 * Japanese geographic suffixes while rejecting Chinese-only geographic terms.
 * @param {string} name
 * @param {string} altNames
 * @param {string} [featureCode]
 */
export function pickJapaneseName(name, altNames, featureCode = "") {
  if (!altNames) return name;
  const parts = altNames.split(",").map((s) => s.trim()).filter(Boolean);

  let best = null;
  let bestScore = Number.NEGATIVE_INFINITY;
  for (const candidate of parts) {
    const score = scoreJapaneseCandidate(candidate, featureCode);
    if (score !== null && score > bestScore) {
      bestScore = score;
      best = candidate;
    }
  }

  // If the only CJK candidates are explicit Chinese geographic terms (e.g. `佐賀機場`), fall back
  // to the GeoNames primary name instead of displaying a Chinese name.
  if (best && CHINESE_ONLY_GEO_RE.test(best)) {
    return name;
  }
  return best ?? name;
}

/**
 * Filters GeoNames `alternatenames` to keep Japanese and Latin/ASCII aliases while dropping
 * unrelated scripts (Cyrillic, Arabic, Thai, Hangul, etc.) and Chinese-only variants.
 * @param {string} altNames
 */
export function filterJaEnAlternateNames(altNames) {
  if (!altNames) return "";
  const parts = altNames.split(",").map((s) => s.trim()).filter(Boolean);
  const hasJisCjk = parts.some((s) => {
    if (NON_JA_EN_SCRIPT_RE.test(s) || CHINESE_ONLY_GEO_RE.test(s)) return false;
    let hasCjk = false;
    for (const ch of s) {
      const cp = ch.codePointAt(0);
      if ((cp >= 0x4e00 && cp <= 0x9fff) || (cp >= 0x3400 && cp <= 0x4dbf)) {
        hasCjk = true;
        if (!JIS_KANJI_L1.has(ch) && !JIS_KANJI_L2.has(ch)) return false;
      }
    }
    return hasCjk;
  });

  const kept = [];
  for (const part of parts) {
    if (NON_JA_EN_SCRIPT_RE.test(part) || CHINESE_ONLY_GEO_RE.test(part)) continue;
    if (hasJisCjk) {
      let hasNonJis = false;
      for (const ch of part) {
        const cp = ch.codePointAt(0);
        if (
          ((cp >= 0x4e00 && cp <= 0x9fff) || (cp >= 0x3400 && cp <= 0x4dbf)) &&
          !JIS_KANJI_L1.has(ch) &&
          !JIS_KANJI_L2.has(ch)
        ) {
          hasNonJis = true;
          break;
        }
      }
      if (hasNonJis) continue;
    }
    kept.push(part);
  }
  return kept.join(",");
}

function sanitizeTsvCell(str) {
  return String(str ?? "").replace(/[\t\r\n]+/g, " ").trim();
}

/**
 * Builds a GeoNames Japan `.silt` snapshot (either bundled 40-place sample or full ~104k live dump).
 * @param {{ download?: boolean; force?: boolean }} [opts]
 */
export async function prepareGeoNamesJapan(opts = {}) {
  fs.mkdirSync(workDir, { recursive: true });
  const schemaPath = path.join(__dirname, "geonames_jp.schema.toml");
  const siltBin = findSiltCli();

  if (!opts.download) {
    const tsvPath = path.join(__dirname, "data", "sample_jp_places.tsv");
    const indexPath = path.join(workDir, "places_sample.silt");
    execFileSync(siltBin, ["build", "--no-encrypt", "--config", schemaPath, "--source", tsvPath, "--out", indexPath], {
      stdio: "inherit",
    });
    return {
      dataset: "sample",
      alias: "places",
      title: "GeoNames Japan (Bundled Sample — 40 Places)",
      attribution: "Data: GeoNames (CC BY 4.0) — https://www.geonames.org/",
      sourcePath: tsvPath,
      indexPath,
    };
  }

  const zipPath = path.join(workDir, "JP.zip");
  const rawTxtPath = path.join(workDir, "JP.txt");
  const tsvPath = path.join(workDir, "places_jp.tsv");
  const indexPath = path.join(workDir, "places_jp.silt");

  if (!fs.existsSync(zipPath) || opts.force) {
    await downloadFile(GEONAMES_JP_URL, zipPath);
  }
  if (!fs.existsSync(rawTxtPath) || opts.force) {
    execFileSync("unzip", ["-o", zipPath, "JP.txt", "-d", workDir], { stdio: "inherit" });
  }
  const needsTsvRebuild =
    opts.force ||
    !fs.existsSync(tsvPath) ||
    !fs.readFileSync(tsvPath, "utf8").slice(0, 256).includes("\tregion\t");
  if (needsTsvRebuild) {
    console.log("Converting GeoNames JP.txt -> structured UTF-8 TSV with Japanese region, prefecture & category labels...");
    const raw = fs.readFileSync(rawTxtPath, "utf8");
    const outLines = [
      "geonameid\tname\tname_ja\talternatenames\tregion\tprefecture\tcategory\tfeature_code\tpopulation\televation_m\tlatitude\tlongitude",
    ];
    for (const line of raw.split("\n")) {
      if (!line) continue;
      const cols = line.split("\t");
      if (cols.length < 18) continue;
      const geonameid = cols[0];
      const name = sanitizeTsvCell(cols[1]);
      const rawAltNames = sanitizeTsvCell(cols[3]);
      const lat = cols[4] || "0";
      const lon = cols[5] || "0";
      const featureClass = cols[6] || "";
      const featureCode = cols[7] || "OTHER";
      const nameJa = sanitizeTsvCell(pickJapaneseName(name, rawAltNames, featureCode));
      const altNames = sanitizeTsvCell(filterJaEnAlternateNames(rawAltNames));
      const admin1 = (cols[10] || "").padStart(2, "0");
      const prefecture = JP_ADMIN1_PREFECTURES[admin1] ?? "その他";
      const region = JP_PREFECTURE_REGIONS[prefecture] ?? "その他";
      const category = FEATURE_CLASS_LABELS[featureClass] ?? "その他";
      const population = cols[14] || "0";
      const elevation = [cols[15], cols[16]].find((metres) => metres && metres !== NO_ELEVATION) ?? "";
      outLines.push(
        [
          geonameid,
          name,
          nameJa,
          altNames,
          region,
          prefecture,
          category,
          featureCode,
          population,
          elevation,
          lat,
          lon,
        ].join("\t"),
      );
    }
    fs.writeFileSync(tsvPath, outLines.join("\n"), "utf8");
    console.log(`Wrote ${(outLines.length - 1).toLocaleString()} rows -> ${tsvPath}`);
  }

  if (!fs.existsSync(indexPath) || opts.force) {
    execFileSync(siltBin, ["build", "--no-encrypt", "--config", schemaPath, "--source", tsvPath, "--out", indexPath], {
      stdio: "inherit",
    });
  }

  return {
    dataset: "geonames-jp",
    alias: "places",
    title: "GeoNames Japan Open Data (~104,000 Places)",
    attribution: "Data: GeoNames (CC BY 4.0) — https://www.geonames.org/",
    sourcePath: tsvPath,
    indexPath,
  };
}

/**
 * Downloads Japan Post UTF-8 Postal Codes (`utf_ken_all.zip`, ~124,000 rows) and compiles `japan_post.silt`.
 * @param {{ force?: boolean }} [opts]
 */
export async function prepareJapanPost(opts = {}) {
  fs.mkdirSync(workDir, { recursive: true });
  const schemaPath = path.join(__dirname, "japan_post.schema.toml");
  const siltBin = findSiltCli();
  const zipPath = path.join(workDir, "utf_ken_all.zip");
  const rawCsvPath = path.join(workDir, "utf_ken_all.csv");
  const csvPath = path.join(workDir, "japan_post.csv");
  const indexPath = path.join(workDir, "japan_post.silt");

  if (!fs.existsSync(zipPath) || opts.force) {
    await downloadFile(JAPAN_POST_URL, zipPath);
  }
  if (!fs.existsSync(rawCsvPath) || opts.force) {
    execFileSync("unzip", ["-o", zipPath, "-d", workDir], { stdio: "inherit" });
  }
  if (!fs.existsSync(csvPath) || opts.force) {
    console.log("Adding header row & numeric zipcode column to utf_ken_all.csv ...");
    const raw = fs.readFileSync(rawCsvPath, "utf8");
    const outLines = ["zipcode,zipcode_num,prefecture_kana,city_kana,town_kana,prefecture,city,town"];
    for (const line of raw.split(/\r?\n/)) {
      if (!line.trim()) continue;
      // utf_ken_all.csv has 15 quoted CSV columns; cols 2..8 are zipcode, kana x3, kanji x3
      const matches = [...line.matchAll(/"([^"]*)"|([^,]+)/g)].map((m) => m[1] ?? m[2] ?? "");
      if (matches.length < 9) continue;
      const zip = matches[2];
      const zipNum = Number.parseInt(zip, 10) || 0;
      const q = (s) => `"${String(s ?? "").replace(/"/g, '""')}"`;
      outLines.push(
        [q(zip), zipNum, q(matches[3]), q(matches[4]), q(matches[5]), q(matches[6]), q(matches[7]), q(matches[8])].join(
          ",",
        ),
      );
    }
    fs.writeFileSync(csvPath, outLines.join("\n"), "utf8");
    console.log(`Wrote ${(outLines.length - 1).toLocaleString()} postal rows -> ${csvPath}`);
  }

  if (!fs.existsSync(indexPath) || opts.force) {
    execFileSync(siltBin, ["build", "--no-encrypt", "--config", schemaPath, "--source", csvPath, "--out", indexPath], {
      stdio: "inherit",
    });
  }

  return {
    dataset: "japan-post",
    alias: "zipcode",
    title: "Japan Post UTF-8 Postal Codes (~124,000 Addresses)",
    attribution: "Data: Japan Post (日本郵便 郵便番号データ UTF-8版)",
    sourcePath: csvPath,
    indexPath,
  };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const args = process.argv.slice(2);
  const datasetIdx = args.indexOf("--dataset");
  const dataset = datasetIdx >= 0 ? args[datasetIdx + 1] : "sample";
  const force = args.includes("--force");

  let result;
  if (dataset === "geonames-jp") {
    result = await prepareGeoNamesJapan({ download: true, force });
  } else if (dataset === "japan-post") {
    result = await prepareJapanPost({ force });
  } else {
    result = await prepareGeoNamesJapan({ download: false, force });
  }
  console.log("Ready:", result);
}
