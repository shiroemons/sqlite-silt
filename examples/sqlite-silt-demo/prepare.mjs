/**
 * Prepares the static 100%-browser WebAssembly bundle inside `examples/sqlite-silt-demo/`:
 * - `data/places_jp.silt.gz` (all ~104,000 GeoNames Japan places with `area.lvl0..lvl2`
 *   hierarchical facets, `[fields.geo]`, and `SectionKind::Positions`, falling back to the bundled 40-place sample when offline)
 * - `data/catalog.silt.gz`, `data/app.sqlite.gz`, `data/catalog_meta.json` (50,000 EC items for sql.js JOIN)
 * - `sdk/wasm/{pkg,src}` and `sdk/instantsearch/src/index.mjs`
 *
 * Usage:
 *   node examples/sqlite-silt-demo/prepare.mjs            # reuse cached JP.zip/JP.txt or sample
 *   node examples/sqlite-silt-demo/prepare.mjs --download # download full GeoNames JP.zip if absent
 *   node examples/sqlite-silt-demo/prepare.mjs --force    # rebuild all artifacts
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import zlib from "node:zlib";

import {
  findSiltCli,
  prepareGeoNamesJapan,
  repoRoot,
  workDir as openDataWorkDir,
} from "../open-data/prepare.mjs";
import { BRANDS, CATEGORIES } from "../wasm/prepare.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const demoDir = __dirname;
export const dataDir = path.join(demoDir, "data");
export const sdkDir = path.join(demoDir, "sdk");

const CLOUDFLARE_MAX_ASSET_BYTES = 24 * 1024 * 1024;
const NOTABLE_FEATURE_CODES = new Set([
  "AIRP",
  "CSTL",
  "ISL",
  "ISLS",
  "LK",
  "MT",
  "MTS",
  "PCLI",
  "PPL",
  "PPLA",
  "PPLA2",
  "PPLA3",
  "PPLC",
  "PPLH",
  "PPLX",
  "PRK",
  "RGN",
  "RSTN",
  "SHRN",
  "SPA",
  "SPNG",
  "TMPL",
  "VLC",
  "ADM1",
  "ADM2",
  "ADM3",
  "ADM3H",
]);

function copyFileEnsuringDir(src, dest) {
  fs.mkdirSync(path.dirname(dest), { recursive: true });
  fs.copyFileSync(src, dest);
}

/**
 * Writes a pre-compressed `.gz` sibling for large binary assets (`.silt`, `.sqlite`) because
 * static CDNs (including Cloudflare) do not auto-compress `application/octet-stream`.
 * The browser decompresses it on the fly via `DecompressionStream("gzip")`.
 */
function ensureGzipAsset(srcPath, force = false) {
  const gzPath = `${srcPath}.gz`;
  if (!fs.existsSync(srcPath)) {
    if (fs.existsSync(gzPath)) return gzPath;
    throw new Error(`Missing source asset for gzip: ${srcPath}`);
  }
  const srcStat = fs.statSync(srcPath);
  if (!force && fs.existsSync(gzPath) && fs.statSync(gzPath).mtimeMs >= srcStat.mtimeMs) {
    return gzPath;
  }
  const compressed = zlib.gzipSync(fs.readFileSync(srcPath), {
    level: zlib.constants.Z_BEST_COMPRESSION,
  });
  if (compressed.length > CLOUDFLARE_MAX_ASSET_BYTES) {
    throw new Error(
      `${path.basename(gzPath)} is ${compressed.length} bytes, too close to the 25 MiB per-file limit of Cloudflare`,
    );
  }
  fs.writeFileSync(gzPath, compressed);
  // Remove uncompressed binary siblings so Cloudflare Workers Static Assets / Pages stays
  // strictly under the 25 MiB per-file limit (the browser decompresses `.gz` via DecompressionStream).
  if (srcStat.size >= CLOUDFLARE_MAX_ASSET_BYTES || srcPath.endsWith(".silt") || srcPath.endsWith(".sqlite")) {
    fs.rmSync(srcPath, { force: true });
  }
  return gzPath;
}

/**
 * Copies the latest `@shiroemons/silt-wasm` and `@shiroemons/silt-instantsearch` bundles into
 * `examples/sqlite-silt-demo/sdk/` so the folder can be deployed directly to static hosts.
 */
export function syncSdkFiles() {
  const wasmPkgDir = path.join(repoRoot, "sdks", "wasm", "pkg");
  const wasmBinary = path.join(wasmPkgDir, "silt_wasm_bg.wasm");
  if (!fs.existsSync(wasmBinary)) {
    throw new Error(
      `Built Wasm bundle not found at ${wasmBinary}. Run \`just build-wasm\` first.`,
    );
  }

  copyFileEnsuringDir(wasmBinary, path.join(sdkDir, "wasm", "pkg", "silt_wasm_bg.wasm"));
  copyFileEnsuringDir(
    path.join(wasmPkgDir, "silt_wasm.js"),
    path.join(sdkDir, "wasm", "pkg", "silt_wasm.js"),
  );
  copyFileEnsuringDir(
    path.join(repoRoot, "sdks", "wasm", "src", "index.mjs"),
    path.join(sdkDir, "wasm", "src", "index.mjs"),
  );
  copyFileEnsuringDir(
    path.join(repoRoot, "sdks", "wasm", "src", "sqlite.mjs"),
    path.join(sdkDir, "wasm", "src", "sqlite.mjs"),
  );
  copyFileEnsuringDir(
    path.join(repoRoot, "sdks", "instantsearch", "src", "index.mjs"),
    path.join(sdkDir, "instantsearch", "src", "index.mjs"),
  );
}

/**
 * Orders every GeoNames row by prominence: capitals and prefectures first, then airports, castles,
 * hot springs, temples, and shrines, stations, and the remaining places by population and elevation.
 * Document order breaks ties, so the unfiltered list and equally relevant hits start with places
 * that visitors recognize.
 */
function writePlacesByProminence(fullTsvPath, outTsvPath) {
  const raw = fs.readFileSync(fullTsvPath, "utf8");
  const lines = raw.split("\n").filter(Boolean);
  const header = lines[0];
  const scored = [];
  for (let i = 1; i < lines.length; i += 1) {
    const line = lines[i];
    const cols = line.split("\t");
    if (cols.length < 11) continue;
    const fcode = cols[7] || "";
    const pop = Number.parseInt(cols[8] || "0", 10) || 0;
    const elev = Number.parseInt(cols[9] || "0", 10) || 0;

    let priority = 0;
    if (fcode === "PPLC" || fcode === "PPLA" || fcode === "ADM1") priority += 1_000_000;
    else if (fcode === "AIRP" || fcode === "SPA" || fcode === "TMPL" || fcode === "SHRN" || fcode === "CSTL")
      priority += 500_000;
    else if (fcode === "RSTN" || fcode === "PPLA2" || fcode === "ADM2") priority += 200_000;
    else if (NOTABLE_FEATURE_CODES.has(fcode)) priority += 50_000;

    priority += Math.min(pop, 500_000) + Math.min(Math.max(elev, 0) * 50, 200_000);
    scored.push({ priority, line });
  }

  scored.sort((a, b) => b.priority - a.priority);
  const ordered = scored.map((s) => s.line);
  fs.writeFileSync(outTsvPath, [header, ...ordered].join("\n"), "utf8");
  return ordered.length;
}

/**
 * Builds all static demo assets into `examples/sqlite-silt-demo/{data,sdk}`.
 * @param {{ download?: boolean; force?: boolean; preset?: string }} [opts]
 */
export async function prepareDemo(opts = {}) {
  const siltBin = findSiltCli();
  const preset = opts.preset ?? "50k";
  fs.mkdirSync(dataDir, { recursive: true });

  syncSdkFiles();

  // 1. Build `data/places_jp.silt.gz` (using full GeoNames JP.txt if cached or `--download` set)
  const placesOut = path.join(dataDir, "places_jp.silt");
  const placesGz = `${placesOut}.gz`;
  if (!fs.existsSync(placesGz) || opts.force) {
    const schemaPath = path.join(repoRoot, "examples", "open-data", "geonames_jp.schema.toml");
    const cachedJpTxt = path.join(openDataWorkDir, "JP.txt");
    const cachedJpZip = path.join(openDataWorkDir, "JP.zip");
    const hasFullCache = fs.existsSync(cachedJpTxt) || fs.existsSync(cachedJpZip);

    let sourceTsv;
    if (opts.download || hasFullCache) {
      const prepared = await prepareGeoNamesJapan({
        download: true,
        force: opts.download && opts.force,
      });
      const orderedTsv = path.join(openDataWorkDir, "places_jp_demo.tsv");
      const count = writePlacesByProminence(prepared.sourcePath, orderedTsv);
      console.log(`Ordered ${count.toLocaleString("en-US")} places -> ${orderedTsv}`);
      sourceTsv = orderedTsv;
    } else {
      sourceTsv = path.join(repoRoot, "examples", "open-data", "data", "sample_jp_places.tsv");
    }

    execFileSync(
      siltBin,
      [
        "build",
        "--no-encrypt",
        "--compact",
        "--kana-infix",
        "--config",
        schemaPath,
        "--source",
        sourceTsv,
        "--out",
        placesOut,
      ],
      { stdio: "inherit" },
    );
  }
  ensureGzipAsset(placesOut, opts.force);

  // 2. Build `data/catalog.silt.gz`, `data/app.sqlite.gz`, and `data/catalog_meta.json`
  //    Generate `app.sqlite` via `silt sample`, then compile `catalog.silt` with `--kana-infix`
  //    so kana compound infix queries (e.g. `カップ` -> `マグカップ`) work in Tab 2 too.
  const catalogSilt = path.join(dataDir, "catalog.silt");
  const catalogSqlite = path.join(dataDir, "app.sqlite");
  const catalogMeta = path.join(dataDir, "catalog_meta.json");
  const catalogSchema = path.join(demoDir, "catalog.schema.toml");
  if (
    !fs.existsSync(`${catalogSilt}.gz`) ||
    !fs.existsSync(`${catalogSqlite}.gz`) ||
    !fs.existsSync(catalogMeta) ||
    opts.force
  ) {
    const sampleRaw = execFileSync(
      siltBin,
      ["sample", "--preset", preset, "--sqlite", catalogSqlite, "--out", catalogSilt],
      { encoding: "utf8" },
    );
    const sampleStats = JSON.parse(sampleRaw);
    const buildRaw = execFileSync(
      siltBin,
      [
        "build",
        "--no-encrypt",
        "--compact",
        "--kana-infix",
        "--config",
        catalogSchema,
        "--source",
        catalogSqlite,
        "--out",
        catalogSilt,
      ],
      { encoding: "utf8" },
    );
    const buildStats = JSON.parse(buildRaw);
    fs.writeFileSync(
      catalogMeta,
      JSON.stringify(
        {
          preset,
          doc_count: buildStats.doc_count,
          term_count: buildStats.term_count,
          silt_bytes: buildStats.file_bytes,
          sqlite_bytes: sampleStats.sqlite_bytes,
          build_ms: buildStats.elapsed_ms,
          categories: CATEGORIES,
          brands: BRANDS,
        },
        null,
        2,
      ),
      "utf8",
    );
  }
  ensureGzipAsset(catalogSilt, opts.force);
  ensureGzipAsset(catalogSqlite, opts.force);
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const args = process.argv.slice(2);
  await prepareDemo({
    download: args.includes("--download"),
    force: args.includes("--force"),
  });
  console.log(`Static playground bundle ready in ${demoDir}`);
}
