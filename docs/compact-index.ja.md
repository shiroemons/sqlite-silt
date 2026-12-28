# 検索時に直接読める範囲で .silt を小さくする

既存の構築コマンドに `--compact` を追加するか、スキーマの最初のテーブルより前に `compact = true` を指定する。既定値は `false`。v0.25.0 以前の読み取り側は[新しいセクション](format-spec.md#compact-tables)を開けない。CLI、SQLite 拡張、組み込み先のエンジンを先に更新し、元データから別名で再構築する。旧版に戻す場合に備えて元の索引を残しておく。

## 何が大きいか

同じスキーマと入力を使い、平文で比較した。各行の検索機能、保存フィールド、精度は前後で同じ。公開データの件数とサイズは取得時期で変わる。

| データ | 文書数 | 従来 (B) | 軽量化後 (B) | 削減率 |
| --- | ---: | ---: | ---: | ---: |
| 合成商品 `1m` | 1,000,000 | 66,627,704 | 46,625,304 | 30.0% |
| [型番の途中一致](incremental-indexing-and-sku-infix.ja.md#実装後の測定) | 1,000,000 | 69,028,704 | 46,028,704 | 33.3% |
| [日本郵便の郵便番号](../examples/open-data/README.md) | 124,531 | 33,311,216 | 24,944,840 | 25.1% |
| [GeoNames 日本の地名](../examples/open-data/README.md) | 103,771 | 48,460,080 | 40,453,544 | 16.5% |

- 商品は数値列と文書長だけで 40,000,000 B あった。外部 ID を含め、列内の値がすべて収まる 1、2、4、8 バイトの幅を選んで 20,000,000 B になった。負数を含む `i64` は 8 バイトのまま。GeoNames では検索用の緯度・経度と並べ替え用の列がバイト単位で同一なら保存領域を共有する。
- 型番は 100 万語すべてが 1 文書だけに出現する。語ごとの転置リストの参照情報を 24 バイトから 8 バイトに縮めると 16,000,000 B 減る。残る 7,000,000 B は外部 ID と文書長で減った。途中一致の辞書はそのまま残る。
- 郵便番号は 322,771 語中 276,603 語、地名は 274,122 語中 218,918 語が 1 文書だけに出現した。短い転置リストの情報を 8 バイトに収め、はみ出した語だけ別表に 16 バイトを追加する。語 ID から直接引けて、転置リストが 4 GiB を超えても参照先を切り捨てない。

大きい列に負数や巨大な整数が多い場合や、すでに圧縮している保存文書が容量の大半を占める場合には効果が小さい。実際の索引は `silt inspect --verify` の `.info.sections` を大きい順に見ると、対象になる部分が分かる。

## 調査した方式と判断

- [Lucene 10.5.2 の転置リスト](https://lucene.apache.org/core/10_5_2/core/org/apache/lucene/codecs/lucene104/Lucene104PostingsFormat.html) は、出現文書が 1 件の語を特別扱いし、長い列と端数も別々に符号化する。Silt では転置リスト本体とスキップ用の上限スコアを維持した。[転置索引の圧縮手法のサーベイ](https://pages.di.unipi.it/rossano/assets/pdf/papers/CSUR21.pdf) にある PFor 系の「収まらない値を分ける」という考え方を、語の管理表に応用した。
- [Lucene の DocValues](https://lucene.apache.org/core/10_5_0/core/org/apache/lucene/codecs/lucene90/Lucene90DocValuesFormat.html) は数値の分布に応じて表現を選ぶ。[FastLanes（VLDB 2025）](https://duckdb.org/library/fastlanes/) は軽い符号化、列間の相関、必要な範囲だけを復元する方式を扱う。Silt では文書 ID から直接参照できる固定幅と、完全一致した座標列の共有を採用した。平文を `mmap` で開くときに列全体の復元や走査は発生しない。
- [Apache Parquet の ALP（2026 年 9 月）](https://parquet.apache.org/blog/2026/09/22/alp-adaptive-lossless-floating-point-encoding-in-apache-parquet/) は小数を整数に移し、例外を別に記録する可逆方式。重複のない浮動小数点列が大きい場合の候補にした。今回は座標の距離計算や並べ替えでの復元コストを増やさず、浮動小数点のビット列を維持した。

## 検索速度とメモリ

macOS arm64、Rust 1.100.1、`--release --locked` で v0.25.0 と変更後を比較した。合成商品 100 万件を平文のままマップし、3 条件の実行順を毎回入れ替えた。各検索を 10 回ずつウォームアップし、各区分を 1,200 回測定。表は 9 セットそれぞれの測定値の中央値。時間の単位は ms。

| 読み取り側とファイル | 開く時間 | 絞り込み p50 | 同 p99 | タイポ p50 | 同 p99 | 検索後の RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| v0.25.0・従来形式 | 0.094 | 1.188 | 1.682 | 0.614 | 0.954 | 32.03 |
| 変更後・従来形式 | 0.106 | 1.170 | 1.616 | 0.620 | 0.970 | 32.13 |
| 変更後・軽量形式 | 0.108 | 1.176 | 1.445 | 0.576 | 0.922 | 22.52 |

絞り込みは `まぐかっぷ 陶器` にカテゴリ・価格の条件と 3 ファセットを指定。タイポは `mabcook`、`まぐかっぶ`、`wh-1000mx5` の順に繰り返した。どちらも上位 20 件を取得した。

軽量形式は両区分で p50 と p99 が短くなった。開く時間は 0.014 ms 増えた。従来形式を変更後のエンジンで読むと、タイポ検索の p99 は 0.016 ms 長くなった。OS のページキャッシュは消していない。RSS はマッピングを含むプロセス全体の値で、Linux の匿名メモリ使用量とは比較できない。採点用にテキスト列あたり 512 B の表を持つ。CLI のバイナリは 16,400 B、SQLite 拡張は 16,512 B 増えた。

SQLite 拡張からの検索も 21 条件で比較した。表は代表例で、同じ接続で 1 回ウォームアップした後、`silt_search` の応答 JSON の長さを集計する SQL を実行した。SQLite CLI のタイマーが示すユーザー時間とシステム時間の和を検索回数で割り、実行順を交互に変えた 5 セットの中央値を示す。商品と型番は各 200 回、郵便番号と地名は各 750 回。上の表とは測定方法が異なる。

| 条件 | 従来 (ms/件) | 軽量化後 (ms/件) |
| --- | ---: | ---: |
| 商品を価格の降順で上位 10 件 | 1.7570 | 1.5520 |
| 商品 `財布`、評価で絞り込み、価格と評価の統計 | 1.8675 | 1.8065 |
| 型番 `00XM`、10,000 件一致 | 4.6544 | 4.5510 |
| 型番 `000`、3,700 件一致 | 1.3664 | 1.3730 |
| 郵便番号 `東京`、都道府県と市区町村の集計 | 0.0941 | 0.0940 |
| 地名 `駅`、東京駅付近から 5 km 以内 | 0.2829 | 0.2816 |
| 地名 `駅`、都道府県と分類の集計 | 0.2293 | 0.2328 |
| 地名 `"tokyo station"` のフレーズ一致 | 0.0148 | 0.0151 |

個別の検索には数 µs の増減がある。単一マシンの逐次実行で、実際のデータや同時実行時の性能を保証するものではない。

構築も旧版と軽量形式を交互に 3 回ずつ実行した。中央値で、100 万商品の構築時間は 3.935 秒から 3.911 秒、100 万型番は 1.255 秒から 1.226 秒になった。`/usr/bin/time -l` で計測した構築プロセスの最大 RSS の中央値は、商品で 1,355 MB から 1,315 MB、型番で 734 MB から 725 MB。商品の構築は `bench --iterations 1 --save-index` を使うため、最大 RSS は検索も含む。

4 データセットの従来形式は旧版の出力とバイト単位で一致した。8 ファイルは `inspect --verify` を通過し、21 条件すべてで旧版と変更後の両形式の CLI 応答が一致した。合成商品 1 万件の[参照エンジンとの比較](../crates/silt-builder/tests/differential_m3.rs)では、両形式についてヒット、順序、ファセット件数の一致とスコア差 `1e-5` 以内を検査する。

## 手元での比較

以下は合成商品用。どちらのファイルも同じデータで生成する。検索時間は構築と切り離して `--index` で交互に測る。旧版との比較には、従来形式の計測だけに旧版の CLI を使う。

```sh
cargo build --release --locked -p silt-cli
work=$(mktemp -d)
cli=target/release/silt
"$cli" bench --preset 1m --save-index "$work/plain.silt"
"$cli" bench --preset 1m --compact --save-index "$work/compact.silt"
"$cli" inspect --verify "$work/plain.silt" | jq '.info.sections | sort_by(-.len) | map({kind, len})'
"$cli" inspect --verify "$work/compact.silt" | jq '.info.sections | sort_by(-.len) | map({kind, len})'
"$cli" bench --index "$work/plain.silt" --iterations 1200
"$cli" bench --index "$work/compact.silt" --iterations 1200
```

郵便番号と地名は [公開データの例](../examples/open-data/README.md) の `japan_post.schema.toml`、`geonames_jp.schema.toml` をそれぞれ使い、`build --no-encrypt` で構築した。型番は次のスキーマで SQLite のクエリーから生成した。

```toml
ascii_infix = false

[source]
id_column = "id"
query = """
WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<999999)
SELECT i+1 AS id, printf('WH-%06dXM5',i) AS sku FROM n
"""

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "sku"
weight = 1.0
ascii_substring = true
```

実データでは、普段の `silt build` と、同じコマンドに `--compact` を加えたものを別の出力先で比較する。暗号化した場合は各索引の鍵を指定する。次の例は既定の鍵ファイルを使う場合。

```sh
silt build --source app.sqlite --config schema.toml --compact --out catalog-compact.silt
silt inspect --verify catalog-compact.silt --key-file catalog-compact.silt.key
```

`bench` の検索条件は合成商品向け。別のスキーマでは、実際の検索語、フィルター、ファセット、並べ替えを使い、結果全体、初回の検索時間、繰り返し実行時の p50 と p99、最大メモリを比較する。手順は[プロファイリングガイド](profiling.md#7-prove-that-a-change-helps)を参照。
