#![forbid(unsafe_code)]
//! Prints the JSON Schema of `schema.toml`. `just json-schema` writes it to `schemas/schema.toml.json`.

use std::io::{self, Write as _};

fn main() -> io::Result<()> {
    writeln!(
        io::stdout(),
        "{:#}",
        silt_builder::json_schema::schema_toml()
    )
}
