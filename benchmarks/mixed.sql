.bail on
.timer off
SELECT silt_open('bench', 'mixed.silt');
CREATE TEMP TABLE cases(name TEXT PRIMARY KEY, request TEXT);
INSERT INTO cases VALUES
  ('browse', '{"q":"","limit":10}'),
  ('rating', '{"q":"","limit":10,"rating_facets":["rating"]}'),
  ('ratings', '{"q":"","limit":10,"rating_facets":["ratings"]}'),
  ('filtered_rating', '{"q":"color","limit":10,"rating_facets":["rating"]}'),
  ('plain', '{"q":"color","limit":10}'),
  ('synonym', '{"q":"color","limit":10,"disable_typo_tolerance_on_attributes":["sku"]}'),
  ('scoped', '{"q":"color","limit":10,"disable_typo_tolerance_on_attributes":["sku"],"filter":{"rating":[1,2]}}'),
  ('unsorted_ids', '{"q":"color","limit":10,"exclude":[1,2,3],"pin":[700]}'),
  ('kanji', '{"q":"\"鍋\"","advanced_syntax":true,"limit":10,"highlight":true,"attributes_to_highlight":["title"]}'),
  ('repeat', '{"q":"color color","limit":10,"highlight":true,"attributes_to_highlight":["title"],"attributes_to_snippet":["title:5"]}');

-- 初回の列読み込みとキャッシュ構築を計測から分離する。
SELECT name, json_extract(silt_search('bench', request), '$.total_hits') FROM cases;

-- 引数が定数として扱われないよう、JSON の意味を変えない末尾の空白を交互に付ける。
CREATE TEMP VIEW runs AS
WITH RECURSIVE iterations(n) AS (
  VALUES(1) UNION ALL SELECT n + 1 FROM iterations WHERE n < 2400
)
SELECT name, count(*) AS searches,
       sum(length(silt_search('bench', request || substr(' ', 1, n % 2)))) AS chars
FROM cases CROSS JOIN iterations GROUP BY name;

.timer on
SELECT * FROM runs WHERE name = 'browse';
SELECT * FROM runs WHERE name = 'rating';
SELECT * FROM runs WHERE name = 'ratings';
SELECT * FROM runs WHERE name = 'filtered_rating';
SELECT * FROM runs WHERE name = 'plain';
SELECT * FROM runs WHERE name = 'synonym';
SELECT * FROM runs WHERE name = 'scoped';
SELECT * FROM runs WHERE name = 'unsorted_ids';
SELECT * FROM runs WHERE name = 'kanji';
SELECT * FROM runs WHERE name = 'repeat';
.timer off
