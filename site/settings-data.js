// 設定名、型、既定値、説明の順。ポリシーで値が異なる場合は末尾に strict-public の既定値を置く。
export const query = [
  {
    id: "typo", title: "タイプミスの許容",
    intro: "mabcook と入力しても MacBook が見つかります。例の true を false に変えて検索すると、誤字を許容しない場合と比べられます。",
    example: { q: "mabcook", typo_tolerance: true, attributes_to_retrieve: ["title"] },
    fields: [
      ["typo_tolerance", "真偽値・文字列", "true", "false で誤字の許容を停止します。min は一致するまで許容する誤字を段階的に増やし、strict は誤字の合計が最も少ない結果だけを残します。"],
      ["min_word_size_for_1_typo", "整数", "4", "誤字を1つ許す最短の語長です。検索ポリシーを使う場合は2文字以上を指定します。"],
      ["min_word_size_for_2_typos", "整数", "8", "誤字を2つ許す最短の語長です。検索ポリシーを使う場合は3文字以上を指定します。"],
      ["disable_typo_tolerance_on_attributes", "文字列の配列", "[]", "誤字を許さない検索対象の列を指定します。型番だけを厳密に扱いたい場合に使います。"],
    ],
  },
  {
    id: "matching", title: "検索語と一致条件",
    intro: "複数の語をすべて含めるか、一部だけでも候補にするかを選べます。match_all_terms を false にすると候補が広がります。",
    example: { q: "陶器 マグカップ", match_all_terms: true, attributes_to_retrieve: ["title"] },
    fields: [
      ["q", "文字列", '""', "検索する言葉です。空文字なら言葉で絞らずに一覧を取得できます。ポリシーで空検索を禁止することもできます。"],
      ["match_all_terms", "真偽値", "false", "true は必須の語をすべて含む AND 検索です。通常はどれか1つに一致すれば候補になります。"],
      ["query_type", "文字列", "prefixLast", "前方一致を最後の語だけに許す prefixLast、全語に許す prefixAll、無効にする prefixNone を選びます。漢字の語中一致などは別の設定です。"],
      ["restrict_searchable_attributes", "文字列の配列", "全テキスト列", "検索とスコア計算に使う列を絞ります。商品名だけで検索する場合は [\"title\"] を指定します。"],
      ["advanced_syntax", "真偽値", "false", "true で二重引用符によるフレーズ検索と、-語 による除外を使えます。語順を確実に扱うには索引で store_positions を有効にします。"],
    ],
  },
  {
    id: "fallback", title: "検索結果がないとき",
    intro: "全語に一致する候補がないとき、どの語から条件を緩めるかを決めます。例では末尾の「限定」から外します。",
    example: { q: "マグカップ 限定", remove_words_if_no_results: "lastWords", attributes_to_retrieve: ["title"] },
    fields: [
      ["remove_words_if_no_results", "文字列", "指定なし", "lastWords は末尾、firstWords は先頭から順に語を外し、allOptional は全語を任意にします。none も最初に全語一致を求めますが、条件を緩めません。"],
      ["optional_words", "文字列の配列", "[]", "一致しなくてもよい語を指定します。この配列に語を入れると、残りの語はすべて必須になります。"],
    ],
  },
  {
    id: "languages", title: "同義語と言語処理", places: true,
    intro: "地名の索引では「くうこう」から「空港」に検索を広げます。enable_synonyms を切り替えると、別名だけで見つかる結果と比較できます。",
    example: { q: "くうこう", enable_synonyms: true, attributes_to_retrieve: ["name_ja"] },
    fields: [
      ["enable_synonyms", "真偽値", "true", "索引に登録した同義語へ検索を広げます。元の語に一致する候補を優先します。"],
      ["remove_stop_words", "真偽値・言語指定", "false", "the や日本語の助詞などを取り除きます。true または言語の配列やカンマ区切りの文字列を渡します。引用したフレーズは対象外です。"],
      ["ignore_plurals", "真偽値・言語指定", "false", "英語の単数・複数や、日本語の「サーバー」と「サーバ」などの表記ゆれを吸収します。言語の配列やカンマ区切りでも指定できます。"],
      ["query_languages", "文字列の配列", '["en", "ja"]', "上の言語処理を true にしたときに使う言語です。空配列なら英語と日本語の両方が対象です。"],
    ],
  },
  {
    id: "filter", title: "絞り込み",
    intro: "分類で絞る列はファセット、価格の範囲で絞る列は数値フィールドとして索引に登録します。例では上限の 3000 を 4000 に変えてみてください。",
    example: { q: "カップ", filter: { price_yen: { lte: 3000 } }, attributes_to_retrieve: ["title", "price_yen"] },
    fields: [
      ["filter", "オブジェクト", "{}", "種別などの分類は値の配列、価格や標高は gte（以上）、gt（超）、lte（以下）、lt（未満）、ne（除外）で指定します。複数の列は AND で結びます。"],
      ["filters", "文字列", "指定なし", "price_yen < 5000 AND NOT brand_id:3 のように比較、AND、OR、NOT と括弧を使えます。"],
      ["filter_expr", "オブジェクト", "指定なし", "条件を構造化して渡せます。例は {\"op\":\"facet\",\"field\":\"category_id\",\"value\":10}。併用した filter と filters の条件もすべて適用します。"],
    ],
  },
  {
    id: "sort", title: "並び順と関連度",
    intro: "関連度の高い商品を残してから価格順に並べます。asc を desc に変えると、高い順になります。",
    example: { q: "カップ", sort: ["price_yen:asc"], relevancy_strictness: 20, attributes_to_retrieve: ["title", "price_yen"] },
    fields: [
      ["sort", "配列", "[]", "価格や標高などの数値列、_score、_geo に :asc（昇順）か :desc（降順）を付けます。並べ替えを指定しない場合はスコア順で、基準座標があれば距離順です。"],
      ["relevancy_strictness", "整数", "指定なし", "先頭の並び替え条件が数値列のとき、最高のテキストスコアに対する最低割合を 0〜100 で指定します。100 は最高点だけを残します。"],
    ],
  },
  {
    id: "boost", title: "スコアの加点",
    intro: "販売数や利用者の好みを順位に反映します。候補を除外せずに、条件に合う商品を上位に出したい場合に使います。",
    example: { q: "マグカップ", boost: { sales_30d: 0.5 }, affinity: { "brand_id:1": 2 }, explain: true, attributes_to_retrieve: ["title"] },
    fields: [
      ["boost", "オブジェクト", "{}", "数値フィールド名と重みを組にします。加点の前に値をどう変換するかは索引の boost_norm で決めます。"],
      ["affinity", "オブジェクト", "{}", "「列名:値」をキーに、好みのブランドなどに与える加点を指定します。"],
      ["optional_filters", "配列", "[]", '一致した条件にだけ加点します。例は [{"filters":[{"field":"brand_id","value":1,"score":2}]}] です。'],
      ["sum_or_filters_scores", "真偽値", "false", "同じ OR グループで複数の条件に一致したとき、既定では最大の加点だけを使います。true なら合計します。"],
    ],
  },
  {
    id: "groups", title: "重複排除と多様性",
    intro: "同じブランドの商品をまとめたり、先頭の数件だけに偏りが出ないようにしたりできます。",
    example: { q: "ワイヤレス", attribute_for_distinct: "brand_id", distinct: true, attributes_to_retrieve: ["title", "brand_name"] },
    fields: [
      ["distinct", "真偽値・整数・オブジェクト", "無効", "true は各グループの先頭1件、整数はその件数まで残します。field と max_per_group の組でも指定できます。総件数と集計も重複排除後の値です。"],
      ["attribute_for_distinct", "文字列", "索引の指定", "グループの単位になるファセットまたは数値列です。検索時の値が索引の設定を上書きします。"],
      ["diversity", "オブジェクト", "指定なし", '先頭の範囲だけで同一グループの件数を制限します。例は {"field":"brand_id","window":5,"max_per_window":2} です。'],
    ],
  },
  {
    id: "merchandising", title: "固定表示・除外・ルール",
    intro: "外部 ID を使って特定の商品を先頭に置いたり、一覧から外したりできます。例ではチタン製のマグカップを固定します。",
    example: { q: "カップ", pin: [104], exclude: [111], attributes_to_retrieve: ["title"] },
    fields: [
      ["pin", "整数の配列", "[]", "検索結果の上部に固定する外部 ID を、表示したい順に並べます。"],
      ["exclude", "整数の配列", "[]", "結果から除く外部 ID です。pin と重なった場合は除外が優先されます。"],
      ["pin_ignore_filters", "真偽値", "false", "true なら固定した項目が絞り込みの条件を満たさなくても表示します。exclude は引き続き有効です。"],
      ["enable_rules", "真偽値", "true", "索引に登録した順位調整や除外のルールを適用します。"],
      ["rule_contexts", "文字列の配列", "[]", "キャンペーン名などの識別子を指定し、同じ contexts を持つルールを有効にします。"],
    ],
  },
  {
    id: "pagination", title: "取得件数とページ送り",
    intro: "表示する件数と読み飛ばす件数を指定します。例の offset を 0、2、4 と変えると2件ずつ読み進められます。",
    example: { q: "", limit: 2, offset: 0, attributes_to_retrieve: ["title"] },
    fields: [
      ["limit", "整数", "20", "1ページの表示件数です。0 なら一覧を受け取らずに検索件数やファセットを集計できます。ポリシーの max_limit が上限です。"],
      ["offset", "整数", "0", "先頭から読み飛ばす件数です。ポリシーを使う場合は offset と limit の合計にも上限があります。"],
      ["candidate_limit", "整数", "500", "再順位付けとページ送りの対象になる候補数です。最後のページの offset + limit 以上を全ページで使います。0 は無制限で、ポリシーで制限される場合があります。"],
    ],
  },
  {
    id: "facets", title: "ファセットと数値集計", places: true,
    intro: "絞り込み候補の件数や標高の統計を取得します。下のレスポンスを開くと、分類ごとの件数と数値の集計を確認できます。",
    example: { q: "", facets: ["category"], facet_stats: ["elevation_m"], facet_limit: 4, limit: 0 },
    fields: [
      ["facets", "文字列の配列", "[]", "分類ごとに一致件数を数えます。ファセットとして登録した列を指定します。"],
      ["facet_limit", "整数", "20", "ファセットごとに返す値の最大数です。絞り込みと並べ替えの後で適用されます。"],
      ["facet_query", "文字列", "指定なし", "集計する値の名前を部分一致で絞ります。検索結果自体は絞り込みません。"],
      ["sort_facet_values_by", "文字列", "count", "count は件数の多い順、alpha は値の辞書順です。"],
      ["facet_stats", "文字列の配列", "[]", "価格や標高の最小値、最大値、平均、合計を集計します。[\"*\"] で利用者が定義したすべての数値フィールドを指定できます。"],
      ["rating_facets", "配列", "[]", '評価値が各段階以上の件数を数えます。例は [{"field":"rating","max":5}]。max の既定値は5、上限は20です。'],
    ],
  },
  {
    id: "highlight", title: "表示項目とハイライト",
    intro: "結果に含める列と、一致した部分を強調する列を選びます。下のレスポンスで fields と highlights を比較できます。",
    example: { q: "カップ", attributes_to_retrieve: ["title", "price_yen"], highlight: true, attributes_to_highlight: ["title"] },
    fields: [
      ["attributes_to_retrieve", "文字列の配列", "指定なし", "索引に保存した列のうち、結果に含める列です。[\"*\"] はすべて、[\"*\", \"-description\"] は説明文以外を返します。"],
      ["highlight", "真偽値", "false", "true で一致箇所を印付きで highlights と highlight_result に返します。"],
      ["attributes_to_highlight", "文字列の配列", "取得対象の列", "強調する列です。ドット区切りのパスや * と -列名 も使えます。"],
      ["highlight_pre_tag", "文字列", "<em>", "一致箇所の前に挿入する文字列です。検索ポリシーが許す場合は64バイトまで指定できます。"],
      ["highlight_post_tag", "文字列", "</em>", "一致箇所の後ろに付けます。開始タグと対応させます。"],
      ["attributes_to_snippet", "文字列の配列", "指定なし", "一致箇所の前後を抜粋します。description:20 は説明文から20語を取り出します。長さを省くと10語です。"],
      ["snippet_ellipsis_text", "文字列", "…", "抜粋で省略した前後の境界に表示する文字列です。"],
    ],
  },
  {
    id: "geo", title: "現在地と範囲検索", places: true,
    intro: "東京駅の座標を中心に、半径5 km 以内の地名を近い順に探します。位置情報は端末から取得せず、例の座標を使います。",
    example: { q: "", around_lat_lng: "35.6812, 139.7671", around_radius: 5000, attributes_to_retrieve: ["name_ja"] },
    fields: [
      ["around_lat_lng", "文字列・オブジェクト", "指定なし", "緯度と経度をカンマ区切り、または lat と lng の組で指定します。距離順の基準になり、索引には fields.geo が必要です。"],
      ["around_radius", "整数・all", "指定なし", "半径をメートル単位で指定します。all なら距離で除外しません。"],
      ["around_precision", "整数・配列", "1 m", "距離順で同じ距離として扱う刻み幅です。1以上の整数、または距離帯ごとの from と value の配列を使えます。"],
      ["minimum_around_radius", "整数", "指定なし", "半径を明示しないときの最小半径です。件数が足りない場合は検索範囲を広げます。"],
      ["inside_bounding_box", "配列", "[]", "対角の2点を [緯度1, 経度1, 緯度2, 経度2] で表した矩形の配列です。どれかの内側にある結果を残し、半径より優先します。"],
      ["inside_polygon", "配列", "[]", "3頂点以上の緯度、経度を交互に並べた多角形の配列です。どれかの内側または境界上にある結果を残します。"],
    ],
  },
  {
    id: "explain", title: "順位の理由と検索ログ",
    intro: "結果がなぜその順番になったかを調べます。レスポンスの各ヒットにある explain を開発時の順位調整に使えます。",
    example: { q: "マグカップ", explain: true, get_ranking_info: true, limit: 1, attributes_to_retrieve: ["title"] },
    fields: [
      ["explain", "真偽値", "false", "一致の種類やスコアの内訳を各ヒットに追加します。"],
      ["get_ranking_info", "真偽値", "false", "各ヒットに順位に関する診断情報を追加します。"],
      ["click_analytics", "真偽値", "false", "検索とクリックを対応させるための query_id を生成します。"],
      ["log_record", "真偽値", "false", "検索内容を表す log_record をレスポンスに含めます。保存先は呼び出し側で用意します。"],
    ],
  },
];

export const defaultKeys = new Set([
  "limit", "candidate_limit", "facet_limit", "sort_facet_values_by",
  "attributes_to_retrieve", "highlight", "attributes_to_highlight", "attributes_to_snippet",
  "match_all_terms", "query_type", "remove_words_if_no_results",
  "typo_tolerance", "min_word_size_for_1_typo", "min_word_size_for_2_typos", "disable_typo_tolerance_on_attributes",
  "remove_stop_words", "ignore_plurals", "query_languages",
  "boost", "relevancy_strictness", "distinct",
]);

export const schema = [
  {
    id: "defaults", title: "検索の既定値",
    intro: "毎回同じ条件を使うなら、schema.toml の [search] に書きます。検索時に明示した値が優先されます。上限を強制するには検索ポリシーを使います。",
    example: `[search]
limit = 24
highlight = true
attributes_to_retrieve = ["title", "price_yen"]`,
    fields: [
      ["search", "テーブル", "Silt の既定値", "下の項目を指定できます。値は項目ごとに置き換わります。たとえば検索時に boost を渡すと、索引に設定した boost との合算は行いません。distinct は真偽値か整数で指定します。"],
    ],
  },
  {
    id: "source", title: "データの読み込み",
    intro: "商品データの id を検索結果の外部 ID として使う例です。SQLite から取り込む場合は、取得する行と列を SELECT 文で指定します。",
    example: `[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"`,
    fields: [
      ["source.id_column", "文字列", "必須", "一意の整数 ID を持つ列です。SQLite 以外では _row を指定すると行番号を1から割り当てます。"],
      ["source.query", "文字列", "SQLite で必須", "SQLite のデータ取得に使う SELECT 文です。例は SELECT id, title FROM items です。"],
      ["source.delimiter", "文字列", "拡張子から判定", "CSV や TSV の区切り文字を上書きします。"],
      ["source.sheet", "文字列", "最初のシート", "Excel や ODS から読み込むシート名です。"],
      ["tokenizer.preset", "文字列", "必須", "ja_en_default を指定します。全角・半角やひらがな・カタカナを正規化し、型番と日本語を扱います。"],
    ],
  },
  {
    id: "text", title: "検索対象と表示用の列",
    intro: "検索対象ごとに [[fields.text]] を1つずつ定義します。検索に使わない価格なども、表示用に保存できます。",
    example: `[fields]
stored = ["price_yen"]

[[fields.text]]
name = "title"
weight = 3.0
store = true`,
    fields: [
      ["fields.text.name", "文字列", "必須", "全文検索する列の名前です。テキスト列を少なくとも1つ定義します。"],
      ["fields.text.weight", "数値", "必須", "一致したときの重みです。商品名を 3.0、説明文を 1.0 とすれば商品名を重視できます。0 はスコアに寄与しません。"],
      ["fields.text.store", "真偽値", "false", "列の値を保存し、検索結果の取得や強調表示に使えるようにします。"],
      ["fields.text.ascii_substring", "真偽値", "false", "型番などの正規化された英数字の語の中から、連続する3文字以上を探します。ascii_infix と独立した列単位の設定です。"],
      ["fields.stored", "文字列の配列", "[]", "表示用に保存する列を列挙します。検索時に attributes_to_retrieve で必要な列を選びます。"],
    ],
  },
  {
    id: "numeric", title: "分類と数値フィールド",
    intro: "ブランドのように値ごとの件数を数えたい列は facet、価格のように範囲指定や並べ替えに使う列は fast に登録します。",
    example: `[[fields.facet]]
name = "brand_id"
type = "u32"

[[fields.fast]]
name = "price_yen"
type = "i64"`,
    fields: [
      ["fields.facet.name", "文字列", "定義時に必須", "分類に使う列です。検索条件の filter や facets で名前を指定します。"],
      ["fields.facet.type", "文字列", "定義時に必須", "u32、i64、string と、それぞれの配列型 u32[]、i64[]、string[] を使えます。"],
      ["fields.fast.name", "文字列", "定義時に必須", "価格や標高など、範囲検索、数値集計、並べ替え、加点に使う列です。"],
      ["fields.fast.type", "文字列", "定義時に必須", "整数の u32、i64、浮動小数点数の f32、f64 を使えます。"],
      ["fields.fast.boost_norm", "文字列", "log1p", "boost による加点で大きな値の影響を抑える log1p と、値をそのまま扱う linear を選べます。"],
      ["attribute_for_distinct", "文字列", "指定なし", "distinct でまとめる列です。テーブルの外側に、ファセットまたは数値フィールドの名前を書きます。"],
    ],
  },
  {
    id: "partial", title: "部分一致と語順",
    intro: "語の途中から見つけるための索引を選べます。不要なものを無効にするとファイルを小さくできます。最初のテーブルより前に記述します。",
    example: `kana_infix = true
ascii_infix = true
kanji_infix = true
store_positions = true`,
    fields: [
      ["kana_infix", "真偽値", "true", "「カップ」で「マグカップ」を探すように、カナの複合語の途中から一致させます。"],
      ["ascii_infix", "真偽値", "true", "book で MacBook を探すように、英数字の語の途中から一致させます。任意の連続部分には fields.text.ascii_substring を使います。"],
      ["kanji_infix", "真偽値", "true", "「美術館」で「国立美術館」を探すように、3文字以上の漢字を複合語の途中から一致させます。2文字の漢字は無効でも一致します。"],
      ["store_positions", "真偽値", "false", "単語の位置を記録します。フレーズ検索を高速化し、複数の語からなる同義語にも使います。ファイルのサイズは増えます。"],
    ],
  },
  {
    id: "ranking", title: "スコア計算と同義語",
    intro: "BM25 のスコア計算と同義語の展開を設定します。例では「ノートパソコン」で MacBook を検索できるようにします。",
    example: `[ranking]
bm25_k1 = 1.2
bm25_b = 0.75

[synonyms]
"ノートパソコン" = ["macbook"]`,
    fields: [
      ["ranking.bm25_k1", "数値", "1.2", "同じ語の出現回数が増えたときの加点を調整します。範囲は 0〜10 で、0 では出現回数による差がなくなります。"],
      ["ranking.bm25_b", "数値", "0.75", "列の文章の長さをどれだけ考慮するかを 0〜1 で指定します。0 は長さによる補正を行いません。"],
      ["synonyms", "テーブル", "{}", "左の語から右の語への片方向の展開です。逆にも探すなら逆向きの定義を追加します。複数語の同義語には store_positions = true が必要です。"],
    ],
  },
  {
    id: "hierarchy", title: "階層と分類の表示順",
    intro: "地名の地方、都道府県、種別を階層化する例です。area.lvl0、area.lvl1 のように階層ごとのファセットが作られます。",
    example: `[[fields.hierarchical]]
name = "area"
columns = ["region", "prefecture", "category"]
separator = " > "`,
    fields: [
      ["fields.hierarchical.name", "文字列", "定義時に必須", "各階層の名前に使う接頭辞です。"],
      ["fields.hierarchical.columns", "文字列の配列", "[]", "上位から順に列を並べます。1列にパスを持つ場合は代わりに source を使います。"],
      ["fields.hierarchical.source", "文字列", "指定なし", "区切り文字入りのパス、またはパスの配列を持つ列です。columns と同時には指定しません。"],
      ["fields.hierarchical.separator", "文字列", '" > "', "ファセット値の階層をつなぐ文字列です。"],
      ["fields.hierarchical.source_separator", "文字列", "separator と同じ", "入力列のパスを分ける文字列です。"],
      ["fields.hierarchical.max_depth", "整数", "列数または4", "階層の深さは 1〜16 です。省略時は columns の列数、source を使う場合は4です。"],
      ["fields.hierarchical.store", "真偽値", "false", "各階層の値を検索結果に返せるように保存します。"],
      ["rendering_content.facetOrdering", "テーブル", "指定なし", "InstantSearch の表示順を指定します。facets.order に分類名を、values の各列に order と sortRemainingBy（count または alpha）を設定できます。"],
    ],
  },
  {
    id: "coordinates", title: "位置情報の登録",
    intro: "距離順の並べ替えや範囲検索をするには、緯度・経度を索引に取り込みます。",
    example: `[fields.geo]
lat = "latitude"
lng = "longitude"
store = true`,
    fields: [
      ["fields.geo.lat", "文字列", "指定なし", "緯度の列名です。経度と対で指定します。lat_column という別名も使えます。"],
      ["fields.geo.lng", "文字列", "指定なし", "経度の列名です。lng_column という別名も使えます。"],
      ["fields.geo.source", "文字列", "_geoloc", "1列に座標を持つ場合の列名です。lat と lng を持つオブジェクト、または緯度と経度をカンマで区切った文字列を使います。"],
      ["fields.geo.store", "真偽値", "false", "検索結果に _geoloc として返せるように座標を保存します。"],
    ],
  },
  {
    id: "rules", title: "順位調整のルール",
    intro: "条件に合う検索で特定の商品を優先したり、除外したりします。例では「マグカップ」を含む検索で ID 104 のスコアを上げます。",
    example: `[[rules]]
id = "mug"
when_query_contains = "マグカップ"
external_ids = [104]
action = { boost = 2.0 }`,
    fields: [
      ["rules.id", "文字列", "自動採番", "レスポンスの applied_rules で確認する識別子です。省略時は rule-0、rule-1 のように割り当てます。"],
      ["rules.when_query_contains", "文字列", "全検索", "この言葉を含む検索でルールを適用します。"],
      ["rules.external_ids", "整数の配列", "[]", "操作対象の外部 ID です。"],
      ["rules.action", "文字列・テーブル", "none", "boost で加点、demote で減点、exclude で除外します。none は順位を変えません。"],
      ["rules.contexts", "文字列の配列", "[]", "検索時の rule_contexts と共通の値がある場合に適用します。空なら制限しません。"],
      ["rules.user_data", "任意", "指定なし", "ルールに一致したとき、バナー情報などを user_data として返します。"],
    ],
  },
  {
    id: "size", title: "索引ファイルのサイズ",
    intro: "ファイルサイズと読み取り側のバージョンを確認して選びます。最初のテーブルより前に記述します。",
    example: `compact = true
compress_stored = true`,
    fields: [
      ["compact", "真偽値", "false", "語の管理表や整数列を短い固定幅で保存します。v0.25.0 以前の読み取り側は開けないため、先に更新してください。"],
      ["compress_stored", "真偽値", "true", "表示用に保存する列を圧縮します。v0.7.1 以前でも開く必要があれば false にします。"],
    ],
  },
];

export const policy = [
  {
    id: "access", title: "公開範囲とプリセット",
    intro: "strict-public では、公開する列を明示します。例の allowed_attributes を空の配列にすると、title の取得が拒否されます。",
    example: { preset: "strict-public", allowed_attributes: ["title"] },
    request: { q: "カップ", attributes_to_retrieve: ["title"] },
    fields: [
      ["preset", "文字列", "default", "default または strict-public を選び、個別の制限を上書きします。ここではポリシーを JSON で指定した場合の値を示します。"],
      ["allowed_attributes", "文字列の配列", "全列", "取得や絞り込みなどで使用できる列を列挙します。空配列はすべての列を禁止します。strict-public ではこの列リストか、全列の明示的な許可が必要です。"],
      ["allow_all_attributes", "真偽値", "指定なし", "全列を公開してよい場合に true を指定します。allowed_attributes と同時に true は指定できません。"],
      ["allowed_query_attributes", "文字列の配列", "追加なし", "allowed_attributes に加えて、取得せずに並べ替えなどで使える列を指定します。値の推測は可能なため、秘密情報には使えません。"],
    ],
  },
  {
    id: "limits", title: "取得件数の上限",
    intro: "検索側が要求する3件を返せるか確認します。max_limit を 2 に変えると、指定した件数が上限を超えてエラーになります。",
    example: { max_limit: 3, max_offset: 20 },
    request: { q: "カップ", limit: 3, attributes_to_retrieve: ["title"] },
    fields: [
      ["max_limit", "整数", 100, "1回の検索で指定できる limit の上限です。省略時の既定値は上限に合わせて調整されます。", 50],
      ["max_offset", "整数", 1000, "先頭から読み飛ばせる件数の上限です。", 500],
      ["max_total_window", "整数", 1000, "offset + limit の上限です。省略時は指定した max_offset に連動し、少なくとも max_limit になります。", 500],
      ["max_candidate_limit", "整数", 2000, "候補数の上限です。省略時は max_total_window を下回らないように調整されます。", 1000],
    ],
  },
  {
    id: "permissions", title: "検索語と機能の制限",
    intro: "空の検索語や順位の説明を許可するかを指定します。allow_empty_query を false に変えると一覧取得が拒否されます。",
    example: { allow_empty_query: true, allow_explain: false },
    request: { q: "", limit: 2, attributes_to_retrieve: ["title"] },
    fields: [
      ["max_query_bytes", "整数", 1024, "q と facet_query のバイト数の上限です。日本語は1文字が複数バイトになります。", 256],
      ["max_query_tokens", "整数", 32, "検索する語の数と optional_words の要素数の上限です。", 16],
      ["allow_empty_query", "真偽値", true, "検索語が空の場合や、除外語しかない検索を許可します。", false],
      ["allow_explain", "真偽値", true, "explain と get_ranking_info による診断情報の取得を許可します。", false],
      ["allow_custom_highlight_tags", "真偽値", true, "強調表示に使う開始タグと終了タグの変更を許可します。", false],
    ],
  },
  {
    id: "facet-limits", title: "集計と絞り込みの上限",
    intro: "集計できる分類の数と、各分類の値を何件まで返すかは別々に設定できます。",
    example: { max_facets: 1, max_facet_limit: 3 },
    request: { q: "カップ", facets: ["brand_id"], facet_limit: 3, limit: 0 },
    fields: [
      ["max_facet_limit", "整数", 100, "分類ごとに返す値の数です。通常の検索では明示した facet_limit が上限を超えると拒否されます。", 50],
      ["max_facets", "整数", 20, "facets、facet_stats、rating_facets のそれぞれで指定できる項目数です。* は展開後の列数で数えます。", 10],
      ["max_filters", "整数", 32, "filter、optional_filters、rule_contexts のそれぞれで指定できる要素数です。", 16],
      ["max_filter_values", "整数", 128, "filter の1列に渡せる値の数です。filters と filter_expr の数値比較の合計にも適用します。", 64],
      ["max_polygon_vertices", "整数", 1024, "inside_polygon に指定した多角形の頂点数の合計です。", 256],
    ],
  },
  {
    id: "ranking-limits", title: "順位操作の上限",
    intro: "固定や除外の対象件数、並べ替えや加点に使える条件数を制限します。",
    example: { max_pin_ids: 1, max_sorts: 1 },
    request: { q: "カップ", pin: [104], attributes_to_retrieve: ["title"] },
    fields: [
      ["max_pin_ids", "整数", 100, "先頭に固定する外部 ID の最大数です。", 20],
      ["max_exclude_ids", "整数", 100, "検索結果から除外する外部 ID の最大数です。", 50],
      ["max_sorts", "整数", 8, "sort で指定できる並べ替え条件の数です。", 4],
      ["max_boosts", "整数", 128, "boost と affinity の項目数、optional_filters の条件数の合計です。", 32],
    ],
  },
];
