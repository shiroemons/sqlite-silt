# Silt Android SDK (Kotlin / Java via JNI)

Embed Silt directly inside **Android (API 24+)** apps using pure-Rust JNI (`libsilt_ffi.so`) — **no SQLite extension loading required** and **16 KB ELF page-size compliant** for Android 15+ / Google Play.

## Architecture

- Backed by `crates/silt-ffi` (`jni` feature) with zero third-party JNI dependencies.
- **Unicode / ART CheckJNI Safe**: All query, response, path, and policy strings cross JNI as standard UTF-8 `ByteArray`s instead of Modified UTF-8 `jstring`s, avoiding ART CheckJNI crashes on 4-byte Unicode (emoji, CJK Extension B kanji).
- **O(1) `mmap` or In-Memory Bytes**:
  - `SiltIndex.openFile(file)` memory-maps immutable `.silt` files from `context.filesDir` for near-zero heap overhead.
  - `SiltIndex.openBytes(bytes)` opens snapshots from `assets` or in-memory decrypted byte arrays (e.g. Android Keystore + AES-GCM) without writing plaintext to storage.
- **Thread-Safe & Panic-Safe**: Share a single `SiltIndex` or `SiltRegistry` across `Dispatchers.Default` coroutines. Every JNI entry point traps panics via `catch_unwind` and throws a Java exception instead of crashing ART.

## Build Native Android Libraries (`jniLibs`)

Install `cargo-ndk` and Android NDK r27+, then run:

```bash
./scripts/build-android.sh
```

This populates `sdks/android/src/main/jniLibs/` with 16 KB page-aligned binaries:
- `arm64-v8a/libsilt_ffi.so`
- `armeabi-v7a/libsilt_ffi.so`
- `x86_64/libsilt_ffi.so`

## Quick Start (Kotlin + Coroutines)

```kotlin
import io.siltsearch.SiltIndex
import io.siltsearch.SiltSearchPolicy
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File

// 1a. Recommended (High Security): Bundle encrypted .silt, fetch 32-byte key from your API
//     into Android Keystore, and decrypt into zeroized RAM (plaintext never touches flash):
val indexFile = File(context.filesDir, "catalog_v1.silt")
val index = SiltIndex.openFile(indexFile, key = keystoreKey32Bytes, verify = true)

// 1b. Offline Passphrase mode (Argon2id + XChaCha20-Poly1305):
// val index = SiltIndex.openFile(indexFile, passphrase = userPassphrase, verify = true)

// 1c. Plaintext `--no-encrypt` catalog (O(1) OS mmap):
// val index = SiltIndex.openFile(indexFile, verify = true)

// 2. Run search off the main thread
val responseJson = withContext(Dispatchers.Default) {
    index.searchJson(
        queryJson = """{"q":"まぐかっぷ","facets":["category"],"limit":20,"highlight":true}""",
        policy = SiltSearchPolicy.STRICT_PUBLIC,
    )
}

// 3. Close when done (or use `index.use { ... }`)
index.close()
```

## Security Best Practices on Android

1. **Private App Storage**: Store downloaded `.silt` snapshots in `context.filesDir` (mode `0600` app-private), never on shared external storage (`/sdcard`).
2. **Encrypted-at-Rest Pattern**: Encrypt `.silt` snapshots with Android Keystore (`AES/GCM/NoPadding`), decrypt in memory into a `ByteArray`, open with `SiltIndex.openBytes(bytes, verify = true)`, and zero the temporary `ByteArray` (`bytes.fill(0)`) immediately afterward.
3. **Never Bundle Proprietary Secrets in APK/AAB**: Any file inside `assets/` can be extracted from an APK. Keep confidential catalogs on a backend running `silt serve --strict-public --allowed-attributes ... --api-key ...`.
4. **R8 / ProGuard**: `consumer-rules.pro` automatically preserves `io.siltsearch.SiltNative` JNI methods.

## Search Log

With `"log_record":true` in the query, the response has a `log_record` that describes the search. The app decides whether to keep or send it. The [search log guide](../../docs/search-log.md#ios-and-android-apps) shows how, and what to declare on Google Play.
