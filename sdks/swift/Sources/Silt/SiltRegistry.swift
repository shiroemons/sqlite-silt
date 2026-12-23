import CSilt
import Foundation

/// Thread-safe multi-index registry supporting atomic zero-downtime snapshot reloads.
public final class SiltRegistry: @unchecked Sendable {
    private var handle: OpaquePointer?
    private let lock = ReadWriteLock()

    public init() throws {
        guard let h = silt_registry_new() else {
            throw SiltError.internalError("failed to allocate SiltRegistry")
        }
        self.handle = h
    }

    deinit {
        closeAll()
    }

    /// Releases the entire registry and all open index handles.
    public func closeAll() {
        let h = lock.write {
            defer { handle = nil }
            return handle
        }
        if let h {
            silt_registry_free(h)
        }
    }

    /// Opens a `.silt` file via `mmap` under `alias`.
    @discardableResult
    public func open(alias: String, path: String, verify: Bool = false) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                path.withCString { cPath in
                    silt_registry_open(h, cAlias, cPath, verify, &rawOut, &rawErr)
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to open alias"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Opens an in-memory `.silt` snapshot under `alias`.
    @discardableResult
    public func open(alias: String, data: Data, verify: Bool = false) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                data.withUnsafeBytes { rawBuf -> Int32 in
                    let base = rawBuf.bindMemory(to: UInt8.self).baseAddress
                    return silt_registry_open_bytes(h, cAlias, base, data.count, verify, &rawOut, &rawErr)
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to open alias from bytes"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Atomically reloads `alias` from a new `.silt` file path without blocking readers.
    @discardableResult
    public func reload(alias: String, path: String, verify: Bool = false) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                path.withCString { cPath in
                    silt_registry_reload(h, cAlias, cPath, verify, &rawOut, &rawErr)
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to reload alias"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Atomically reloads `alias` from in-memory `.silt` bytes without blocking readers.
    @discardableResult
    public func reload(alias: String, data: Data, verify: Bool = false) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                data.withUnsafeBytes { rawBuf -> Int32 in
                    let base = rawBuf.bindMemory(to: UInt8.self).baseAddress
                    return silt_registry_reload_bytes(h, cAlias, base, data.count, verify, &rawOut, &rawErr)
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to reload alias from bytes"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Opens an encrypted `.silt` file under `alias` using a 32-byte key (HKDF-SHA256).
    @discardableResult
    public func open(alias: String, path: String, key: Data, verify: Bool = false) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                path.withCString { cPath in
                    key.withUnsafeBytes { keyBuf -> Int32 in
                        let keyPtr = keyBuf.bindMemory(to: UInt8.self).baseAddress
                        return silt_registry_open_with_key(
                            h, cAlias, cPath, keyPtr, key.count, verify, &rawOut, &rawErr
                        )
                    }
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to open encrypted alias"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Opens an encrypted `.silt` file under `alias` using an Argon2id passphrase.
    @discardableResult
    public func open(
        alias: String,
        path: String,
        passphrase: String,
        verify: Bool = false
    ) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                path.withCString { cPath in
                    passphrase.withCString { cPass in
                        silt_registry_open_with_passphrase(
                            h, cAlias, cPath, cPass, verify, &rawOut, &rawErr
                        )
                    }
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to open encrypted alias"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Atomically reloads an encrypted `.silt` file under `alias` using a 32-byte key.
    @discardableResult
    public func reload(alias: String, path: String, key: Data, verify: Bool = false) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                path.withCString { cPath in
                    key.withUnsafeBytes { keyBuf -> Int32 in
                        let keyPtr = keyBuf.bindMemory(to: UInt8.self).baseAddress
                        return silt_registry_reload_with_key(
                            h, cAlias, cPath, keyPtr, key.count, verify, &rawOut, &rawErr
                        )
                    }
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to reload encrypted alias"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Atomically reloads an encrypted `.silt` file under `alias` using an Argon2id passphrase.
    @discardableResult
    public func reload(
        alias: String,
        path: String,
        passphrase: String,
        verify: Bool = false
    ) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                path.withCString { cPath in
                    passphrase.withCString { cPass in
                        silt_registry_reload_with_passphrase(
                            h, cAlias, cPath, cPass, verify, &rawOut, &rawErr
                        )
                    }
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to reload encrypted alias"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Executes a raw query JSON string against `alias`.
    public func searchJSON(
        alias: String,
        queryJSON: String,
        policyJSON: String? = nil
    ) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status: Int32 = alias.withCString { cAlias in
                queryJSON.withCString { cQuery in
                    if let policyJSON {
                        return policyJSON.withCString { cPolicy in
                            silt_registry_search_with_policy(h, cAlias, cQuery, cPolicy, &rawOut, &rawErr)
                        }
                    } else {
                        return silt_registry_search(h, cAlias, cQuery, &rawOut, &rawErr)
                    }
                }
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "search failed"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Executes a typed `SiltQuery` against `alias`.
    public func search(
        alias: String,
        query: SiltQuery,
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
        let responseStr = try searchJSON(alias: alias, queryJSON: queryStr, policyJSON: policyStr)
        guard let responseData = responseStr.data(using: .utf8) else {
            throw SiltError.invalidUTF8("search response was not valid UTF-8")
        }
        return try JSONDecoder().decode(SiltSearchResponse.self, from: responseData)
    }

    /// Returns metadata JSON for `alias`.
    public func infoJSON(alias: String) throws -> String {
        try withHandle { h in
            var rawOut: UnsafeMutablePointer<CChar>?
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                silt_registry_info(h, cAlias, &rawOut, &rawErr)
            }
            guard status == Int32(SILT_OK.rawValue), let out = consumeOwnedCString(rawOut) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to read alias info"
                throw SiltError.from(code: status, message: msg)
            }
            return out
        }
    }

    /// Unregisters `alias` from the registry, returning `true` if it existed.
    @discardableResult
    public func close(alias: String) throws -> Bool {
        try withHandle { h in
            var closed = false
            var rawErr: UnsafeMutablePointer<CChar>?
            let status = alias.withCString { cAlias in
                silt_registry_close(h, cAlias, &closed, &rawErr)
            }
            guard status == Int32(SILT_OK.rawValue) else {
                let msg = consumeOwnedCString(rawErr) ?? "failed to close alias"
                throw SiltError.from(code: status, message: msg)
            }
            return closed
        }
    }

    private func withHandle<T>(_ body: (OpaquePointer) throws -> T) throws -> T {
        try lock.read {
            guard let h = handle else {
                throw SiltError.closed
            }
            return try body(h)
        }
    }
}
