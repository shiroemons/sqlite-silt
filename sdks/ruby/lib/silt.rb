# frozen_string_literal: true

require "rbconfig"
require_relative "silt/version"
require_relative "silt/client"

module Silt
  class Error < StandardError; end

  class << self
    # Returns the platform-specific Silt SQLite extension filename.
    def library_filename(host_os = RbConfig::CONFIG["host_os"])
      case host_os
      when /darwin/i then "libsilt.dylib"
      when /mswin|mingw|cygwin/i then "silt.dll"
      else "libsilt.so"
      end
    end

    # Resolves the Silt loadable extension path from explicit arg, `SILT_LIB_PATH`,
    # standard system directories, or local Cargo `target/` directories.
    def resolve_library_path(explicit_path = nil)
      filename = library_filename
      candidates = []
      candidates << File.expand_path(explicit_path) if explicit_path && !explicit_path.empty?
      candidates << File.expand_path(ENV["SILT_LIB_PATH"]) if ENV["SILT_LIB_PATH"] && !ENV["SILT_LIB_PATH"].empty?
      candidates << File.join("/usr/local/lib", filename)
      candidates << File.join("/opt/homebrew/lib", filename)

      dir = Dir.pwd
      6.times do
        candidates << File.join(dir, "target", "release-ext", filename)
        candidates << File.join(dir, "target", "release", filename)
        candidates << File.join(dir, "target", "debug", filename)
        parent = File.dirname(dir)
        break if parent == dir

        dir = parent
      end

      found = candidates.find { |path| File.file?(path) }
      return found if found

      raise Error,
            "Could not locate Silt SQLite extension (#{filename}). " \
            "Set SILT_LIB_PATH, pass library_path:, or run `just build-ext`."
    end

    # Loads the Silt SQLite extension into `db` (a `SQLite3::Database`) and returns a `Silt::Client`.
    def load(db, library_path: nil, entry_point: ENTRY_POINT)
      lib_path = resolve_library_path(library_path)
      toggled = false

      if db.respond_to?(:enable_load_extension)
        db.enable_load_extension(true)
        toggled = true
      end

      begin
        # sqlite3-ruby accepts `load_extension(path)` or `load_extension(path, entry_point)` depending on version.
        if db.method(:load_extension).arity == 1
          db.load_extension(lib_path)
        else
          db.load_extension(lib_path, entry_point)
        end
      ensure
        db.enable_load_extension(false) if toggled
      end

      Client.new(db)
    end
  end
end
