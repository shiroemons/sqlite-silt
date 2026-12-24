# frozen_string_literal: true

require "minitest/autorun"
require "json"
require_relative "../lib/silt"

class MockSQLiteDB
  attr_reader :loaded, :queries

  def initialize
    @loaded = []
    @queries = []
    @extension_enabled = false
  end

  def enable_load_extension(flag)
    @extension_enabled = flag
  end

  def load_extension(path, entry_point = nil)
    raise "load_extension not enabled" unless @extension_enabled

    @loaded << [path, entry_point]
  end

  def get_first_value(sql, binds = [])
    @queries << [sql, binds]
    case sql
    when /silt_open/
      JSON.generate(status: "ok", alias: binds[0], doc_count: 3, term_count: 17, extension_version: "0.1.0")
    when /silt_reload/
      JSON.generate(status: "reloaded", alias: binds[0], doc_count: 4, term_count: 21, extension_version: "0.1.0")
    when /silt_info/
      JSON.generate(alias: binds[0], extension_version: "0.1.0", info: { doc_count: 3 })
    when /silt_close/
      1
    when /silt_search/
      parsed = JSON.parse(binds[1])
      raise "missing q" unless parsed["q"] == "まぐかっぷ"

      JSON.generate(
        hits: [{ doc_id: 1, external_id: 102, score: 0.91, pinned: false }],
        total_hits: 1,
        facets: { category_id: [{ value: 10, count: 1 }] }
      )
    else
      raise "unexpected scalar SQL: #{sql}"
    end
  end

  def execute(sql, binds = [])
    @queries << [sql, binds]
    [
      [1, 102, 0.91, 0],
      [2, 104, 0.85, 1]
    ]
  end
end

class SiltRubyTest < Minitest::Test
  def test_resolve_library_path_finds_local_build
    path = Silt.resolve_library_path
    assert File.file?(path), "expected library file at #{path}"
    assert_includes path, "libsilt"
  end

  def test_load_and_client_lifecycle
    db = MockSQLiteDB.new
    client = Silt.load(db)

    assert_equal 1, db.loaded.size
    assert_equal Silt::ENTRY_POINT, db.loaded[0][1]

    opened = client.open("catalog", "/data/catalog.silt")
    assert_equal "ok", opened[:status]
    assert_equal 3, opened[:doc_count]

    info = client.info("catalog")
    assert_equal "catalog", info[:alias]

    res = client.search(
      "catalog",
      q: "まぐかっぷ",
      filter: { category_id: [10], price_yen: { gte: 500, lte: 5000 } },
      facets: ["brand_id"],
      limit: 20
    )
    assert_equal 1, res[:total_hits]
    assert_equal 102, res[:hits][0][:external_id]

    hits = client.hits("catalog", q: "まぐかっぷ", limit: 10)
    assert_equal 2, hits.size
    assert_equal 102, hits[0][:doc_id]
    assert_equal false, hits[0][:pinned]
    assert_equal true, hits[1][:pinned]

    reloaded = client.reload("catalog", "/data/catalog_v2.silt")
    assert_equal "reloaded", reloaded[:status]
    assert_equal 4, reloaded[:doc_count]

    assert_equal true, client.close("catalog")
  end

  POLICY_CASES = JSON.parse(File.read(File.expand_path("../../testdata/policy.json", __dir__)))
  JOIN_WITH_POLICY = "SELECT * FROM silt_hits(?, ?, ?) WHERE rank > ?"

  def test_policies_reach_the_extension
    db = MockSQLiteDB.new
    client = Silt::Client.new(db)
    query = { q: "まぐかっぷ", limit: nil }
    policy = { preset: "strict-public", allowed_attributes: ["title"] }

    assert_equal 1, client.search_with_policy("catalog", query, policy)[:total_hits]
    assert_equal [102, 104], client.hits_with_policy("catalog", query, policy).map { |hit| hit[:doc_id] }
    assert_equal 2, client.query_join_with_policy("catalog", JOIN_WITH_POLICY, query, policy, params: [0]).size
    assert_equal "catalog", client.info_with_policy("catalog", policy)[:alias]

    search, hits, join, info = db.queries
    assert_equal "SELECT silt_search(?, ?, ?)", search[0]
    assert_includes hits[0], "FROM silt_hits(?, ?, ?) ORDER BY rank"
    assert_equal JOIN_WITH_POLICY, join[0]
    assert_equal "SELECT silt_info(?, ?)", info[0]
    assert_equal [0], join[1].drop(3)
    [search, hits, join].each { |_sql, binds| assert_equal '{"q":"まぐかっぷ"}', binds[1] }
    [search[1][2], hits[1][2], join[1][2], info[1][1]].each do |sent|
      assert_equal POLICY_CASES["policy"], JSON.parse(sent)
    end
  end

  def test_a_policy_that_is_missing_never_becomes_a_search_without_one
    db = MockSQLiteDB.new
    client = Silt::Client.new(db)
    [nil, "", "{}", [], :strict].each do |policy|
      assert_raises(ArgumentError) { client.search_with_policy("catalog", { q: "まぐかっぷ" }, policy) }
      assert_raises(ArgumentError) { client.hits_with_policy("catalog", {}, policy) }
      assert_raises(ArgumentError) { client.info_with_policy("catalog", policy) }
      assert_raises(ArgumentError) { client.query_join_with_policy("catalog", JOIN_WITH_POLICY, {}, policy) }
    end
    ["SELECT * FROM silt_hits(?, ?)", "SELECT ?, ?, ?"].each do |sql|
      assert_raises(ArgumentError) { client.query_join_with_policy("catalog", sql, {}, {}) }
    end
    assert_empty db.queries

    # The extension refuses `null`, so it has to get there.
    client.search_with_policy("catalog", { q: "まぐかっぷ" }, { allowed_attributes: nil })
    assert_equal '{"allowed_attributes":null}', db.queries.last[1][2]
  end
end
