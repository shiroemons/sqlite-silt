package io.siltsearch

import java.io.Closeable
import java.io.File
import java.util.concurrent.locks.ReentrantReadWriteLock
import kotlin.concurrent.read
import kotlin.concurrent.write

/**
 * Thread-safe multi-index registry supporting atomic zero-downtime `.silt` snapshot reloads.
 */
class SiltRegistry : Closeable {
    private var handle: Long = SiltNative.nativeRegistryNew()
    private val lock = ReentrantReadWriteLock()

    /** Opens a `.silt` file via `mmap` under [alias]. */
    @JvmOverloads
    fun openFile(alias: String, file: File, verify: Boolean = false): String =
        withOpenHandle { h ->
            SiltNative.nativeRegistryOpenFile(
                h,
                alias.encodeToByteArray(),
                file.absolutePath.encodeToByteArray(),
                verify,
            ).decodeToString()
        }

    /** Opens an in-memory `.silt` snapshot under [alias]. */
    @JvmOverloads
    fun openBytes(alias: String, bytes: ByteArray, verify: Boolean = false): String =
        withOpenHandle { h ->
            SiltNative.nativeRegistryOpenBytes(
                h,
                alias.encodeToByteArray(),
                bytes,
                verify,
            ).decodeToString()
        }

    /** Validates and atomically reloads [alias] from [file] without blocking active searches. */
    @JvmOverloads
    fun reloadFile(alias: String, file: File, verify: Boolean = false): String =
        withOpenHandle { h ->
            SiltNative.nativeRegistryReloadFile(
                h,
                alias.encodeToByteArray(),
                file.absolutePath.encodeToByteArray(),
                verify,
            ).decodeToString()
        }

    /** Validates and atomically reloads [alias] from in-memory [bytes]. */
    @JvmOverloads
    fun reloadBytes(alias: String, bytes: ByteArray, verify: Boolean = false): String =
        withOpenHandle { h ->
            SiltNative.nativeRegistryReloadBytes(
                h,
                alias.encodeToByteArray(),
                bytes,
                verify,
            ).decodeToString()
        }

    /** Executes [queryJson] against [alias], optionally enforcing [policy]. */
    @JvmOverloads
    fun searchJson(
        alias: String,
        queryJson: String,
        policy: SiltSearchPolicy? = null,
    ): String = withOpenHandle { h ->
        SiltNative.nativeRegistrySearch(
            h,
            alias.encodeToByteArray(),
            queryJson.encodeToByteArray(),
            policy?.toJson()?.encodeToByteArray(),
        ).decodeToString()
    }

    /** Returns metadata JSON for [alias]. */
    fun infoJson(alias: String): String = withOpenHandle { h ->
        SiltNative.nativeRegistryInfo(h, alias.encodeToByteArray()).decodeToString()
    }

    /** Removes [alias] from the registry, returning `true` if it was open. */
    fun closeAlias(alias: String): Boolean = withOpenHandle { h ->
        SiltNative.nativeRegistryClose(h, alias.encodeToByteArray())
    }

    /** Releases the registry and all registered index snapshots. */
    override fun close() {
        lock.write {
            val h = handle
            if (h != 0L) {
                handle = 0L
                SiltNative.nativeRegistryFree(h)
            }
        }
    }

    private inline fun <T> withOpenHandle(block: (Long) -> T): T = lock.read {
        val h = handle
        check(h != 0L) { "SiltRegistry has already been closed" }
        block(h)
    }
}
