# frozen_string_literal: true

require "json"

module Silt
  # Thin Ruby wrapper over a `SQLite3::Database` (or compatible connection) with Silt loaded.
  class Client
    # `silt_hits` with a policy as its third argument.
    HITS_WITH_POLICY = /\bsilt_hits\s*\(\s*\?\d*\s*,\s*\?\d*\s*,\s*\?\d*\s*\)/i
    private_constant :HITS_WITH_POLICY

    attr_reader :db

    def initialize(db)
      raise ArgumentError, "db must respond to #get_first_value and #execute" unless
        db.respond_to?(:get_first_value) && db.respond_to?(:execute)

      @db = db
    end

    # Opens an immutable `.silt` snapshot under `alias_name` via O(1) mmap.
    def open(alias_name, index_path)
      raw = @db.get_first_value("SELECT silt_open(?, ?)", [alias_name.to_s, index_path.to_s])
      parse_json(raw, "silt_open")
    end

    # Opens an encrypted (`SILTENC\0`) `.silt` snapshot using a 64-char hex 256-bit key (HKDF-SHA256).
    def open_encrypted(alias_name, index_path, key_hex)
      raw = @db.get_first_value(
        "SELECT silt_open_encrypted(?, ?, ?)",
        [alias_name.to_s, index_path.to_s, key_hex.to_s]
      )
      parse_json(raw, "silt_open_encrypted")
    end

    # Opens an encrypted (`SILTENC\0`) `.silt` snapshot using an Argon2id passphrase.
    def open_with_passphrase(alias_name, index_path, passphrase)
      raw = @db.get_first_value(
        "SELECT silt_open_passphrase(?, ?, ?)",
        [alias_name.to_s, index_path.to_s, passphrase.to_s]
      )
      parse_json(raw, "silt_open_passphrase")
    end

    # Validates a new `.silt` snapshot and atomically swaps it under `alias_name` with zero downtime.
    def reload(alias_name, index_path)
      raw = @db.get_first_value("SELECT silt_reload(?, ?)", [alias_name.to_s, index_path.to_s])
      parse_json(raw, "silt_reload")
    end

    # Atomically reloads an encrypted `.silt` snapshot using a 64-char hex 256-bit key.
    def reload_encrypted(alias_name, index_path, key_hex)
      raw = @db.get_first_value(
        "SELECT silt_reload_encrypted(?, ?, ?)",
        [alias_name.to_s, index_path.to_s, key_hex.to_s]
      )
      parse_json(raw, "silt_reload_encrypted")
    end

    # Atomically reloads an encrypted `.silt` snapshot using an Argon2id passphrase.
    def reload_with_passphrase(alias_name, index_path, passphrase)
      raw = @db.get_first_value(
        "SELECT silt_reload_passphrase(?, ?, ?)",
        [alias_name.to_s, index_path.to_s, passphrase.to_s]
      )
      parse_json(raw, "silt_reload_passphrase")
    end

    # Returns header metadata and section inventory for `alias_name`.
    def info(alias_name)
      raw = @db.get_first_value("SELECT silt_info(?)", [alias_name.to_s])
      parse_json(raw, "silt_info")
    end

    # Like `info`, but only returns what callers under `policy` may know. `:policy` in the result has a
    # value for every limit.
    def info_with_policy(alias_name, policy)
      raw = @db.get_first_value("SELECT silt_info(?, ?)", [alias_name.to_s, encode_policy(policy)])
      parse_json(raw, "silt_info")
    end

    # Closes an open `alias_name`, returning true if an index was closed.
    def close(alias_name)
      @db.get_first_value("SELECT silt_close(?)", [alias_name.to_s]).to_i == 1
    end

    # Executes a full JSON search (hits, total_hits, facets, optional explain).
    def search(alias_name, query = nil, **kwargs)
      payload = encode_query(query, kwargs)
      raw = @db.get_first_value("SELECT silt_search(?, ?)", [alias_name.to_s, payload])
      parse_json(raw, "silt_search")
    end

    # Like `search`, but raises an error if `policy` does not allow the query.
    #
    # `policy` is a Hash with the keys of a search policy (`docs/configuration.md`), such as
    # `{ preset: "strict-public", allowed_attributes: ["title"] }`.
    def search_with_policy(alias_name, query, policy)
      raw = @db.get_first_value(
        "SELECT silt_search(?, ?, ?)",
        [alias_name.to_s, encode_query(query, {}), encode_policy(policy)]
      )
      parse_json(raw, "silt_search")
    end

    # Streams ranked rows from `silt_hits(alias, query_json)`.
    def hits(alias_name, query = nil, **kwargs)
      read_hits("silt_hits(?, ?)", [alias_name.to_s, encode_query(query, kwargs)])
    end

    # Like `hits`, but raises an error if `policy` does not allow the query.
    def hits_with_policy(alias_name, query, policy)
      read_hits(
        "silt_hits(?, ?, ?)",
        [alias_name.to_s, encode_query(query, {}), encode_policy(policy)]
      )
    end

    # Executes a custom live hybrid SQL JOIN query referencing `silt_hits(?, ?)` as the first two `?`
    # placeholders, followed by optional `params`.
    def query_join(alias_name, sql, query = nil, params: [], **kwargs)
      payload = encode_query(query, kwargs)
      @db.execute(sql, [alias_name.to_s, payload, *params])
    end

    # Like `query_join`, but only searches as far as `policy` allows it. `sql` has to contain
    # `silt_hits(?, ?, ?)` with the first three `?` placeholders.
    def query_join_with_policy(alias_name, sql, query, policy, params: [])
      unless HITS_WITH_POLICY.match?(sql)
        # With two arguments, `silt_hits` would search without the policy.
        raise ArgumentError, "query_join_with_policy needs SQL with silt_hits(?, ?, ?)"
      end

      @db.execute(sql, [alias_name.to_s, encode_query(query, {}), encode_policy(policy), *params])
    end

    private

    def read_hits(source, binds)
      rows = @db.execute("SELECT rank, doc_id, score, pinned FROM #{source} ORDER BY rank ASC", binds)
      rows.map do |row|
        if row.is_a?(Hash)
          {
            rank: (row["rank"] || row[:rank]).to_i,
            doc_id: (row["doc_id"] || row[:doc_id]).to_i,
            score: (row["score"] || row[:score]).to_f,
            pinned: (row["pinned"] || row[:pinned]).to_i != 0
          }
        else
          {
            rank: row[0].to_i,
            doc_id: row[1].to_i,
            score: row[2].to_f,
            pinned: row[3].to_i != 0
          }
        end
      end
    end

    # Unlike a query, a policy keeps its `nil` values. The extension refuses them, because leaving them
    # out would lift a limit.
    def encode_policy(policy)
      raise ArgumentError, "a search policy must be a Hash" unless policy.is_a?(Hash)

      JSON.generate(policy)
    end

    def encode_query(query, kwargs)
      merged = (query || {}).merge(kwargs)
      merged.compact!
      JSON.generate(merged)
    end

    def parse_json(raw, op_name)
      raise Error, "#{op_name}: SQLite returned nil" if raw.nil?

      JSON.parse(raw.to_s, symbolize_names: true)
    end
  end
end
