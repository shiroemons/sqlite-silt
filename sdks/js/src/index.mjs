import fs from "node:fs";
import path from "node:path";

export const ENTRY_POINT = "sqlite3_silt_init";

/** `silt_hits` with a policy as its third argument. */
const HITS_WITH_POLICY = /\bsilt_hits\s*\(\s*\?\d*\s*,\s*\?\d*\s*,\s*\?\d*\s*\)/i;

/**
 * Returns the platform-specific Silt SQLite extension filename.
 * @param {NodeJS.Platform} [platform=process.platform]
 * @returns {string}
 */
export function libraryFilename(platform = process.platform) {
  if (platform === "darwin") return "libsilt.dylib";
  if (platform === "win32") return "silt.dll";
  return "libsilt.so";
}

/**
 * Resolves the Silt loadable extension path from:
 * 1. `explicitPath`
 * 2. `process.env.SILT_LIB_PATH`
 * 3. Standard system install directories (`/usr/local/lib`, `/opt/homebrew/lib`)
 * 4. Local Cargo build outputs (`target/release-ext`, `target/release`, `target/debug`)
 *
 * @param {string} [explicitPath]
 * @returns {string}
 */
export function resolveLibraryPath(explicitPath) {
  const filename = libraryFilename();
  const candidates = [];

  if (explicitPath) {
    candidates.push(path.resolve(explicitPath));
  }
  if (process.env.SILT_LIB_PATH) {
    candidates.push(path.resolve(process.env.SILT_LIB_PATH));
  }

  candidates.push(
    path.join("/usr/local/lib", filename),
    path.join("/opt/homebrew/lib", filename),
  );

  // Walk upward from cwd to support monorepo / local cargo development.
  let dir = process.cwd();
  for (let depth = 0; depth < 6; depth += 1) {
    candidates.push(
      path.join(dir, "target", "release-ext", filename),
      path.join(dir, "target", "release", filename),
      path.join(dir, "target", "debug", filename),
    );
    const parent = path.dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }

  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  }

  throw new Error(
    `Could not locate Silt SQLite extension (${filename}). ` +
      `Set SILT_LIB_PATH, pass { libraryPath }, or run \`just build-ext\`.`,
  );
}

/**
 * Extracts the single scalar column value from a `stmt.get(...)` row object.
 * Works identically for `node:sqlite` (`DatabaseSync`) and `better-sqlite3`.
 * @param {unknown} row
 * @param {string} opName
 */
function readScalar(row, opName) {
  if (row == null || typeof row !== "object") {
    throw new Error(`${opName}: expected a result row from SQLite`);
  }
  const values = Object.values(row);
  if (values.length === 0) {
    throw new Error(`${opName}: empty result row from SQLite`);
  }
  return values[0];
}

/**
 * Encodes a search policy as JSON, and refuses what `JSON.stringify` would leave out: without its
 * list of attributes, a policy would make all of them public.
 * @param {import("./index.d.ts").SearchPolicy} policy
 * @returns {string}
 */
function encodePolicy(policy) {
  if (Object.prototype.toString.call(policy) !== "[object Object]") {
    throw new TypeError("A search policy must be an object");
  }
  return JSON.stringify(policy, (key, value) => {
    if (value === undefined || typeof value === "function" || typeof value === "symbol") {
      throw new TypeError(`The search policy has no usable value for \`${key}\``);
    }
    return value;
  });
}

/**
 * Converts a row of `silt_hits`.
 * @param {any} row
 * @returns {import("./index.d.ts").HitRow}
 */
function toHitRow(row) {
  return {
    rank: Number(row.rank),
    doc_id: Number(row.doc_id),
    score: Number(row.score),
    pinned: Boolean(row.pinned),
  };
}

/**
 * Thin typed wrapper over a SQLite connection with the Silt extension loaded.
 */
export class SiltClient {
  /**
   * @param {import("./index.d.ts").SqliteDatabaseLike} db
   */
  constructor(db) {
    if (!db || typeof db.prepare !== "function") {
      throw new TypeError("SiltClient requires a SQLite database with a .prepare(sql) method");
    }
    this.db = db;
  }

  /**
   * @param {string} alias
   * @param {string} indexPath
   * @returns {import("./index.d.ts").OpenResponse}
   */
  open(alias, indexPath) {
    const row = this.db.prepare("SELECT silt_open(?, ?) AS res").get(alias, indexPath);
    return JSON.parse(String(readScalar(row, "silt_open")));
  }

  /**
   * Opens an encrypted (`SILTENC\0`) `.silt` snapshot using a 64-char hex 256-bit key (HKDF-SHA256).
   * @param {string} alias
   * @param {string} indexPath
   * @param {string} keyHex
   * @returns {import("./index.d.ts").OpenResponse}
   */
  openEncrypted(alias, indexPath, keyHex) {
    const row = this.db
      .prepare("SELECT silt_open_encrypted(?, ?, ?) AS res")
      .get(alias, indexPath, keyHex);
    return JSON.parse(String(readScalar(row, "silt_open_encrypted")));
  }

  /**
   * Opens an encrypted (`SILTENC\0`) `.silt` snapshot using an Argon2id passphrase.
   * @param {string} alias
   * @param {string} indexPath
   * @param {string} passphrase
   * @returns {import("./index.d.ts").OpenResponse}
   */
  openWithPassphrase(alias, indexPath, passphrase) {
    const row = this.db
      .prepare("SELECT silt_open_passphrase(?, ?, ?) AS res")
      .get(alias, indexPath, passphrase);
    return JSON.parse(String(readScalar(row, "silt_open_passphrase")));
  }

  /**
   * @param {string} alias
   * @param {string} indexPath
   * @returns {import("./index.d.ts").OpenResponse}
   */
  reload(alias, indexPath) {
    const row = this.db.prepare("SELECT silt_reload(?, ?) AS res").get(alias, indexPath);
    return JSON.parse(String(readScalar(row, "silt_reload")));
  }

  /**
   * Atomically reloads an encrypted `.silt` snapshot using a 64-char hex 256-bit key (HKDF-SHA256).
   * @param {string} alias
   * @param {string} indexPath
   * @param {string} keyHex
   * @returns {import("./index.d.ts").OpenResponse}
   */
  reloadEncrypted(alias, indexPath, keyHex) {
    const row = this.db
      .prepare("SELECT silt_reload_encrypted(?, ?, ?) AS res")
      .get(alias, indexPath, keyHex);
    return JSON.parse(String(readScalar(row, "silt_reload_encrypted")));
  }

  /**
   * Atomically reloads an encrypted `.silt` snapshot using an Argon2id passphrase.
   * @param {string} alias
   * @param {string} indexPath
   * @param {string} passphrase
   * @returns {import("./index.d.ts").OpenResponse}
   */
  reloadWithPassphrase(alias, indexPath, passphrase) {
    const row = this.db
      .prepare("SELECT silt_reload_passphrase(?, ?, ?) AS res")
      .get(alias, indexPath, passphrase);
    return JSON.parse(String(readScalar(row, "silt_reload_passphrase")));
  }

  /**
   * @param {string} alias
   * @returns {import("./index.d.ts").InfoResponse}
   */
  info(alias) {
    const row = this.db.prepare("SELECT silt_info(?) AS res").get(alias);
    return JSON.parse(String(readScalar(row, "silt_info")));
  }

  /**
   * Returns what callers under `policy` may know about `alias`. `policy` in the result has a value for
   * every limit.
   * @param {string} alias
   * @param {import("./index.d.ts").SearchPolicy} policy
   * @returns {import("./index.d.ts").InfoWithPolicyResponse}
   */
  infoWithPolicy(alias, policy) {
    const row = this.db.prepare("SELECT silt_info(?, ?) AS res").get(alias, encodePolicy(policy));
    return JSON.parse(String(readScalar(row, "silt_info")));
  }

  /**
   * @param {string} alias
   * @returns {boolean}
   */
  close(alias) {
    const row = this.db.prepare("SELECT silt_close(?) AS res").get(alias);
    return Number(readScalar(row, "silt_close")) === 1;
  }

  /**
   * @param {string} alias
   * @param {import("./index.d.ts").SiltQuery} query
   * @returns {import("./index.d.ts").SearchResponse}
   */
  search(alias, query) {
    const queryJson = JSON.stringify(query ?? {});
    const row = this.db.prepare("SELECT silt_search(?, ?) AS res").get(alias, queryJson);
    return JSON.parse(String(readScalar(row, "silt_search")));
  }

  /**
   * Like `search`, but only as far as `policy` allows it.
   * @param {string} alias
   * @param {import("./index.d.ts").SiltQuery} query
   * @param {import("./index.d.ts").SearchPolicy} policy
   * @returns {import("./index.d.ts").SearchResponse}
   */
  searchWithPolicy(alias, query, policy) {
    const queryJson = JSON.stringify(query ?? {});
    const row = this.db
      .prepare("SELECT silt_search(?, ?, ?) AS res")
      .get(alias, queryJson, encodePolicy(policy));
    return JSON.parse(String(readScalar(row, "silt_search")));
  }

  /**
   * @param {string} alias
   * @param {import("./index.d.ts").SiltQuery} query
   * @returns {import("./index.d.ts").HitRow[]}
   */
  hits(alias, query) {
    const queryJson = JSON.stringify(query ?? {});
    const rows = this.db
      .prepare(
        "SELECT rank, doc_id, score, pinned FROM silt_hits(?, ?) ORDER BY rank ASC",
      )
      .all(alias, queryJson);
    return rows.map(toHitRow);
  }

  /**
   * Like `hits`, but only as far as `policy` allows it.
   * @param {string} alias
   * @param {import("./index.d.ts").SiltQuery} query
   * @param {import("./index.d.ts").SearchPolicy} policy
   * @returns {import("./index.d.ts").HitRow[]}
   */
  hitsWithPolicy(alias, query, policy) {
    const queryJson = JSON.stringify(query ?? {});
    const rows = this.db
      .prepare(
        "SELECT rank, doc_id, score, pinned FROM silt_hits(?, ?, ?) ORDER BY rank ASC",
      )
      .all(alias, queryJson, encodePolicy(policy));
    return rows.map(toHitRow);
  }

  /**
   * Executes a custom SQL query that joins `silt_hits(?, ?)` with live SQLite tables.
   * The first two `?` placeholders must correspond to `(alias, query_json)`.
   *
   * @template [Row=Record<string, unknown>]
   * @param {string} alias
   * @param {import("./index.d.ts").SiltQuery} query
   * @param {string} sql
   * @param {unknown[]} [extraParams=[]]
   * @returns {Row[]}
   */
  queryJoin(alias, query, sql, extraParams = []) {
    const queryJson = JSON.stringify(query ?? {});
    return /** @type {Row[]} */ (
      this.db.prepare(sql).all(alias, queryJson, ...extraParams)
    );
  }

  /**
   * Like `queryJoin`, but only searches as far as `policy` allows it.
   *
   * `sql` has to contain `silt_hits(?, ?, ?)`. The first three `?` placeholders must correspond to
   * `(alias, query_json, policy_json)`.
   *
   * @template [Row=Record<string, unknown>]
   * @param {string} alias
   * @param {import("./index.d.ts").SiltQuery} query
   * @param {import("./index.d.ts").SearchPolicy} policy
   * @param {string} sql
   * @param {unknown[]} [extraParams=[]]
   * @returns {Row[]}
   */
  queryJoinWithPolicy(alias, query, policy, sql, extraParams = []) {
    if (!HITS_WITH_POLICY.test(sql)) {
      // With two arguments, `silt_hits` would search without the policy.
      throw new TypeError("queryJoinWithPolicy needs SQL with silt_hits(?, ?, ?)");
    }
    const queryJson = JSON.stringify(query ?? {});
    return /** @type {Row[]} */ (
      this.db.prepare(sql).all(alias, queryJson, encodePolicy(policy), ...extraParams)
    );
  }
}

/**
 * Loads the Silt SQLite extension into `db` and returns a ready-to-use `SiltClient`.
 *
 * @param {import("./index.d.ts").SqliteDatabaseLike} db
 * @param {import("./index.d.ts").LoadSiltOptions} [options={}]
 * @returns {SiltClient}
 */
export function loadSilt(db, options = {}) {
  if (!db || typeof db.loadExtension !== "function") {
    throw new TypeError(
      "loadSilt requires a SQLite database with .loadExtension(path, entryPoint)",
    );
  }
  const libPath = resolveLibraryPath(options.libraryPath);
  const entryPoint = options.entryPoint ?? ENTRY_POINT;
  db.loadExtension(libPath, entryPoint);
  return new SiltClient(db);
}
