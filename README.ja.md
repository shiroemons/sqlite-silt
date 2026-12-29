<h1 align="center">sqlite-silt</h1>

<p align="center">
  <strong>日本語と英語のカタログを、読み取り専用の 1 ファイルで検索。タイポも許容します。</strong><br>
  Pure Rust 製で、検索デーモンは不要。SQLite、コンテナ、ブラウザ、モバイルアプリで動きます。
</p>

<p align="center">
  <a href="https://github.com/shiroemons/sqlite-silt/blob/main/README.md">English</a> ·
  <strong>日本語</strong>
</p>

<p align="center">
  <a href="https://github.com/shiroemons/sqlite-silt/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/shiroemons/sqlite-silt/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="https://github.com/shiroemons/sqlite-silt/actions/workflows/ci-macos.yml"><img alt="macOS CI" src="https://github.com/shiroemons/sqlite-silt/actions/workflows/ci-macos.yml/badge.svg?branch=main"></a>
  <a href="https://github.com/shiroemons/sqlite-silt/releases/latest"><img alt="最新リリース" src="https://img.shields.io/github/v/release/shiroemons/sqlite-silt?logo=github"></a>
  <a href="#ライセンス"><img alt="ライセンス: MIT OR Apache-2.0" src="https://img.shields.io/crates/l/silt-engine"></a>
  <a href="https://github.com/shiroemons/sqlite-silt/blob/main/rust-toolchain.toml"><img alt="対応する Rust の最小バージョン" src="https://img.shields.io/crates/msrv/silt-engine?logo=rust"></a>
  <br>
  <a href="https://crates.io/crates/silt-engine"><img alt="crates.io" src="https://img.shields.io/crates/v/silt-engine?logo=rust"></a>
  <a href="https://docs.rs/silt-engine"><img alt="docs.rs" src="https://img.shields.io/docsrs/silt-engine?logo=docsdotrs"></a>
  <a href="https://www.npmjs.com/package/@shiroemons/silt"><img alt="npm" src="https://img.shields.io/npm/v/%40shiroemons%2Fsilt?logo=npm"></a>
  <a href="https://rubygems.org/gems/silt-search"><img alt="RubyGems" src="https://img.shields.io/gem/v/silt-search?logo=rubygems"></a>
  <a href="https://github.com/shiroemons/sqlite-silt/pkgs/container/sqlite-silt"><img alt="コンテナイメージ" src="https://img.shields.io/badge/ghcr.io-sqlite--silt-2496ED?logo=docker&logoColor=white"></a>
</p>

<p align="center">
  <a href="https://shiroemons.github.io/sqlite-silt/">紹介ページ</a> ·
  <a href="https://sqlite-silt.shiroemons.workers.dev/"><strong>ライブデモ</strong></a> ·
  <a href="#クイックスタート">クイックスタート</a> ·
  <a href="#アプリから使う">SDK</a> ·
  <a href="#性能">性能</a> ·
  <a href="#ドキュメント">ドキュメント</a>
</p>

Silt は、データを変更不可の `.silt` ファイル 1 つに変換し、アプリの中から検索するエンジンです。100 万件の商品カタログに対し、絞り込みと 3 つのファセット集計を含むクエリを 1.6 ms（p99）、プライベートメモリ 8.2 MB で処理します。

リンク先の詳しいドキュメントは英語です。

```mermaid
flowchart LR
    data["SQLite、JSON、JSONL、<br/>CSV、TSV、Excel"] --> build["silt build"]
    build --> file[("catalog.silt<br/>読み取り専用・暗号化")]
    file --> serve["silt serve<br/>HTTP API、<br/>プレイグラウンド"]
    file --> ext["SQLite 拡張<br/>JS、Go、Ruby、Rust"]
    file --> native["組み込みエンジン<br/>Rust、Swift、Android"]
    file --> wasm["WebAssembly<br/>ブラウザ、エッジ、Node.js"]
    ext <-->|"最新の在庫と JOIN"| db[("app.sqlite")]
```

## 特長

- **日本語と英語の照合**: かな・カナと全角・半角を区別しません。かな複合語、漢字複合語、英単語の中間一致、空白の有無が違う語の一致、旧字体などの表記の違い（`渡辺` で `渡邊` も見つかる）、つながった語の一部（`usb ケーブル` で `USB-C ケーブル` も見つかる）、タイポ許容に対応し、型番は分割せずに扱います。
- **絞り込みとファセット**: 論理式による絞り込み、数値範囲、階層ファセット、位置検索、バリエーションの集約、並び替えに対応します。
- **調整と説明ができる順位付け**: フィールドの重み、ブースト、固定表示、除外、多様化、クエリルールを使えます。スコアの内訳も結果ごとに確認できます。
- **Algolia InstantSearch 互換**: `instantsearch.js`、React、Vue の既存ウィジェットを自分のインデックスで使えます。HTTP 経由でも、ブラウザだけでも動きます。
- **SQL は必須ではない**: クエリは JSON で書きます。検索結果を最新の行と `JOIN` したいときは SQL も使えます。
- **検索ログ**: `silt serve --search-log` は、検索とクリックを 1 件 1 行の JSON で記録します。`silt report` で、結果が 0 件のクエリやクリックされないクエリを確認できます。指定しない限り、ログは残りません。
- **標準で暗号化**: `silt build` は XChaCha20-Poly1305 で暗号化したファイルを書き出します。破損したファイルを開いた場合は、プロセスを落とさずにエラーを返します。

次の表は、クイックスタートで使うサンプル商品 12 件に対する検索例です。

| クエリ | 上位の結果 | 一致した理由 |
| :--- | :--- | :--- |
| `まぐかっぷ` | 陶器 マグカップ 300ml | ひらがなとカタカナを同一視 |
| `カップ` | コーヒーカップ、マグカップ | かな複合語の中間一致 |
| `book` | MacBook Pro 14インチ M4 | 英単語の中間一致 |
| `ＭＡＣＢＯＯＫ` | MacBook Pro 14インチ M4 | 全角と半角を同一視 |
| `mac book` | MacBook Pro 14インチ M4 | 空白の有無を区別しない |
| `mabcook` | MacBook Pro 14インチ M4 | 1 文字のタイポ |
| `WH-1000XM5` | ソニー WH-1000XM5 | 型番を分割しない |

商品コードや注文番号などの英数字を途中から探すには、対象列の `[[fields.text]]` に `ascii_substring = true` を指定して再ビルドします。たとえば `XM5`、`00XM`、`1000` のどれでも `WH-1000XM5` が見つかります。指定した列だけで途中一致を有効にする例は[スキーマガイド][schema-guide]にあります。

### Silt が向いている用途

| 必要なもの | 適性 | 補足 |
| :--- | :---: | :--- |
| 1 万〜500 万件の短い文書の検索 | ✅ | 商品、地名、タイトル、FAQ など |
| 省メモリのコンテナ、ゼロまで縮退するコンテナ | ✅ | 平文ファイルは `mmap` により 1 ms 未満で開く |
| ブラウザやモバイルアプリでのオフライン検索 | ✅ | `.silt` ファイルをアプリに同梱する |
| 頻繁に変わる在庫や価格 | ✅ | SQLite に置き、クエリ時に `JOIN` する |
| `INSERT` 直後の文書の検索 | ❌ | ファイルを再ビルドし、ホットリロードする |
| 長い文書（1 件が数十 KB） | ❌ | スニペットと順位付けは短い文書向け |
| ベクトル検索、分散クラスター | ❌ | 対象外 |

## クイックスタート

**1. CLI をインストールします。** macOS と Linux では次を実行します。

```bash
curl -fsSL https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/scripts/install.sh | sh
```

Windows では PowerShell で次を実行します。

```powershell
irm https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/scripts/install.ps1 | iex
```

**2. インデックスを作ります。** サンプルカタログを使います。スキーマはファイルの内容から推定されます。

```bash
curl -fsSLO https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/examples/data/catalog.jsonl
silt build --source catalog.jsonl --store --out catalog.silt
```

**3. 検索します。**

```bash
silt query catalog.silt --key-file catalog.silt.key '{
  "q": "まぐかっぷ",
  "filter": { "price_yen": { "lte": 3000 } },
  "facets": ["category_id"],
  "attributes_to_retrieve": ["title", "price_yen"],
  "highlight": true
}'
```

<details>
<summary>レスポンス（抜粋）</summary>

```json
{
  "hits": [
    {
      "external_id": 101,
      "score": 2.3188963393726727,
      "fields": { "price_yen": 1800, "title": "陶器 マグカップ 300ml" },
      "highlights": { "title": "陶器 <em>マグカップ</em> 300ml" }
    },
    {
      "external_id": 102,
      "score": 2.2967679223243636,
      "fields": { "price_yen": 2200, "title": "耐熱 ガラス まぐかっぷ 350ml" },
      "highlights": { "title": "耐熱 ガラス <em>まぐかっぷ</em> 350ml" }
    }
  ],
  "total_hits": 2,
  "facets": { "category_id": [{ "value": 10, "count": 2 }] }
}
```

</details>

**4. HTTP で公開します。** 起動後、<http://127.0.0.1:7700> でプレイグラウンドを開けます。

```bash
silt serve catalog.silt --key-file catalog.silt.key --alias catalog
```

> [!IMPORTANT]
> `silt build` はインデックスを暗号化し、鍵を `catalog.silt.key` に書き出します。鍵ファイルはバージョン管理やコンテナイメージに含めないでください。`--no-encrypt` を付けると、`mmap` で開ける平文ファイルを書き出します。

PowerShell と `cmd.exe` では、コマンドに直接書いた JSON の引用符の扱いが異なります。Windows ではクエリをファイルに保存し、`--query-file query.json` で渡してください。

自分のデータを使う場合は、`silt init --source app.sqlite --out schema.toml` でコメント付きのスキーマを生成します。このファイルでは、[エディターの補完と書き間違いの検査][schema-editor]が使えます。重み、ファセット、同義語、検索の既定値の調整方法は[スキーマガイド][schema-guide]にあります。スキーマがデータに合っているかは、`silt build --check` で確かめられます。

## インストール

| プラットフォーム | アーキテクチャ | CLI | SQLite 拡張 |
| :--- | :--- | :--- | :--- |
| macOS 13 以降 | arm64、amd64 | `silt` | `libsilt.dylib` |
| Linux | arm64、amd64 | `silt`（静的リンク） | `libsilt.so`（glibc、Debian 12 以降） |
| Windows | arm64、amd64 | `silt.exe` | `silt.dll` |

- **インストールスクリプト**: `install.sh` で SQLite 拡張も入れるには、`SILT_INSTALL_EXT=1` を設定します。`install.ps1` は常に SQLite 拡張も入れます。
- **アーカイブ**: [GitHub Releases][releases] から、SHA-256 チェックサムとともにダウンロードできます。
- **Cargo**: `cargo install silt-cli` を実行します（Rust 1.100.1 以降）。
- **コンテナイメージ**: `ghcr.io/shiroemons/sqlite-silt:0.26` から自分のイメージへバイナリをコピーします。手順は[コンテナへのデプロイ](#コンテナへのデプロイ)にあります。

## アプリから使う

| プラットフォーム | パッケージ | インストール |
| :--- | :--- | :--- |
| [Rust][sdk-rust] | [![silt-engine](https://img.shields.io/crates/v/silt-engine)](https://crates.io/crates/silt-engine) | `cargo add silt-engine` |
| [Rust と SQLite][sdk-rust] ¹ | [![silt-rusqlite](https://img.shields.io/crates/v/silt-rusqlite)](https://crates.io/crates/silt-rusqlite) | `cargo add silt-rusqlite` |
| [Node.js 22.13 以降、Bun][sdk-js] ¹ | [![@shiroemons/silt](https://img.shields.io/npm/v/%40shiroemons%2Fsilt)](https://www.npmjs.com/package/@shiroemons/silt) | `npm install @shiroemons/silt` |
| [ブラウザ、エッジ、Deno][sdk-wasm] | [![@shiroemons/silt-wasm](https://img.shields.io/npm/v/%40shiroemons%2Fsilt-wasm)](https://www.npmjs.com/package/@shiroemons/silt-wasm) | `npm install @shiroemons/silt-wasm` |
| [Algolia InstantSearch][sdk-instantsearch] | [![@shiroemons/silt-instantsearch](https://img.shields.io/npm/v/%40shiroemons%2Fsilt-instantsearch)](https://www.npmjs.com/package/@shiroemons/silt-instantsearch) | `npm install @shiroemons/silt-instantsearch` |
| [Ruby 3.1 以降][sdk-ruby] ¹ | [![silt-search](https://img.shields.io/gem/v/silt-search)](https://rubygems.org/gems/silt-search) | `gem install silt-search` |
| [Go 1.22 以降][sdk-go] ¹ | Go モジュール | `go get github.com/shiroemons/sqlite-silt/sdks/go@main` |
| [iOS 15、iPadOS 15、macOS 13 以降][sdk-swift] | Swift パッケージ | `just build-xcframework` でビルド |
| [Android API 24 以降][sdk-android] | Gradle モジュール | `just build-android` でビルド |
| その他の言語 | [HTTP API][http-api] | `silt serve` |

¹ ネイティブの SQLite 拡張を読み込みます。先に拡張をインストールし、`/usr/local/lib` 以外に置いた場合は `SILT_LIB_PATH` を設定してください。

実行環境ごとの対応状況は次のとおりです。

| | `silt serve` | SQLite 拡張 | Rust エンジン | WebAssembly | Swift、Android |
| :--- | :---: | :---: | :---: | :---: | :---: |
| 平文ファイルの `mmap` | ✅ | ✅ | ✅ | メモリに読み込み | ✅ |
| 暗号化ファイル | ✅ | ✅ | ✅ | ✅ | ✅ |
| SQLite の最新の行との `JOIN` | – | ✅ | – | ✅ ² | – |
| エイリアスを保ったホットリロード | ✅ ³ | ✅ | – | ✅ | ✅ |
| InstantSearch アダプター | ✅ | ✅ ⁴ | – | ✅ | – |

² `sql.js`、`wa-sqlite`、`@sqlite.org/sqlite-wasm` のいずれかと組み合わせます。³ `--allow-reload` が必要です。⁴ Node.js と Bun でのサーバーサイドレンダリング用です。

### TypeScript から検索する

`SILT_KEY` に `catalog.silt.key` の内容を設定してください。

```ts
import { DatabaseSync } from "node:sqlite";
import { loadSilt } from "@shiroemons/silt";

const db = new DatabaseSync(":memory:", { allowExtension: true });
const silt = loadSilt(db);
silt.openEncrypted("catalog", "catalog.silt", process.env.SILT_KEY!);

const res = silt.search("catalog", {
  q: "まぐかっぷ",
  filter: { price_yen: { gte: 500, lte: 5000 } },
  sort: ["price_yen:asc"],
  facets: ["category_id"],
  attributes_to_retrieve: ["title", "price_yen"],
});
```

### 検索結果を最新の行と JOIN する

頻繁に変わる値は SQLite に置きます。テーブル関数 `silt_hits` は順位付きの ID を返すので、通常のテーブルと同じように結合できます。

```sql
SELECT h.rank, i.id, i.title, i.stock
FROM silt_hits('catalog', '{"q":"まぐかっぷ","limit":50}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0
ORDER BY h.rank
LIMIT 20;
```

インデックスのオープン、再読み込み、情報の確認に使う関数は [SQL API][sql-api] にあります。

### Algolia InstantSearch をつなぐ

`silt serve` は Algolia のマルチクエリプロトコルに応答します。検索クライアントを差し替えるだけで、標準のウィジェットを使えます。

```js
import instantsearch from "instantsearch.js";
import { createSiltHttpSearchClient } from "@shiroemons/silt-instantsearch";

const search = instantsearch({
  indexName: "catalog",
  searchClient: createSiltHttpSearchClient({ url: "http://127.0.0.1:7700" }),
});
```

対応するウィジェットは次のとおりです。

- **検索と結果**: `searchBox`、`hits`、`infiniteHits`、`pagination`、`highlight`、`snippet`、`stats`
- **ファセット**: `refinementList`、`menu`、`hierarchicalMenu`、`breadcrumb`、`ratingMenu`、`toggleRefinement`、`dynamicWidgets`
- **範囲と位置**: `rangeInput`、`rangeSlider`、`numericMenu`、`geoSearch`
- **並び替えとルール**: `sortBy`、`relevantSort`、`queryRuleCustomData`、`queryRuleContext`

ページを別のオリジンから配信する場合は、`silt serve` に `--cors-origin` を付けて起動してください。対応するパラメーターの一覧は[ロードマップ][roadmap]にあります。検索をブラウザだけで完結させるには、[InstantSearch アダプター][sdk-instantsearch]の `createSiltWasmSearchClient` を使います。

## 性能

v0.26.1 を Apple シリコンで計測しました。データは 1 件あたり約 450 バイトの、日本語と英語の合成商品カタログです。ページキャッシュに載った状態で測っています。クエリとビルドの時間は、繰り返し計測した中央値です。計測中はほかのアプリも CPU を使っていたため、空いている PC ではこれより少し短くなる見込みです。v0.24.1 と交互に測った結果では、クエリもインデックスのビルドも、時間はほぼ同じか、わずかに短くなりました。

| | 目標（100 万件） | 100 万件・平文 | 100 万件・暗号化 | 500 万件・平文 |
| :--- | ---: | ---: | ---: | ---: |
| 絞り込みと 3 ファセット、p99 | < 10 ms | **1.43 ms** | **1.49 ms** | **7.87 ms** |
| 1〜2 文字のタイポ、p99 | < 15 ms | **0.94 ms** | **0.93 ms** | **4.38 ms** |
| ファイルを開く時間 | < 10 ms ⁵ | **0.11 ms** | **105 ms** | **0.10 ms** |
| クエリ中のメモリ ⁶ | ≤ 128 MB | **8.2 MB** | **74.9 MB** | **30.3 MB** |
| インデックスのビルド | ≤ 30 s | **4.15 s** | **4.25 s** | **20.90 s** |
| ファイルサイズ ⁷ | ≤ 元データの 1.5 倍 | **66.6 MB**（0.15 倍） | **66.6 MB**（0.15 倍） | **332.8 MB**（0.15 倍） |

- ⁵ 平文ファイルの目標です。暗号化ファイルは開くときにメモリへ復号するため、ファイルサイズに応じて時間が延びます。10 万件では 10.6 ms です。500 万件の時間は、ファイルを開いて検索するだけのプロセスで測りました。インデックスをビルドした直後の同じプロセスでは 0.1〜2.0 ms です。
- ⁶ ファイルを開いて検索するだけのプロセスで測った、プライベートメモリの最大値です。平文ファイルでは、これとは別に OS のページキャッシュも使います。
- ⁷ 保存フィールドを含まない値です。合成カタログは語彙が少ないため、実データではファイルがこれより大きくなります。

`just bench-encrypted 1m` と `just bench-5m` で同じ計測を実行できます。すべての結果は[ベンチマーク][benchmarks]にあります。

## 仕組み

どのクエリも、同じ 6 つの処理を順に通ります。

```mermaid
flowchart LR
    normalize["正規化と<br/>トークン分割"] --> expand["語の展開<br/>前方一致、タイポ、同義語"]
    expand --> filter["絞り込みと集計<br/>Roaring Bitmap"]
    filter --> retrieve["上位 K 件の取得<br/>BM25F、Block-Max WAND"]
    retrieve --> rerank["再順位付け<br/>ブーストとルール"]
    rerank --> finish["多様化、固定表示、<br/>スコアの説明"]
```

`.silt` ファイルの形式は、どのプラットフォームでも同じです。Arm の Mac で作ったインデックスを、x86-64 の Linux、ブラウザ、スマートフォンでそのまま開けます。最適化したエンジンの正しさは、総当たりの参照エンジンと検索結果、スコア、ファセット件数を比較するテストで確かめています。各処理の詳細は[アーキテクチャ][architecture]にあります。

### ファイルの互換性

インデックスを小さくするには、すべての読み取り側を更新した上で、`silt build --compact` で再構築するか、スキーマの先頭に `compact = true` を指定します。[100 万商品の測定](docs/compact-index.ja.md)では、検索結果を保ったまま 66.6 MB から 46.6 MB に縮みました。削減量は語彙と整数値の範囲によって変わります。

新しいバージョンは、古いバージョンで作ったインデックスを開けます。古いバージョンは、自身が対応していない機能を使ったファイルを拒否します。再ビルドの前に読み取り側を更新するか、その機能を無効にしてください。

| 機能 | 既定で有効 | 読み取れる最も古いバージョン | 無効にする方法 |
| :--- | :---: | :--- | :--- |
| 保存フィールドの圧縮 | ✅ | v0.8.0 | `--no-compress-stored` |
| [語の管理表と整数列の軽量化](docs/format-spec.md#compact-tables) | – | v0.26.0 | `--compact` を付けず、`compact = false` のままにする |
| かな複合語の中間一致 | ✅ | v0.7.0 | `--no-kana-infix` |
| 英単語の中間一致 | ✅ | v0.7.0 ⁸ | `--no-ascii-infix` |
| 漢字複合語の中間一致 | ✅ | v0.7.0 ⁹ | `--no-kanji-infix` |
| 列ごとの ASCII 途中一致 | – | v0.25.0 | すべての列で `ascii_substring` を省略 |
| フレーズの完全一致と、分かれた語の検索に使う位置情報 | – | v0.5.0 ¹⁰ | `--positions` を付けない |
| 暗号化 | ✅ | v0.3.0 | `--no-encrypt` |

⁸ v0.8.0 以前のバージョンでも開けますが、英単語は先頭からの一致だけになります。

⁹ v0.17.0 以前のバージョンでも開けますが、3 文字以上の漢字は複合語の先頭からの一致だけになります。

¹⁰ v0.18.0 以前のバージョンでも開けますが、位置情報はフレーズの検索だけに使います。

## コンテナへのデプロイ

イメージ `ghcr.io/shiroemons/sqlite-silt` の中身は、静的リンクの CLI と SQLite 拡張だけです。`linux/amd64` と `linux/arm64` に対応しています。必要なファイルを自分のイメージへコピーしてください。

```dockerfile
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=ghcr.io/shiroemons/sqlite-silt:0.26 /usr/local/bin/silt /usr/local/bin/silt
COPY --from=ghcr.io/shiroemons/sqlite-silt:0.26 /usr/local/lib/libsilt.so /usr/local/lib/libsilt.so
```

同じ Dockerfile でインデックスを作る方法と、読み取り専用のファイルシステムで動かす方法は、[デプロイガイド][deployment]にあります。

> [!WARNING]
> `silt serve` をインターネットに公開する前に、`--strict-public`、`--api-key`、`--disable-playground`、`--disable-introspection` を有効にしてください。見せたくないフィールドがインデックスにあるときは、公開するフィールドだけを `--allowed-attributes` に並べます。指定しなければ、すべてのフィールドを外から読めます。各オプションで守れる範囲と、モバイルアプリでの鍵の扱い方は[セキュリティガイド][security]にあります。

## サンプル

リポジトリをクローンし、[`just`](https://github.com/casey/just) で実行します。

| コマンド | 内容 | 件数 |
| :--- | :--- | ---: |
| `just example-serve` | HTTP API とプレイグラウンド | 1 万 |
| `just example-open-data` | GeoNames の日本の地名を検索する InstantSearch UI | 40 |
| `just example-open-data-full` | 同じ UI で全データを検索 | 約 10.4 万 |
| `just example-japan-post` | 日本の郵便番号を検索する InstantSearch UI | 約 12.4 万 |
| `just example-wasm-browser` | ブラウザ内での検索と SQLite の `JOIN` | 1 万 |
| `just example-scale` | SQLite `LIKE`、ネイティブ版 Silt、WebAssembly の比較 | 10 万 |
| `just example-node` | Node.js と SQLite 拡張 | 12 |

CLI、Rust、Bun、Go、Ruby、Node.js 上の WebAssembly の例は[サンプル一覧][examples]にあります。

## ドキュメント

| ガイド | 分かること |
| :--- | :--- |
| [スキーマガイド][schema-guide] | 列を検索フィールド、ファセット、並び替えキーにする方法 |
| [クエリ仕様][query-spec] | クエリのオプション、スコア計算、ルール、HTTP エンドポイント |
| [設定][configuration] | 設定をどこに書くかの選び方と、クライアントからのクエリを制限する方法 |
| [検索ログ][search-log] | サーバー、Cloudflare Workers、アプリでの検索ログの取り方と読み方 |
| [Cloudflare での検索ログ][search-log-cloudflare] | 検索とクリックを Workers Logs に残す手順（静的サイトにも対応） |
| [デプロイ][deployment] | SQL API の使い方と、コンテナでの配布方法 |
| [セキュリティ][security] | 脅威モデル、暗号化、サーバーの堅牢化 |
| [アーキテクチャ][architecture] | インデックス作成、クエリ、ホットリロードの仕組み |
| [ファイル形式][format-spec] | `.silt` ファイルをバイト単位で読み書きするための仕様 |
| [ロードマップ][roadmap] | InstantSearch の対応範囲と対象外の機能 |
| [llms.txt][llms] | AI アシスタントに渡すドキュメントの索引 |

## 開発

Rust 1.100.1、[`just`](https://github.com/casey/just)、[`cargo-nextest`](https://nexte.st)、[`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny) と、拡張を読み込める `sqlite3` が必要です。macOS 付属の `sqlite3` は拡張を読み込めないため、`brew install sqlite` で別途インストールしてください。

```bash
just check        # フォーマット、Clippy、テスト、依存関係の監査、ドキュメント。コミット前に必ず実行
just test-sdks    # JavaScript、InstantSearch、Go、Ruby、Rust の SDK
just test-wasm    # WebAssembly のビルドと SQLite Wasm アダプター
just test-docker  # 権限を絞った distroless コンテナ
```

```mermaid
flowchart TD
    cli["silt-cli"] --> builder["silt-builder"]
    cli --> engine["silt-engine"]
    builder --> engine
    sqlite["silt-sqlite"] --> engine
    ffi["silt-ffi"] --> engine
    wasm["silt-wasm"] --> engine
    rusqlite["silt-rusqlite"] --> engine
    rusqlite -.->|"実行時に読み込み"| sqlite
```

プルリクエストを作る前に [AGENTS.md][agents] を読んでください。クレートの境界、`unsafe` とパニックに関する規則、順位付けの変更が通すべきテストをまとめています。

## ライセンス

[MIT][license-mit] と [Apache-2.0][license-apache] のデュアルライセンスです。どちらかを選んで利用できます。

<!-- リンク定義は README.md と同じ内容に保つ。 -->

[agents]: https://github.com/shiroemons/sqlite-silt/blob/main/AGENTS.md
[architecture]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/architecture.md
[benchmarks]: https://github.com/shiroemons/sqlite-silt/blob/main/benchmarks/README.md
[configuration]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/configuration.md
[deployment]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/deployment.md
[examples]: https://github.com/shiroemons/sqlite-silt/blob/main/examples/README.md
[format-spec]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/format-spec.md
[http-api]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/query-spec.md#embedded-http-api-silt-serve
[license-apache]: https://github.com/shiroemons/sqlite-silt/blob/main/LICENSE-APACHE
[license-mit]: https://github.com/shiroemons/sqlite-silt/blob/main/LICENSE-MIT
[llms]: https://github.com/shiroemons/sqlite-silt/blob/main/llms.txt
[query-spec]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/query-spec.md
[releases]: https://github.com/shiroemons/sqlite-silt/releases
[roadmap]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/roadmap.md
[schema-guide]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/schema-guide.md
[schema-editor]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/schema-guide.md#let-your-editor-help
[sdk-android]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/android/README.md
[sdk-go]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/go/README.md
[sdk-instantsearch]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/instantsearch/README.md
[sdk-js]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/js/README.md
[sdk-ruby]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/ruby/README.md
[sdk-rust]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/rust/README.md
[sdk-swift]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/swift/README.md
[sdk-wasm]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/wasm/README.md
[search-log]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/search-log.md
[search-log-cloudflare]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/search-log-cloudflare.md
[security]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/security.md
[sql-api]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/deployment.md#direct-sqlite-sql-api
