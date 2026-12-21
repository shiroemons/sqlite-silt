/**
 * Prepares public open-data snapshots for Silt (.tsv / .csv -> .silt).
 *
 * Datasets:
 * - `sample` (default): Bundled 40-place CC BY 4.0 GeoNames Japan excerpt (instant offline start).
 * - `geonames-jp`: Downloads the live ~95,000-row GeoNames Japan TSV (`JP.zip`, CC BY 4.0)
 *                  from https://download.geonames.org/export/dump/JP.zip and compiles `places_jp.silt`.
 * - `japan-post`:  Downloads the live ~124,000-row Japan Post UTF-8 Postal Code CSV (`utf_ken_all.zip`)
 *                  from https://www.post.japanpost.jp/zipcode/dl/utf/zip/utf_ken_all.zip and compiles `japan_post.silt`.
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
const JAPAN_POST_URL = "https://www.post.japanpost.jp/zipcode/dl/utf/zip/utf_ken_all.zip";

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
  const candidates = ["release", "debug"]
    .map((profile) => path.join(repoRoot, "target", profile, "silt"))
    .filter((bin) => fs.existsSync(bin))
    .map((bin) => ({ bin, mtimeMs: fs.statSync(bin).mtimeMs }))
    .sort((a, b) => b.mtimeMs - a.mtimeMs);
  if (candidates.length === 0) {
    throw new Error("Could not find `silt` CLI binary. Run `cargo build --release -p silt-cli` first.");
  }
  return candidates[0].bin;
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
 * Extracts a Japanese display name from GeoNames comma-separated `alternatenames` when available.
 * @param {string} name
 * @param {string} altNames
 */
function pickJapaneseName(name, altNames) {
  if (!altNames) return name;
  const parts = altNames.split(",").map((s) => s.trim()).filter(Boolean);
  const kanji = parts.find((s) => /[\u4e00-\u9fff]/.test(s));
  if (kanji) return kanji;
  const kana = parts.find((s) => /[\u3040-\u30ff]/.test(s));
  if (kana) return kana;
  return name;
}

function sanitizeTsvCell(str) {
  return String(str ?? "").replace(/[\t\r\n]+/g, " ").trim();
}

/**
 * Builds a GeoNames Japan `.silt` snapshot (either bundled 40-place sample or full ~95k live dump).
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
  if (!fs.existsSync(tsvPath) || opts.force) {
    console.log("Converting GeoNames JP.txt -> structured UTF-8 TSV with Japanese prefecture & category labels...");
    const raw = fs.readFileSync(rawTxtPath, "utf8");
    const outLines = [
      "geonameid\tname\tname_ja\talternatenames\tprefecture\tcategory\tfeature_code\tpopulation\televation_m\tlatitude\tlongitude",
    ];
    for (const line of raw.split("\n")) {
      if (!line) continue;
      const cols = line.split("\t");
      if (cols.length < 18) continue;
      const geonameid = cols[0];
      const name = sanitizeTsvCell(cols[1]);
      const altNames = sanitizeTsvCell(cols[3]);
      const nameJa = sanitizeTsvCell(pickJapaneseName(name, altNames));
      const lat = cols[4] || "0";
      const lon = cols[5] || "0";
      const featureClass = cols[6] || "";
      const featureCode = cols[7] || "OTHER";
      const admin1 = (cols[10] || "").padStart(2, "0");
      const prefecture = JP_ADMIN1_PREFECTURES[admin1] ?? "その他";
      const category = FEATURE_CLASS_LABELS[featureClass] ?? "その他";
      const population = cols[14] || "0";
      const elevation = cols[15] || cols[16] || "0";
      outLines.push(
        [
          geonameid,
          name,
          nameJa,
          altNames,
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
    title: "GeoNames Japan Open Data (~95,000+ Places)",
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
