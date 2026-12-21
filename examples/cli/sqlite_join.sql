-- Direct sqlite3 CLI example using the Silt loadable extension.
--
-- Usage (after `cargo build -p silt-sqlite` and `just example-wasm-node` or `silt build`):
--   sqlite3 examples/wasm/data/app.sqlite < examples/cli/sqlite_join.sql
-- (Adjust the extension path to libsilt.so on Linux or libsilt.dylib on macOS.)

.headers on
.mode column
.load target/debug/libsilt sqlite3_silt_init

SELECT silt_open('catalog', 'examples/wasm/data/catalog.silt') AS open_status;

-- Hybrid live-stock JOIN: excludes out-of-stock item 101 without rebuilding catalog.silt
SELECT
  h.rank,
  i.id,
  i.title,
  i.brand_name,
  i.price_yen,
  i.stock,
  ROUND(h.score, 4) AS score
FROM silt_hits('catalog', '{"q":"まぐかっぷ","limit":20}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0 AND i.is_deleted = 0
ORDER BY h.rank ASC
LIMIT 10;

SELECT silt_close('catalog') AS closed;
