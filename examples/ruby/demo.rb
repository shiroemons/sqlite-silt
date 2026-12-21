# frozen_string_literal: true

# Runnable Ruby (`sqlite3` gem) + native Silt SQLite extension (`libsilt.{dylib,so}`) example.
#
# Prerequisites:
#   gem install sqlite3
#   cargo build -p silt-sqlite -p silt-cli
#
# Run:
#   just example-ruby
# or:
#   ruby examples/ruby/demo.rb

require "json"
require "open3"
require "tmpdir"

begin
  require "sqlite3"
rescue LoadError
  warn "Missing `sqlite3` gem. Install it with: gem install sqlite3"
  exit 1
end

require_relative "../../sdks/ruby/lib/silt"

repo_root = File.expand_path("../..", __dir__)
silt_bin = %w[release debug]
  .map { |p| File.join(repo_root, "target", p, "silt") }
  .find { |p| File.executable?(p) }

abort "silt CLI not found. Run `cargo build -p silt-cli -p silt-sqlite` first." unless silt_bin

schema_path = File.join(repo_root, "docker", "examples", "schema.toml")
jsonl_path = File.join(repo_root, "examples", "data", "catalog.jsonl")
items = File.readlines(jsonl_path, chomp: true).reject(&:empty?).map { |line| JSON.parse(line) }

Dir.mktmpdir("silt-ruby-example-") do |tmp_dir|
  db_path = File.join(tmp_dir, "app.sqlite")
  index_path = File.join(tmp_dir, "catalog.silt")

  db = SQLite3::Database.new(db_path)
  db.results_as_hash = true
  db.execute <<~SQL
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
  SQL

  items.each do |it|
    db.execute(
      "INSERT INTO items VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
      [
        it["id"], it["title"], it["brand_name"], it["description"],
        it["category_id"], it["brand_id"], it["price_yen"], it["sales_30d"],
        it["stock"], it["is_deleted"]
      ]
    )
  end

  _out, err, status = Open3.capture3(
    silt_bin, "build", "--no-encrypt", "--config", schema_path, "--source", db_path, "--out", index_path
  )
  abort "silt build failed: #{err}" unless status.success?

  silt = Silt.load(db)
  opened = silt.open("catalog", index_path)
  puts "Opened native libsilt v#{opened[:extension_version]} | docs=#{opened[:doc_count]} terms=#{opened[:term_count]}"

  res = silt.search("catalog", q: "まぐかっぷ", facets: %w[category_id], limit: 10)
  puts "\n=== 1. Japanese kana folding + facets: total_hits=#{res[:total_hits]} ==="
  res[:hits].each do |hit|
    puts format("  doc_id=%d score=%.4f", hit[:external_id], hit[:score])
  end

  puts "\n=== 2. Hybrid live-stock JOIN (stock > 0) ==="
  rows = silt.query_join(
    "catalog",
    <<~SQL,
      SELECT h.rank, i.id, i.title, i.brand_name, i.price_yen, i.stock, h.score
      FROM silt_hits(?, ?) AS h
      JOIN items AS i ON i.id = h.doc_id
      WHERE i.stock > ? AND i.is_deleted = 0
      ORDER BY h.rank ASC
    SQL
    params: [0],
    q: "まぐかっぷ",
    limit: 20
  )
  rows.each do |row|
    puts format(
      "  #%d [id=%d] %s (%s) ¥%d | stock=%d | score=%.4f",
      row["rank"], row["id"], row["title"], row["brand_name"],
      row["price_yen"], row["stock"], row["score"]
    )
  end

  silt.close("catalog")
  db.close
end
