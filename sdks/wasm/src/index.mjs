/**
 * High-level JavaScript/TypeScript wrapper for `silt-wasm` (WebAssembly).
 *
 * Works in browsers, Node.js, Deno, Bun, and Cloudflare Workers without any native
 * shared-library loader. Re-exports SQLite Wasm integration adapters from `./sqlite.mjs`.
 */

export {
  SILT_HITS_CTE_SQL,
  SILT_HITS_PARAM_CTE_SQL,
  buildHitsJoinSql,
  registerWithSqlJs,
  registerWithSqliteSync,
  registerWithSqliteWasm,
  searchAndJoinAsync,
  searchAndJoinWithPolicyAsync,
} from "./sqlite.mjs";

import { encodePolicy } from "./sqlite.mjs";

/** @type {any | null} */
let cachedBindings = null;
/** @type {boolean} */
let wasmInitialized = false;

/**
 * Normalizes a byte buffer (`Uint8Array`, `ArrayBuffer`, or `ArrayBufferView`) into a `Uint8Array`.
 * @param {Uint8Array | ArrayBuffer | ArrayBufferView} input
 * @returns {Uint8Array}
 */
function toUint8Array(input) {
  if (input instanceof Uint8Array) {
    return input;
  }
  if (input instanceof ArrayBuffer) {
    return new Uint8Array(input);
  }
  if (ArrayBuffer.isView(input)) {
    return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
  }
  throw new TypeError("Expected Uint8Array, ArrayBuffer, or ArrayBufferView containing .silt bytes");
}

/**
 * Loads the generated `wasm-bindgen` bindings from `../pkg/silt_wasm.js`.
 * @param {any} [overrideBindings]
 * @returns {Promise<any>}
 */
async function loadBindings(overrideBindings) {
  if (overrideBindings) {
    cachedBindings = overrideBindings;
    return overrideBindings;
  }
  if (cachedBindings) {
    return cachedBindings;
  }
  try {
    cachedBindings = await import("../pkg/silt_wasm.js");
    return cachedBindings;
  } catch (err) {
    throw new Error(
      "Could not load generated Wasm bindings at `sdks/wasm/pkg/silt_wasm.js`. " +
        "Build them first with `just build-wasm`.",
      { cause: err },
    );
  }
}

/**
 * Ensures the Wasm module has been initialized and returns the loaded bindings module.
 * @returns {any}
 */
function requireBindings() {
  if (!cachedBindings || !wasmInitialized) {
    throw new Error(
      "Silt Wasm is not initialized yet. Call `await initSiltWasm(...)` or `initSiltWasmSync(...)` first.",
    );
  }
  return cachedBindings;
}

/**
 * Initializes the `silt-wasm` WebAssembly module asynchronously.
 *
 * - In browsers, calling `await initSiltWasm()` loads `silt_wasm_bg.wasm` relative to the package.
 * - In Node.js / Deno / Bun / Cloudflare Workers, pass raw `.wasm` bytes (`Uint8Array` /
 *   `ArrayBuffer`), a `WebAssembly.Module`, a `Response`, or a `URL`.
 *
 * @param {import("./index.d.ts").WasmInitInput} [moduleOrPath]
 * @param {import("./index.d.ts").InitSiltWasmOptions} [options]
 * @returns {Promise<void>}
 */
export async function initSiltWasm(moduleOrPath, options = {}) {
  const bindings = await loadBindings(options.bindings);
  if (wasmInitialized && !options.force) {
    return;
  }
  if (moduleOrPath === undefined) {
    await bindings.default();
  } else {
    await bindings.default({ module_or_path: moduleOrPath });
  }
  wasmInitialized = true;
}

/**
 * Initializes the `silt-wasm` WebAssembly module synchronously (ideal for Cloudflare Workers
 * static `.wasm` imports or synchronous Node.js startup).
 *
 * @param {WebAssembly.Module | Uint8Array | ArrayBuffer} wasmModule
 * @param {any} bindings Generated bindings module from `@shiroemons/silt-wasm/pkg`
 * @returns {void}
 */
export function initSiltWasmSync(wasmModule, bindings) {
  if (!bindings || typeof bindings.initSync !== "function") {
    throw new TypeError(
      "initSiltWasmSync requires the generated bindings module (import * as pkg from '@shiroemons/silt-wasm/pkg')",
    );
  }
  cachedBindings = bindings;
  bindings.initSync({ module: wasmModule });
  wasmInitialized = true;
}

/**
 * Returns the `silt-wasm` crate version string.
 * @returns {string}
 */
export function extensionVersion() {
  const bindings = requireBindings();
  return String(bindings.extensionVersion());
}

/**
 * Multi-index alias registry backed by `silt-wasm` (`SiltRegistry`), matching `silt-sqlite`'s
 * `open` / `reload` / `info` / `close` / `search` / `hits` API.
 */
export class SiltWasm {
  /**
   * @param {any} [rawRegistry]
   */
  constructor(rawRegistry) {
    if (rawRegistry) {
      this._raw = rawRegistry;
      return;
    }
    const bindings = requireBindings();
    this._raw = new bindings.SiltRegistry();
  }

  /**
   * Validates `.silt` bytes and registers the snapshot under `alias`.
   * @param {string} alias
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @returns {import("./index.d.ts").OpenResponse}
   */
  openBytes(alias, bytes) {
    return JSON.parse(this._raw.openBytes(alias, toUint8Array(bytes)));
  }

  /**
   * Decrypts and registers an encrypted (`SILTENC\0`) `.silt` snapshot using a 32-byte key (HKDF-SHA256).
   * @param {string} alias
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} key
   * @returns {import("./index.d.ts").OpenResponse}
   */
  openBytesWithKey(alias, bytes, key) {
    return JSON.parse(this._raw.openBytesWithKey(alias, toUint8Array(bytes), toUint8Array(key)));
  }

  /**
   * Decrypts and registers an encrypted (`SILTENC\0`) `.silt` snapshot using an Argon2id passphrase.
   * @param {string} alias
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @param {string} passphrase
   * @returns {import("./index.d.ts").OpenResponse}
   */
  openBytesWithPassphrase(alias, bytes, passphrase) {
    return JSON.parse(this._raw.openBytesWithPassphrase(alias, toUint8Array(bytes), passphrase));
  }

  /**
   * Fetches a `.silt` snapshot from `url` via `fetch()` and registers it under `alias`.
   * @param {string} alias
   * @param {string | URL} url
   * @param {RequestInit} [fetchInit]
   * @returns {Promise<import("./index.d.ts").OpenResponse>}
   */
  async openUrl(alias, url, fetchInit) {
    const res = await fetch(url, fetchInit);
    if (!res.ok) {
      throw new Error(`Failed to fetch .silt snapshot from ${String(url)}: HTTP ${res.status}`);
    }
    const buf = await res.arrayBuffer();
    return this.openBytes(alias, buf);
  }

  /**
   * Fetches an encrypted `.silt` snapshot from `url` and opens it with a 32-byte key.
   * @param {string} alias
   * @param {string | URL} url
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} key
   * @param {RequestInit} [fetchInit]
   * @returns {Promise<import("./index.d.ts").OpenResponse>}
   */
  async openUrlWithKey(alias, url, key, fetchInit) {
    const res = await fetch(url, fetchInit);
    if (!res.ok) {
      throw new Error(`Failed to fetch .silt snapshot from ${String(url)}: HTTP ${res.status}`);
    }
    return this.openBytesWithKey(alias, await res.arrayBuffer(), key);
  }

  /**
   * Fetches an encrypted `.silt` snapshot from `url` and opens it with an Argon2id passphrase.
   * @param {string} alias
   * @param {string | URL} url
   * @param {string} passphrase
   * @param {RequestInit} [fetchInit]
   * @returns {Promise<import("./index.d.ts").OpenResponse>}
   */
  async openUrlWithPassphrase(alias, url, passphrase, fetchInit) {
    const res = await fetch(url, fetchInit);
    if (!res.ok) {
      throw new Error(`Failed to fetch .silt snapshot from ${String(url)}: HTTP ${res.status}`);
    }
    return this.openBytesWithPassphrase(alias, await res.arrayBuffer(), passphrase);
  }

  /**
   * Validates new `.silt` bytes before atomically replacing `alias`.
   * If validation fails, any previously loaded snapshot under `alias` remains active.
   * @param {string} alias
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @returns {import("./index.d.ts").ReloadResponse}
   */
  reloadBytes(alias, bytes) {
    return JSON.parse(this._raw.reloadBytes(alias, toUint8Array(bytes)));
  }

  /**
   * Decrypts and validates new `.silt` bytes using a 32-byte key before replacing `alias`.
   * @param {string} alias
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} key
   * @returns {import("./index.d.ts").ReloadResponse}
   */
  reloadBytesWithKey(alias, bytes, key) {
    return JSON.parse(this._raw.reloadBytesWithKey(alias, toUint8Array(bytes), toUint8Array(key)));
  }

  /**
   * Decrypts and validates new `.silt` bytes using an Argon2id passphrase before replacing `alias`.
   * @param {string} alias
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @param {string} passphrase
   * @returns {import("./index.d.ts").ReloadResponse}
   */
  reloadBytesWithPassphrase(alias, bytes, passphrase) {
    return JSON.parse(this._raw.reloadBytesWithPassphrase(alias, toUint8Array(bytes), passphrase));
  }

  /**
   * Fetches a new `.silt` snapshot from `url` and validates before replacing `alias`.
   * @param {string} alias
   * @param {string | URL} url
   * @param {RequestInit} [fetchInit]
   * @returns {Promise<import("./index.d.ts").ReloadResponse>}
   */
  async reloadUrl(alias, url, fetchInit) {
    const res = await fetch(url, fetchInit);
    if (!res.ok) {
      throw new Error(`Failed to fetch .silt snapshot from ${String(url)}: HTTP ${res.status}`);
    }
    const buf = await res.arrayBuffer();
    return this.reloadBytes(alias, buf);
  }

  /**
   * Returns metadata JSON string for `alias` (zero extra JSON round-trip for SQLite callbacks).
   * @param {string} alias
   * @returns {string}
   */
  infoRaw(alias) {
    return this._raw.infoJson(alias);
  }

  /**
   * Returns parsed index metadata for `alias`.
   * @param {string} alias
   * @returns {import("./index.d.ts").InfoResponse}
   */
  info(alias) {
    return JSON.parse(this.infoRaw(alias));
  }

  /**
   * Like `infoRaw`, but only with what callers under a policy may know, and with that policy.
   * @param {string} alias
   * @param {string} policyJson
   * @returns {string}
   */
  infoWithPolicyRaw(alias, policyJson) {
    return this._raw.infoWithPolicyJson(alias, policyJson);
  }

  /**
   * Returns what callers under `policy` may know about `alias`. `policy` in the result has a value for
   * every limit.
   * @param {string} alias
   * @param {import("./index.d.ts").SearchPolicy} policy
   * @returns {import("./index.d.ts").InfoWithPolicyResponse}
   */
  infoWithPolicy(alias, policy) {
    return JSON.parse(this.infoWithPolicyRaw(alias, encodePolicy(policy)));
  }

  /**
   * Returns `{ [field]: { min, max } }` numeric Fast Field bounds for `alias`.
   * @param {string} alias
   * @returns {Record<string, { min: number; max: number }>}
   */
  fastFieldBounds(alias) {
    return JSON.parse(this._raw.fastFieldBoundsJson(alias));
  }

  /**
   * Verifies full payload and section CRC32C checksums for `alias`.
   * @param {string} alias
   * @returns {void}
   */
  verifyPayload(alias) {
    this._raw.verifyPayload(alias);
  }

  /**
   * Unregisters `alias` and releases its backing memory.
   * @param {string} alias
   * @returns {boolean}
   */
  close(alias) {
    return Boolean(this._raw.close(alias));
  }

  /**
   * Returns `true` if `alias` is currently open.
   * @param {string} alias
   * @returns {boolean}
   */
  has(alias) {
    return Boolean(this._raw.has(alias));
  }

  /**
   * Returns all currently open alias names sorted lexicographically.
   * @returns {string[]}
   */
  aliases() {
    return JSON.parse(this._raw.aliasesJson());
  }

  /**
   * Executes a raw JSON query string against `alias` and returns the raw JSON response string.
   * Ideal for SQLite Wasm custom scalar function callbacks (`silt_search`).
   * @param {string} alias
   * @param {string} queryJson
   * @returns {string}
   */
  searchRaw(alias, queryJson) {
    return this._raw.searchJson(alias, queryJson);
  }

  /**
   * Executes a typed search query against `alias`.
   * @param {string} alias
   * @param {import("./index.d.ts").SiltQuery} [query={}]
   * @returns {import("./index.d.ts").SearchResponse}
   */
  search(alias, query = {}) {
    return JSON.parse(this.searchRaw(alias, JSON.stringify(query ?? {})));
  }

  /**
   * Like `searchRaw`, but only as far as a policy allows it.
   * @param {string} alias
   * @param {string} queryJson
   * @param {string} policyJson
   * @returns {string}
   */
  searchWithPolicyRaw(alias, queryJson, policyJson) {
    return this._raw.searchWithPolicyJson(alias, queryJson, policyJson);
  }

  /**
   * Executes a typed search query against `alias` as far as `policy` allows it, and throws otherwise.
   * @param {string} alias
   * @param {import("./index.d.ts").SiltQuery} query
   * @param {import("./index.d.ts").SearchPolicy} policy
   * @returns {import("./index.d.ts").SearchResponse}
   */
  searchWithPolicy(alias, query, policy) {
    const queryJson = JSON.stringify(query ?? {});
    return JSON.parse(this.searchWithPolicyRaw(alias, queryJson, encodePolicy(policy)));
  }

  /**
   * Executes a raw JSON query string against `alias` and returns a JSON array of
   * `{ rank, doc_id, score, pinned }` rows for SQLite `json_each(...)` joins.
   * @param {string} alias
   * @param {string} queryJson
   * @returns {string}
   */
  hitsRaw(alias, queryJson) {
    return this._raw.hitsJson(alias, queryJson);
  }

  /**
   * Executes a typed query and returns ranked hit rows (`rank`, `doc_id`, `score`, `pinned`).
   * @param {string} alias
   * @param {import("./index.d.ts").SiltQuery} [query={}]
   * @returns {import("./index.d.ts").HitRow[]}
   */
  hits(alias, query = {}) {
    return JSON.parse(this.hitsRaw(alias, JSON.stringify(query ?? {})));
  }

  /**
   * Like `hitsRaw`, but only as far as a policy allows it.
   * @param {string} alias
   * @param {string} queryJson
   * @param {string} policyJson
   * @returns {string}
   */
  hitsWithPolicyRaw(alias, queryJson, policyJson) {
    return this._raw.hitsWithPolicyJson(alias, queryJson, policyJson);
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
    return JSON.parse(this.hitsWithPolicyRaw(alias, queryJson, encodePolicy(policy)));
  }

  /**
   * Releases Wasm linear memory owned by this registry.
   * @returns {void}
   */
  free() {
    if (this._raw && typeof this._raw.free === "function") {
      this._raw.free();
      this._raw = null;
    }
  }
}

/**
 * Lightweight single-index client wrapping `SiltIndex` directly without alias routing.
 */
export class SiltSingleIndex {
  /**
   * @param {any} rawIndex
   */
  constructor(rawIndex) {
    this._raw = rawIndex;
  }

  /**
   * Parses and validates a `.silt` snapshot from in-memory bytes.
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @returns {SiltSingleIndex}
   */
  static fromBytes(bytes) {
    const bindings = requireBindings();
    return new SiltSingleIndex(bindings.SiltIndex.fromBytes(toUint8Array(bytes)));
  }

  /**
   * Decrypts and opens an encrypted (`SILTENC\0`) `.silt` snapshot using a 32-byte key.
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} key
   * @returns {SiltSingleIndex}
   */
  static fromBytesWithKey(bytes, key) {
    const bindings = requireBindings();
    return new SiltSingleIndex(
      bindings.SiltIndex.fromBytesWithKey(toUint8Array(bytes), toUint8Array(key)),
    );
  }

  /**
   * Decrypts and opens an encrypted (`SILTENC\0`) `.silt` snapshot using an Argon2id passphrase.
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   * @param {string} passphrase
   * @returns {SiltSingleIndex}
   */
  static fromBytesWithPassphrase(bytes, passphrase) {
    const bindings = requireBindings();
    return new SiltSingleIndex(
      bindings.SiltIndex.fromBytesWithPassphrase(toUint8Array(bytes), passphrase),
    );
  }

  /** @returns {boolean} */
  get isEncrypted() {
    return Boolean(this._raw.isEncrypted);
  }

  /**
   * Fetches a `.silt` snapshot from `url` via `fetch()` and opens it.
   * @param {string | URL} url
   * @param {RequestInit} [fetchInit]
   * @returns {Promise<SiltSingleIndex>}
   */
  static async fromUrl(url, fetchInit) {
    const res = await fetch(url, fetchInit);
    if (!res.ok) {
      throw new Error(`Failed to fetch .silt snapshot from ${String(url)}: HTTP ${res.status}`);
    }
    return SiltSingleIndex.fromBytes(await res.arrayBuffer());
  }

  /** @returns {number} */
  get docCount() {
    return Number(this._raw.docCount);
  }

  /** @returns {number} */
  get termCount() {
    return Number(this._raw.termCount);
  }

  /** @returns {void} */
  verifyPayload() {
    this._raw.verifyPayload();
  }

  /** @returns {Record<string, unknown>} */
  info() {
    return JSON.parse(this._raw.infoJson());
  }

  /**
   * Returns what callers under `policy` may know about the index. `policy` in the result has a value
   * for every limit.
   * @param {import("./index.d.ts").SearchPolicy} policy
   * @returns {Record<string, unknown> & { policy: import("./index.d.ts").ResolvedSearchPolicy }}
   */
  infoWithPolicy(policy) {
    const described = JSON.parse(this._raw.infoWithPolicyJson(encodePolicy(policy)));
    return { ...described.info, policy: described.policy };
  }

  /** @returns {Record<string, { min: number; max: number }>} */
  fastFieldBounds() {
    return JSON.parse(this._raw.fastFieldBoundsJson());
  }

  /**
   * @param {import("./index.d.ts").SiltQuery} [query={}]
   * @returns {import("./index.d.ts").SearchResponse}
   */
  search(query = {}) {
    return JSON.parse(this._raw.searchJson(JSON.stringify(query ?? {})));
  }

  /**
   * Like `search`, but only as far as `policy` allows it.
   * @param {import("./index.d.ts").SiltQuery} query
   * @param {import("./index.d.ts").SearchPolicy} policy
   * @returns {import("./index.d.ts").SearchResponse}
   */
  searchWithPolicy(query, policy) {
    const queryJson = JSON.stringify(query ?? {});
    return JSON.parse(this._raw.searchWithPolicyJson(queryJson, encodePolicy(policy)));
  }

  /**
   * @param {import("./index.d.ts").SiltQuery} [query={}]
   * @returns {import("./index.d.ts").HitRow[]}
   */
  hits(query = {}) {
    return JSON.parse(this._raw.hitsJson(JSON.stringify(query ?? {})));
  }

  /**
   * Like `hits`, but only as far as `policy` allows it.
   * @param {import("./index.d.ts").SiltQuery} query
   * @param {import("./index.d.ts").SearchPolicy} policy
   * @returns {import("./index.d.ts").HitRow[]}
   */
  hitsWithPolicy(query, policy) {
    const queryJson = JSON.stringify(query ?? {});
    return JSON.parse(this._raw.hitsWithPolicyJson(queryJson, encodePolicy(policy)));
  }

  /** @returns {void} */
  free() {
    if (this._raw && typeof this._raw.free === "function") {
      this._raw.free();
      this._raw = null;
    }
  }
}
