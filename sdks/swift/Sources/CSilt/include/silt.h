#ifndef SILT_FFI_H
#define SILT_FFI_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/** Status codes returned by all fallible Silt C-ABI functions. */
typedef enum SiltStatus {
    SILT_OK = 0,
    SILT_ERR_NULL_PTR = 1,
    SILT_ERR_INVALID_UTF8 = 2,
    SILT_ERR_OPEN = 3,
    SILT_ERR_QUERY = 4,
    SILT_ERR_VERIFY = 5,
    SILT_ERR_NOT_FOUND = 6,
    SILT_ERR_INTERNAL = 7,
    SILT_ERR_PANIC = 8
} SiltStatus;

/** Opaque, thread-safe handle to a single read-only `.silt` index snapshot. */
typedef struct SiltIndexHandle SiltIndexHandle;

/** Opaque, thread-safe multi-index registry supporting atomic zero-downtime reloads. */
typedef struct SiltRegistryHandle SiltRegistryHandle;

/**
 * Returns a static NUL-terminated UTF-8 version string (e.g. "0.20.0").
 * Do NOT pass the returned pointer to `silt_string_free`.
 */
const char *silt_version(void);

/**
 * Frees a NUL-terminated UTF-8 string returned via `out_json` or `out_err`.
 * Passing NULL is a safe no-op.
 */
void silt_string_free(char *ptr);

/* -------------------------------------------------------------------------
 * Single-index API (`SiltIndexHandle`)
 * ------------------------------------------------------------------------- */

/**
 * Opens an immutable `.silt` file via read-only `mmap` (O(1) cold open).
 * When `verify` is true, validates the full payload and section CRC32C checksums.
 * On success (`SILT_OK`), writes an owned handle to `*out_handle` (free via `silt_index_close`).
 */
int32_t silt_index_open(
    const char *path,
    bool verify,
    SiltIndexHandle **out_handle,
    char **out_err
);

/**
 * Opens an immutable `.silt` snapshot from an in-memory byte buffer.
 * Copies the bytes into Rust-owned storage so the caller may immediately free `data`.
 * Useful for bundled mobile assets or indexes decrypted in memory without writing plaintext to disk.
 */
int32_t silt_index_from_bytes(
    const uint8_t *data,
    size_t len,
    bool verify,
    SiltIndexHandle **out_handle,
    char **out_err
);

/**
 * Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file using a 32-byte raw key
 * (HKDF-SHA256 + XChaCha20-Poly1305 STREAM). Plaintext is decrypted only into zeroized RAM.
 */
int32_t silt_index_open_with_key(
    const char *path,
    const uint8_t *key,
    size_t key_len,
    bool verify,
    SiltIndexHandle **out_handle,
    char **out_err
);

/**
 * Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file using an Argon2id passphrase.
 */
int32_t silt_index_open_with_passphrase(
    const char *path,
    const char *passphrase,
    bool verify,
    SiltIndexHandle **out_handle,
    char **out_err
);

/**
 * Opens an encrypted or plaintext `.silt` buffer from memory using a 32-byte raw key.
 */
int32_t silt_index_from_bytes_with_key(
    const uint8_t *data,
    size_t len,
    const uint8_t *key,
    size_t key_len,
    bool verify,
    SiltIndexHandle **out_handle,
    char **out_err
);

/**
 * Opens an encrypted or plaintext `.silt` buffer from memory using an Argon2id passphrase.
 */
int32_t silt_index_from_bytes_with_passphrase(
    const uint8_t *data,
    size_t len,
    const char *passphrase,
    bool verify,
    SiltIndexHandle **out_handle,
    char **out_err
);

/** Returns true if `handle` was opened by decrypting a `SILTENC\0` encrypted envelope. */
bool silt_index_is_encrypted(const SiltIndexHandle *handle);

/**
 * Closes and frees a `SiltIndexHandle`. Passing NULL is a safe no-op.
 * Call only after all concurrent searches on `handle` have completed.
 */
void silt_index_close(SiltIndexHandle *handle);

/** Returns the number of indexed documents, or 0 if `handle` is NULL. */
uint32_t silt_index_doc_count(const SiltIndexHandle *handle);

/** Returns the number of unique normalized vocabulary terms, or 0 if `handle` is NULL. */
uint32_t silt_index_term_count(const SiltIndexHandle *handle);

/** Verifies the full payload and every TOC section CRC32C checksum. */
int32_t silt_index_verify(const SiltIndexHandle *handle, char **out_err);

/** Returns index metadata JSON in `*out_json` (free via `silt_string_free`). */
int32_t silt_index_info(
    const SiltIndexHandle *handle,
    char **out_json,
    char **out_err
);

/** Returns `{ field: { min, max } }` numeric Fast Field bounds JSON in `*out_json`. */
int32_t silt_index_fast_field_bounds(
    const SiltIndexHandle *handle,
    char **out_json,
    char **out_err
);

/**
 * Executes `query_json` against `handle` (thread-safe across concurrent callers)
 * and writes the `SearchResponse` JSON string to `*out_json`.
 */
int32_t silt_index_search(
    const SiltIndexHandle *handle,
    const char *query_json,
    char **out_json,
    char **out_err
);

/**
 * Executes `query_json` against `handle` as far as `policy_json` (`SearchPolicy`) allows it.
 *
 * `policy_json` can start from a `"preset"`: `"default"`, or `"strict-public"`, which needs
 * `"allowed_attributes"` or `"allow_all_attributes": true`. NULL applies the default policy.
 */
int32_t silt_index_search_with_policy(
    const SiltIndexHandle *handle,
    const char *query_json,
    const char *policy_json,
    char **out_json,
    char **out_err
);

/* -------------------------------------------------------------------------
 * Multi-index registry API (`SiltRegistryHandle`) with zero-downtime reload
 * ------------------------------------------------------------------------- */

/** Creates a new empty thread-safe `SiltRegistryHandle` (free via `silt_registry_free`). */
SiltRegistryHandle *silt_registry_new(void);

/** Frees a `SiltRegistryHandle`. Passing NULL is a safe no-op. */
void silt_registry_free(SiltRegistryHandle *handle);

/** Opens a `.silt` file via `mmap` and registers it under `alias`. */
int32_t silt_registry_open(
    const SiltRegistryHandle *handle,
    const char *alias,
    const char *path,
    bool verify,
    char **out_json,
    char **out_err
);

/** Opens a `.silt` snapshot from in-memory bytes and registers it under `alias`. */
int32_t silt_registry_open_bytes(
    const SiltRegistryHandle *handle,
    const char *alias,
    const uint8_t *data,
    size_t len,
    bool verify,
    char **out_json,
    char **out_err
);

/**
 * Validates a new `.silt` file at `path` BEFORE atomically swapping `alias`.
 * In-flight searches continue safely on the previous snapshot until completion.
 */
int32_t silt_registry_reload(
    const SiltRegistryHandle *handle,
    const char *alias,
    const char *path,
    bool verify,
    char **out_json,
    char **out_err
);

/** Validates new in-memory `.silt` bytes BEFORE atomically swapping `alias`. */
int32_t silt_registry_reload_bytes(
    const SiltRegistryHandle *handle,
    const char *alias,
    const uint8_t *data,
    size_t len,
    bool verify,
    char **out_json,
    char **out_err
);

/** Opens an encrypted `.silt` file under `alias` using a 32-byte raw key. */
int32_t silt_registry_open_with_key(
    const SiltRegistryHandle *handle,
    const char *alias,
    const char *path,
    const uint8_t *key,
    size_t key_len,
    bool verify,
    char **out_json,
    char **out_err
);

/** Opens an encrypted `.silt` file under `alias` using an Argon2id passphrase. */
int32_t silt_registry_open_with_passphrase(
    const SiltRegistryHandle *handle,
    const char *alias,
    const char *path,
    const char *passphrase,
    bool verify,
    char **out_json,
    char **out_err
);

/** Atomically reloads an encrypted `.silt` file under `alias` using a 32-byte raw key. */
int32_t silt_registry_reload_with_key(
    const SiltRegistryHandle *handle,
    const char *alias,
    const char *path,
    const uint8_t *key,
    size_t key_len,
    bool verify,
    char **out_json,
    char **out_err
);

/** Atomically reloads an encrypted `.silt` file under `alias` using an Argon2id passphrase. */
int32_t silt_registry_reload_with_passphrase(
    const SiltRegistryHandle *handle,
    const char *alias,
    const char *path,
    const char *passphrase,
    bool verify,
    char **out_json,
    char **out_err
);

/** Executes `query_json` against `alias` (lock-free after `Arc<Index>` clone). */
int32_t silt_registry_search(
    const SiltRegistryHandle *handle,
    const char *alias,
    const char *query_json,
    char **out_json,
    char **out_err
);

/** Executes `query_json` against `alias` enforcing `policy_json` (NULL => default policy). */
int32_t silt_registry_search_with_policy(
    const SiltRegistryHandle *handle,
    const char *alias,
    const char *query_json,
    const char *policy_json,
    char **out_json,
    char **out_err
);

/** Returns metadata JSON for `alias` in `*out_json`. */
int32_t silt_registry_info(
    const SiltRegistryHandle *handle,
    const char *alias,
    char **out_json,
    char **out_err
);

/** Removes `alias` from the registry, writing whether it existed into `*out_closed`. */
int32_t silt_registry_close(
    const SiltRegistryHandle *handle,
    const char *alias,
    bool *out_closed,
    char **out_err
);

#ifdef __cplusplus
}
#endif

#endif /* SILT_FFI_H */
