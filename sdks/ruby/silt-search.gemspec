# frozen_string_literal: true

require_relative "lib/silt/version"

Gem::Specification.new do |spec|
  spec.name = "silt-search"
  spec.version = Silt::VERSION
  spec.authors = ["shiroemons"]
  spec.summary = "Thin Ruby SQLite adapter for the Silt read-only mmap search engine"
  spec.description = "Loads libsilt.so / libsilt.dylib into sqlite3-ruby (or ActiveRecord SQLite3) and provides ergonomic Ruby methods for open, search, silt_hits live JOINs, and zero-downtime reload."
  spec.homepage = "https://github.com/shiroemons/sqlite-silt"
  spec.licenses = ["MIT", "Apache-2.0"]
  spec.required_ruby_version = ">= 3.1"

  spec.metadata = {
    "homepage_uri" => spec.homepage,
    "source_code_uri" => "https://github.com/shiroemons/sqlite-silt/tree/main/sdks/ruby",
    "bug_tracker_uri" => "https://github.com/shiroemons/sqlite-silt/issues",
    "rubygems_mfa_required" => "true",
  }

  spec.files = Dir["lib/**/*.rb", "README.md"]
  spec.require_paths = ["lib"]
end
