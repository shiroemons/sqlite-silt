import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const repoRoot = path.resolve(__dirname, "..", "..");
export const dataDir = path.join(__dirname, "data");
export const dbPath = path.join(dataDir, "app.sqlite");
export const siltPath = path.join(dataDir, "catalog.silt");
export const itemsJsonPath = path.join(dataDir, "items.json");
export const wasmPath = path.join(repoRoot, "sdks", "wasm", "pkg", "silt_wasm_bg.wasm");

export const CATEGORIES = {
  10: "キッチン・食器",
  20: "オーディオ",
  30: "PC・ガジェット",
  40: "アウトドア",
};

export const BRANDS = {
  1: "ハリオ",
  2: "ソニー",
  3: "スノーピーク",
  4: "Apple",
  5: "バルミューダ",
  6: "波佐見焼工房",
};

export const SAMPLE_ITEMS = [
  {
    id: 101,
    title: "陶器 マグカップ 300ml",
    brand_name: "波佐見焼工房",
    description: "電子レンジ・食洗機対応の定番マグカップ。温かみのある白磁仕上げ。",
    category_id: 10,
    brand_id: 6,
    price_yen: 1800,
    sales_30d: 140.0,
    stock: 0,
    is_deleted: 0,
  },
  {
    id: 102,
    title: "耐熱 ガラス まぐかっぷ 350ml",
    brand_name: "ハリオ",
    description: "ホットもアイスも楽しめるクリアガラス製マグカップ。コーヒーや紅茶に。",
    category_id: 10,
    brand_id: 1,
    price_yen: 2200,
    sales_30d: 320.0,
    stock: 18,
    is_deleted: 0,
  },
  {
    id: 103,
    title: "V60 コーヒー ドリッパー セット",
    brand_name: "ハリオ",
    description: "円すい形ペーパーフィルター対応のハンドドリップコーヒーサーバーセット。",
    category_id: 10,
    brand_id: 1,
    price_yen: 3400,
    sales_30d: 260.0,
    stock: 24,
    is_deleted: 0,
  },
  {
    id: 104,
    title: "チタン シングル マグカップ 450ml",
    brand_name: "スノーピーク",
    description: "超軽量チタン製のアウトドア向けマグカップ。直火対応でキャンプに最適。",
    category_id: 40,
    brand_id: 3,
    price_yen: 3960,
    sales_30d: 510.0,
    stock: 9,
    is_deleted: 0,
  },
  {
    id: 105,
    title: "ステンレス 真空断熱 タンブラー 400ml",
    brand_name: "スノーピーク",
    description: "結露しにくく保冷・保温に優れたアウトドアタンブラー。",
    category_id: 40,
    brand_id: 3,
    price_yen: 4800,
    sales_30d: 190.0,
    stock: 12,
    is_deleted: 0,
  },
  {
    id: 106,
    title: "ソニー WH-1000XM5 ワイヤレスヘッドホン",
    brand_name: "ソニー",
    description: "業界最高クラスのノイズキャンセリング搭載ワイヤレスヘッドホン。",
    category_id: 20,
    brand_id: 2,
    price_yen: 49800,
    sales_30d: 980.0,
    stock: 7,
    is_deleted: 0,
  },
  {
    id: 107,
    title: "ソニー WF-1000XM5 完全ワイヤレスイヤホン",
    brand_name: "ソニー",
    description: "小型軽量ボディで高音質ハイレゾ対応のノイズキャンセリングイヤホン。",
    category_id: 20,
    brand_id: 2,
    price_yen: 38500,
    sales_30d: 840.0,
    stock: 14,
    is_deleted: 0,
  },
  {
    id: 108,
    title: "MacBook Pro 14インチ M4",
    brand_name: "Apple",
    description: "Liquid Retina XDRディスプレイと長時間バッテリーを備えたプロ向けノートPC。",
    category_id: 30,
    brand_id: 4,
    price_yen: 248800,
    sales_30d: 620.0,
    stock: 5,
    is_deleted: 0,
  },
  {
    id: 109,
    title: "MacBook Air 13インチ M4",
    brand_name: "Apple",
    description: "薄型軽量で持ち運びに最適なノートパソコン。静かなファンレス設計。",
    category_id: 30,
    brand_id: 4,
    price_yen: 164800,
    sales_30d: 890.0,
    stock: 0,
    is_deleted: 0,
  },
  {
    id: 110,
    title: "ザ・ポット 電気ケトル 600ml",
    brand_name: "バルミューダ",
    description: "細口ノズルでコーヒーのハンドドリップに最適な電気ケトル。",
    category_id: 10,
    brand_id: 5,
    price_yen: 14960,
    sales_30d: 430.0,
    stock: 11,
    is_deleted: 0,
  },
  {
    id: 111,
    title: "有田焼・波佐見焼 陶器 コーヒーカップ ソーサー付",
    brand_name: "波佐見焼工房",
    description: "職人が手作業で焼き上げた陶器カップ。ギフトにもおすすめ。",
    category_id: 10,
    brand_id: 6,
    price_yen: 2900,
    sales_30d: 175.0,
    stock: 6,
    is_deleted: 0,
  },
  {
    id: 112,
    title: "AirPods Pro USB-C ワイヤレスイヤホン",
    brand_name: "Apple",
    description: "適応型オーディオとアクティブノイズキャンセリングを搭載。",
    category_id: 20,
    brand_id: 4,
    price_yen: 39800,
    sales_30d: 910.0,
    stock: 20,
    is_deleted: 0,
  },
];

function findSiltCli() {
  for (const profile of ["release", "debug"]) {
    const bin = path.join(repoRoot, "target", profile, "silt");
    if (fs.existsSync(bin)) return bin;
  }
  return null;
}

/**
 * Generates `examples/wasm/data/{app.sqlite, catalog.silt, items.json}` using `silt build`.
 */
export function prepareFixtures() {
  const siltBin = findSiltCli();
  if (!siltBin) {
    throw new Error(
      "Compiled `silt` CLI not found in target/{release,debug}/silt. " +
        "Run `cargo build -p silt-cli` (or `just example-wasm-node`) first.",
    );
  }
  if (!fs.existsSync(wasmPath)) {
    throw new Error(
      `Built Wasm bundle not found at ${wasmPath}. Run \`just build-wasm\` first.`,
    );
  }

  fs.mkdirSync(dataDir, { recursive: true });
  for (const file of [dbPath, siltPath]) {
    if (fs.existsSync(file)) fs.rmSync(file);
  }

  const db = new DatabaseSync(dbPath);
  try {
    db.exec(`
      CREATE TABLE items (
        id INTEGER PRIMARY KEY,
        title TEXT NOT NULL,
        brand_name TEXT NOT NULL,
        description TEXT NOT NULL,
        category_id INTEGER NOT NULL,
        brand_id INTEGER NOT NULL,
        price_yen INTEGER NOT NULL,
        sales_30d REAL NOT NULL,
        stock INTEGER NOT NULL,
        is_deleted INTEGER NOT NULL DEFAULT 0
      );
    `);

    const insert = db.prepare(`
      INSERT INTO items (
        id, title, brand_name, description,
        category_id, brand_id, price_yen, sales_30d, stock, is_deleted
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    `);

    for (const item of SAMPLE_ITEMS) {
      insert.run(
        item.id,
        item.title,
        item.brand_name,
        item.description,
        item.category_id,
        item.brand_id,
        item.price_yen,
        item.sales_30d,
        item.stock,
        item.is_deleted,
      );
    }
  } finally {
    db.close();
  }

  const schemaPath = path.join(repoRoot, "docker", "examples", "schema.toml");
  execFileSync(siltBin, [
    "build",
    "--config",
    schemaPath,
    "--source",
    dbPath,
    "--out",
    siltPath,
  ]);

  fs.writeFileSync(
    itemsJsonPath,
    JSON.stringify({ categories: CATEGORIES, brands: BRANDS, items: SAMPLE_ITEMS }, null, 2),
  );

  return {
    dbPath,
    siltPath,
    itemsJsonPath,
    siltBytes: fs.statSync(siltPath).size,
    sqliteBytes: fs.statSync(dbPath).size,
  };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const result = prepareFixtures();
  console.log("Prepared Wasm example fixtures:");
  console.log(`  SQLite DB : ${result.dbPath} (${result.sqliteBytes} bytes)`);
  console.log(`  Silt Index: ${result.siltPath} (${result.siltBytes} bytes)`);
  console.log(`  Items JSON: ${result.itemsJsonPath}`);
}
