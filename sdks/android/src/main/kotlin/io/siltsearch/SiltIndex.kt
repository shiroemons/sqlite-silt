package io.siltsearch

import java.io.Closeable
import java.io.File
import java.util.concurrent.locks.ReentrantReadWriteLock
import kotlin.concurrent.read
import kotlin.concurrent.write

/**
 * Thread-safe, read-only Silt search index for Android applications.
 *
 * - Use [openFile] to memory-map an immutable `.silt` file in `context.filesDir` (O(1) open,
 *   minimal heap footprint).
 * - Use [openBytes] when loading bundled assets or decrypting an encrypted `.silt` snapshot in
 *   memory (e.g. via Android Keystore / AES-GCM) without writing plaintext to disk.
 *
 * Safe to share across concurrent coroutine dispatchers (`Dispatchers.Default` / `Dispatchers.IO`).
 * Call [close] when the index is no longer needed.
 */
class SiltIndex private constructor(private var handle: Long) : Closeable {
    private val lock = ReentrantReadWriteLock()

    companion object {
        /** Native `silt-ffi` library version string. */
        val version: String
            get() = SiltNative.nativeVersion().decodeToString()

        /** Opens an immutable `.silt` file via OS read-only `mmap`. */
        @JvmStatic
        @JvmOverloads
        fun openFile(file: File, verify: Boolean = false): SiltIndex {
            val h = SiltNative.nativeOpenFile(file.absolutePath.encodeToByteArray(), verify)
            return SiltIndex(h)
        }

        /** Opens an immutable `.silt` file at [path] via OS read-only `mmap`. */
        @JvmStatic
        @JvmOverloads
        fun openPath(path: String, verify: Boolean = false): SiltIndex {
            val h = SiltNative.nativeOpenFile(path.encodeToByteArray(), verify)
            return SiltIndex(h)
        }

        /** Opens an immutable `.silt` snapshot from an in-memory [ByteArray]. */
        @JvmStatic
        @JvmOverloads
        fun openBytes(bytes: ByteArray, verify: Boolean = false): SiltIndex {
            val h = SiltNative.nativeOpenBytes(bytes, verify)
            return SiltIndex(h)
        }

        /**
         * Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file using a 32-byte raw key
         * (HKDF-SHA256 + XChaCha20-Poly1305 STREAM). Plaintext is decrypted only into zeroized RAM.
         */
        @JvmStatic
        @JvmOverloads
        fun openFile(file: File, key: ByteArray, verify: Boolean = false): SiltIndex {
            val h = SiltNative.nativeOpenFileWithKey(
                file.absolutePath.encodeToByteArray(),
                key,
                verify,
            )
            return SiltIndex(h)
        }

        /**
         * Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file using an Argon2id passphrase.
         */
        @JvmStatic
        @JvmOverloads
        fun openFile(file: File, passphrase: String, verify: Boolean = false): SiltIndex {
            val h = SiltNative.nativeOpenFileWithPassphrase(
                file.absolutePath.encodeToByteArray(),
                passphrase.encodeToByteArray(),
                verify,
            )
            return SiltIndex(h)
        }

        /** Opens an encrypted or plaintext `.silt` buffer from memory using a 32-byte raw key. */
        @JvmStatic
        @JvmOverloads
        fun openBytes(bytes: ByteArray, key: ByteArray, verify: Boolean = false): SiltIndex {
            val h = SiltNative.nativeOpenBytesWithKey(bytes, key, verify)
            return SiltIndex(h)
        }

        /** Opens an encrypted or plaintext `.silt` buffer from memory using an Argon2id passphrase. */
        @JvmStatic
        @JvmOverloads
        fun openBytes(bytes: ByteArray, passphrase: String, verify: Boolean = false): SiltIndex {
            val h = SiltNative.nativeOpenBytesWithPassphrase(
                bytes,
                passphrase.encodeToByteArray(),
                verify,
            )
            return SiltIndex(h)
        }
    }

    /** `true` if this index was decrypted from a `SILTENC\0` encrypted envelope. */
    val isEncrypted: Boolean
        get() = withOpenHandle { SiltNative.nativeIsEncrypted(it) }

    /** Total number of indexed documents. */
    val docCount: Long
        get() = withOpenHandle { SiltNative.nativeDocCount(it) }

    /** Total number of unique normalized vocabulary terms. */
    val termCount: Long
        get() = withOpenHandle { SiltNative.nativeTermCount(it) }

    /** Verifies the full payload and every TOC section CRC32C checksum. */
    fun verify() {
        withOpenHandle { SiltNative.nativeVerify(it) }
    }

    /** Returns diagnostic index metadata serialized as JSON. */
    fun infoJson(): String =
        withOpenHandle { SiltNative.nativeInfo(it).decodeToString() }

    /** Returns `{ field: { min, max } }` numeric Fast Field bounds serialized as JSON. */
    fun fastFieldBoundsJson(): String =
        withOpenHandle { SiltNative.nativeFastFieldBounds(it).decodeToString() }

    /**
     * Executes [queryJson] against this index and returns the full `SearchResponse` JSON.
     *
     * When [policy] is provided, enforces anti-scraping / anti-DoS bounds before execution.
     */
    @JvmOverloads
    fun searchJson(queryJson: String, policy: SiltSearchPolicy? = null): String =
        withOpenHandle { h ->
            val qBytes = queryJson.encodeToByteArray()
            val out = if (policy != null) {
                SiltNative.nativeSearchWithPolicy(h, qBytes, policy.toJson().encodeToByteArray())
            } else {
                SiltNative.nativeSearch(h, qBytes)
            }
            out.decodeToString()
        }

    /** Executes [queryJson] against this index enforcing a raw [policyJson] string. */
    fun searchJsonWithRawPolicy(queryJson: String, policyJson: String?): String =
        withOpenHandle { h ->
            SiltNative.nativeSearchWithPolicy(
                h,
                queryJson.encodeToByteArray(),
                policyJson?.encodeToByteArray(),
            ).decodeToString()
        }

    /** Closes the index and releases its underlying `mmap` or owned memory buffer. */
    override fun close() {
        lock.write {
            val h = handle
            if (h != 0L) {
                handle = 0L
                SiltNative.nativeClose(h)
            }
        }
    }

    private inline fun <T> withOpenHandle(block: (Long) -> T): T = lock.read {
        val h = handle
        check(h != 0L) { "SiltIndex has already been closed" }
        block(h)
    }
}
