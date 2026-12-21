import CSilt
import Foundation

/// Thread-safe, read-only Silt search index for iOS, iPadOS, and macOS applications.
///
/// Supports both O(1) `mmap` file opening (`init(fileURL:verify:)`) and in-memory byte
/// opening (`init(data:verify:)`) for CryptoKit-decrypted snapshots that never touch disk
/// in plaintext.
public final class SiltIndex: @unchecked Sendable {
    private var handle: OpaquePointer?
    private let lock = NSLock()

    /// Native `silt-ffi` library version string.
    public static var version: String {
        guard let ptr = silt_version() else { return "unknown" }
        return String(cString: ptr)
    }

    /// Opens an immutable `.silt` file via OS read-only `mmap`.
    public convenience init(fileURL: URL, verify: Bool = false) throws {
        try self.init(path: fileURL.path, verify: verify)
    }

    /// Opens an immutable `.silt` file at `path` via OS read-only `mmap`.
    public init(path: String, verify: Bool = false) throws {
        var rawHandle: OpaquePointer?
        var rawErr: UnsafeMutablePointer<CChar>?
        let status = path.withCString { cPath in
            silt_index_open(cPath, verify, &rawHandle, &rawErr)
        }
        guard status == Int32(SILT_OK.rawValue), let validHandle = rawHandle else {
            let msg = consumeOwnedCString(rawErr) ?? "failed to open index"
            throw SiltError.from(code: status, message: msg)
        }
        self.handle = validHandle
    }

    /// Opens an immutable `.silt` snapshot from in-memory `Data`.
    ///
    /// Copies the buffer into Rust-owned memory so `data` may be zeroed or discarded immediately.
    public init(data: Data, verify: Bool = false) throws {
        var rawHandle: OpaquePointer?
        var rawErr: UnsafeMutablePointer<CChar>?
        let status = data.withUnsafeBytes { rawBuf -> Int32 in
            let base = rawBuf.bindMemory(to: UInt8.self).baseAddress
            return silt_index_from_bytes(base, data.count, verify, &rawHandle, &rawErr)
        }
        guard status == Int32(SILT_OK.rawValue), let validHandle = rawHandle else {
            let msg = consumeOwnedCString(rawErr) ?? "failed to open index bytes"
            throw SiltError.from(code: status, message: msg)
        }
        self.handle = validHandle
    }

    /// Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file using a 32-byte symmetric key
    /// (HKDF-SHA256 + XChaCha20-Poly1305). Plaintext is decrypted only into zeroized RAM.
    public convenience init(fileURL: URL, key: Data, verify: Bool = false) throws {
        try self.init(path: fileURL.path, key: key, verify: verify)
    }

    /// Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file at `path` using a 32-byte key.
    public init(path: String, key: Data, verify: Bool = false) throws {
        var rawHandle: OpaquePointer?
        var rawErr: UnsafeMutablePointer<CChar>?
        let status = path.withCString { cPath in
            key.withUnsafeBytes { keyBuf -> Int32 in
                let keyPtr = keyBuf.bindMemory(to: UInt8.self).baseAddress
                return silt_index_open_with_key(cPath, keyPtr, key.count, verify, &rawHandle, &rawErr)
            }
        }
        guard status == Int32(SILT_OK.rawValue), let validHandle = rawHandle else {
            let msg = consumeOwnedCString(rawErr) ?? "failed to open encrypted index"
            throw SiltError.from(code: status, message: msg)
        }
        self.handle = validHandle
    }

    /// Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file using an Argon2id passphrase.
    public convenience init(fileURL: URL, passphrase: String, verify: Bool = false) throws {
        try self.init(path: fileURL.path, passphrase: passphrase, verify: verify)
    }

    /// Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file at `path` using an Argon2id passphrase.
    public init(path: String, passphrase: String, verify: Bool = false) throws {
        var rawHandle: OpaquePointer?
        var rawErr: UnsafeMutablePointer<CChar>?
        let status = path.withCString { cPath in
            passphrase.withCString { cPass in
                silt_index_open_with_passphrase(cPath, cPass, verify, &rawHandle, &rawErr)
            }
        }
        guard status == Int32(SILT_OK.rawValue), let validHandle = rawHandle else {
            let msg = consumeOwnedCString(rawErr) ?? "failed to open encrypted index"
            throw SiltError.from(code: status, message: msg)
        }
        self.handle = validHandle
    }

    /// Opens an encrypted or plaintext `.silt` snapshot from in-memory `Data` using a 32-byte key.
    public init(data: Data, key: Data, verify: Bool = false) throws {
        var rawHandle: OpaquePointer?
        var rawErr: UnsafeMutablePointer<CChar>?
        let status = data.withUnsafeBytes { rawBuf -> Int32 in
            let base = rawBuf.bindMemory(to: UInt8.self).baseAddress
            return key.withUnsafeBytes { keyBuf -> Int32 in
                let keyPtr = keyBuf.bindMemory(to: UInt8.self).baseAddress
                return silt_index_from_bytes_with_key(
                    base,
                    data.count,
                    keyPtr,
                    key.count,
                    verify,
                    &rawHandle,
                    &rawErr
                )
            }
        }
        guard status == Int32(SILT_OK.rawValue), let validHandle = rawHandle else {
            let msg = consumeOwnedCString(rawErr) ?? "failed to open encrypted index bytes"
            throw SiltError.from(code: status, message: msg)
        }
        self.handle = validHandle
    }

    /// Opens an encrypted or plaintext `.silt` snapshot from in-memory `Data` using an Argon2id passphrase.
    public init(data: Data, passphrase: String, verify: Bool = false) throws {
        var rawHandle: OpaquePointer?
        var rawErr: UnsafeMutablePointer<CChar>?
        let status = data.withUnsafeBytes { rawBuf -> Int32 in
            let base = rawBuf.bindMemory(to: UInt8.self).baseAddress
            return passphrase.withCString { cPass in
                silt_index_from_bytes_with_passphrase(
                    base,
                    data.count,
                    cPass,
                    verify,
                    &rawHandle,
                    &rawErr
                )
            }
        }
        guard status == Int32(SILT_OK.rawValue), let validHandle = rawHandle else {
            let msg = consumeOwnedCString(rawErr) ?? "failed to open encrypted index bytes"
            throw SiltError.from(code: status, message: msg)
        }
        self.handle = validHandle
    }

    deinit {
        close()
    }

    /// Closes the index and releases its `mmap` or memory buffer immediately.
    public func close() {
        lock.lock()
        let h = handle
        handle = nil
        lock.unlock()
        if let h {
            silt_index_close(h)
        }
    }

    /// `true` if this index was decrypted from an encrypted `SILTENC\0` envelope.
    public var isEncrypted: Bool {
        lock.lock()
        defer { lock.unlock() }
        guard let h = handle else { return false }
        return silt_index_is_encrypted(h)
    }

    /// Total number of indexed documents.
    public var docCount: UInt32 {
        lock.lock()
        defer { lock.unlock() }
        guard let h = handle else { return 0 }
        return silt_index_doc_count(h)
    }

    /// Total number of unique normalized vocabulary terms.
    public var termCount: UInt32 {
        lock.lock()
        defer { lock.unlock() }
        guard let h = handle else { return 0 }
        return silt_index_term_count(h)
    }

    /// Verifies the full payload and every TOC section CRC32C checksum.
    public func verify() throws {
        try withHandle { h in
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = silt_index_verify(h, &rawErr)
            if status != Int32(SILT_OK.rawValue) {
                let msg = consumeOwnedCString(rawErr) ?? "checksum verification failed"
                throw SiltError.from(code: status, message: msg)
            }
        }
    }

    /// Returns diagnostic index metadata as a JSON string.
    public func infoJSON() throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = silt_index_info(h, &rawOut, &rawErr)
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to read index info"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Returns numeric Fast Field `{ field: { min, max } }` bounds as a JSON string.
    public func fastFieldBoundsJSON() throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = silt_index_fast_field_bounds(h, &rawOut, &rawErr)
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to read fast field bounds"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Executes a raw query JSON string and returns the response JSON string.
    public func searchJSON(_ queryJSON: String, policyJSON: String? = nil) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status: Int32 = queryJSON.withCString { cQuery in
                if let policyJSON {
                    return policyJSON.withCString { cPolicy in
                        silt_index_search_with_policy(h, cQuery, cPolicy, &rawOut, &rawErr)
                    }
                } else {
                    return silt_index_search(h, cQuery, &rawOut, &rawErr)
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "search failed"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Executes a typed `SiltQuery` and decodes the `SiltSearchResponse`.
    public func search(
        _ query: SiltQuery,
        policy: SiltSearchPolicy? = nil
    ) throws -> SiltSearchResponse {
        let encoder = JSONEncoder()
        let queryData = try encoder.encode(query)
        guard let queryStr = String(data: queryData, encoding: .utf8) else {
            throw SiltError.invalidUTF8("failed to encode query JSON as UTF-8")
        }
        let policyStr: String?
        if let policy {
            let policyData = try encoder.encode(policy)
            policyStr = String(data: policyData, encoding: .utf8)
        } else {
            policyStr = nil
        }
        let responseStr = try searchJSON(queryStr, policyJSON: policyStr)
        guard let responseData = responseStr.data(using: .utf8) else {
            throw SiltError.invalidUTF8("search response was not valid UTF-8")
        }
        return try JSONDecoder().decode(SiltSearchResponse.self, from: responseData)
    }

    private func withHandle<T>(_ body: (OpaquePointer) throws -> T) throws -> T {
        lock.lock()
        defer { lock.unlock() }
        guard let h = handle else {
            throw SiltError.closed
        }
        return try body(h)
    }
}
