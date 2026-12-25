# Silt Swift SDK (iOS, iPadOS & macOS)

Embed Silt directly inside **iOS 15+**, **iPadOS 15+**, and **macOS 13+** apps — **no SQLite extension loading required** (Apple's system `libsqlite3` disables `sqlite3_load_extension`) and **zero external network server**.

## Architecture

- Backed by `crates/silt-ffi` (`libsilt_ffi.a` packaged as `SiltFFI.xcframework`).
- **O(1) Cold Open via `mmap`**: `SiltIndex(fileURL:)` maps `.silt` files read-only via the OS virtual memory page cache, keeping app RAM usage tiny even for 100K–1M+ document catalogs.
- **In-Memory Open for Encrypted Indexes**: `SiltIndex(data:)` accepts decrypted `Data` directly in memory (e.g. decrypted with Apple `CryptoKit` + Keychain) without writing plaintext `.silt` files to disk.
- **Thread-Safe (`Sendable`) & Zero-Downtime Reload**: Share `SiltIndex` or `SiltRegistry` across Swift `Task`s and GCD queues; `SiltRegistry.reload(alias:path:)` validates the new snapshot before atomically swapping it.
- **Panic-Safe FFI**: Every C-ABI entry point traps Rust panics via `catch_unwind` and throws a typed `SiltError`.

## Build the XCFramework (iOS + iPadOS + macOS)

On macOS with Xcode installed:

```bash
./scripts/build-xcframework.sh
```

This creates `sdks/swift/Artifacts/SiltFFI.xcframework` containing:
- `aarch64-apple-ios` (iOS / iPadOS devices)
- `aarch64-apple-ios-sim` + `x86_64-apple-ios` (iOS / iPadOS Simulator)
- `aarch64-apple-darwin` + `x86_64-apple-darwin` (macOS Apple Silicon + Intel)

Once `Artifacts/SiltFFI.xcframework` exists, `Package.swift` automatically switches to the `.binaryTarget` with no `unsafeFlags`.

## Quick Start (Swift)

```swift
import Foundation
import Silt

// 1a. Recommended (High Security): Bundle encrypted .silt, fetch 32-byte key from your API
//     into iOS/macOS Keychain, and decrypt into zeroized RAM (plaintext never touches flash):
let index = try SiltIndex(fileURL: url, key: keychainKey32Bytes, verify: true)

// 1b. Offline Passphrase mode (Argon2id + XChaCha20-Poly1305):
// let index = try SiltIndex(fileURL: url, passphrase: userPassphrase, verify: true)

// 1c. Plaintext `--no-encrypt` catalog (O(1) OS mmap):
// let index = try SiltIndex(fileURL: url, verify: true)

// 2. Run a Japanese + typo-tolerant search with facets, sorting, and highlights
let query = SiltQuery(
    q: "まぐかっぷ",
    facets: ["category"],
    sort: ["price_yen:asc"],
    limit: 20,
    attributesToRetrieve: ["title", "price_yen"],
    highlight: true
)
let response = try index.search(query)
for hit in response.hits {
    print(hit.externalId, hit.fields?["title"]?.stringValue ?? "", hit.score)
}
```

## Security Best Practices on Apple Platforms

1. **Public vs. Sensitive Data**: Never bundle proprietary or sensitive secrets inside an app `.ipa`/`.app` — any file embedded in an app bundle can be extracted by an attacker with physical device access. Keep sensitive catalogs behind `silt serve --strict-public --allowed-attributes ... --api-key ...` on a server, or omit `StoredDocs` and fetch sensitive fields over authenticated APIs by `external_id`.
2. **Downloaded User Indexes**: Store downloaded `.silt` snapshots inside `Application Support` with `URLFileProtection.complete` (iOS/iPadOS) and `isExcludedFromBackup = true`.
3. **Encrypted-at-Rest Pattern**: Encrypt the `.silt` file with `CryptoKit` (`AES.GCM`) using a Keychain-backed key, decrypt into `Data` in memory, and open with `SiltIndex(data: decryptedData, verify: true)` so plaintext never touches flash storage.

## Limits for Queries You Do Not Write

A search policy limits what a query may ask for, such as one from a web view:

```swift
var policy = SiltSearchPolicy(preset: .strictPublic)
policy.allowedAttributes = ["title", "price_yen"]
let response = try index.search(query, policy: policy)
```

A search without a policy has no limits. The [configuration guide](../../docs/configuration.md) explains policies.

## Search Log

With `SiltQuery(q: text, logRecord: true)`, the response has a `logRecord` that describes the search. The app decides whether to keep or send it. The [search log guide](../../docs/search-log.md#ios-and-android-apps) shows how, and what to declare in the App Store.

## Running Local macOS Tests

```bash
just test-swift
```
