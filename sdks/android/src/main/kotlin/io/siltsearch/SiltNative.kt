package io.siltsearch

/**
 * Low-level JNI declarations matching `crates/silt-ffi/src/jni.rs`.
 *
 * All string and JSON payloads are passed as standard UTF-8 [ByteArray]s (rather than JNI
 * Modified UTF-8 strings) so 4-byte Unicode characters (emoji, CJK Extension B kanji) never
 * trigger Android ART CheckJNI aborts.
 */
internal object SiltNative {
    init {
        System.loadLibrary("silt_ffi")
    }

    @JvmStatic
    external fun nativeVersion(): ByteArray

    @JvmStatic
    external fun nativeOpenFile(pathUtf8: ByteArray, verify: Boolean): Long

    @JvmStatic
    external fun nativeOpenBytes(bytes: ByteArray, verify: Boolean): Long

    @JvmStatic
    external fun nativeOpenFileWithKey(
        pathUtf8: ByteArray,
        keyBytes: ByteArray,
        verify: Boolean,
    ): Long

    @JvmStatic
    external fun nativeOpenFileWithPassphrase(
        pathUtf8: ByteArray,
        passphraseUtf8: ByteArray,
        verify: Boolean,
    ): Long

    @JvmStatic
    external fun nativeOpenBytesWithKey(
        bytes: ByteArray,
        keyBytes: ByteArray,
        verify: Boolean,
    ): Long

    @JvmStatic
    external fun nativeOpenBytesWithPassphrase(
        bytes: ByteArray,
        passphraseUtf8: ByteArray,
        verify: Boolean,
    ): Long

    @JvmStatic
    external fun nativeIsEncrypted(handle: Long): Boolean

    @JvmStatic
    external fun nativeClose(handle: Long)

    @JvmStatic
    external fun nativeDocCount(handle: Long): Long

    @JvmStatic
    external fun nativeTermCount(handle: Long): Long

    @JvmStatic
    external fun nativeVerify(handle: Long)

    @JvmStatic
    external fun nativeInfo(handle: Long): ByteArray

    @JvmStatic
    external fun nativeFastFieldBounds(handle: Long): ByteArray

    @JvmStatic
    external fun nativeSearch(handle: Long, queryUtf8: ByteArray): ByteArray

    @JvmStatic
    external fun nativeSearchWithPolicy(
        handle: Long,
        queryUtf8: ByteArray,
        policyUtf8: ByteArray?,
    ): ByteArray

    @JvmStatic
    external fun nativeRegistryNew(): Long

    @JvmStatic
    external fun nativeRegistryFree(handle: Long)

    @JvmStatic
    external fun nativeRegistryOpenFile(
        handle: Long,
        aliasUtf8: ByteArray,
        pathUtf8: ByteArray,
        verify: Boolean,
    ): ByteArray

    @JvmStatic
    external fun nativeRegistryOpenBytes(
        handle: Long,
        aliasUtf8: ByteArray,
        bytes: ByteArray,
        verify: Boolean,
    ): ByteArray

    @JvmStatic
    external fun nativeRegistryReloadFile(
        handle: Long,
        aliasUtf8: ByteArray,
        pathUtf8: ByteArray,
        verify: Boolean,
    ): ByteArray

    @JvmStatic
    external fun nativeRegistryReloadBytes(
        handle: Long,
        aliasUtf8: ByteArray,
        bytes: ByteArray,
        verify: Boolean,
    ): ByteArray

    @JvmStatic
    external fun nativeRegistrySearch(
        handle: Long,
        aliasUtf8: ByteArray,
        queryUtf8: ByteArray,
        policyUtf8: ByteArray?,
    ): ByteArray

    @JvmStatic
    external fun nativeRegistryInfo(handle: Long, aliasUtf8: ByteArray): ByteArray

    @JvmStatic
    external fun nativeRegistryClose(handle: Long, aliasUtf8: ByteArray): Boolean
}
