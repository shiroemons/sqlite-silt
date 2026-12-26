import Foundation
import Silt

@main
struct SiltSmokeTest {
    static func assertTrue(_ cond: Bool, _ msg: String) {
        if !cond {
            fputs("FAIL: \(msg)\n", stderr)
            exit(1)
        }
    }

    static func main() throws {
        let packageRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let workspaceRoot = packageRoot
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let debugCli = workspaceRoot.appendingPathComponent("target/debug/silt")
        let releaseCli = workspaceRoot.appendingPathComponent("target/release/silt")
        let cliPath = FileManager.default.isExecutableFile(atPath: debugCli.path)
            ? debugCli.path
            : releaseCli.path

        let tmpURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("silt_swift_smoke_\(ProcessInfo.processInfo.processIdentifier).silt")
        defer { try? FileManager.default.removeItem(at: tmpURL) }

        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: cliPath)
        proc.arguments = ["sample", "--preset", "50", "--store", "--out", tmpURL.path]
        try proc.run()
        proc.waitUntilExit()
        assertTrue(proc.terminationStatus == 0, "silt sample failed")

        // 1. Version & mmap open + verify
        assertTrue(!SiltIndex.version.isEmpty, "version empty")
        let index = try SiltIndex(fileURL: tmpURL, verify: true)
        assertTrue(index.docCount == 50, "expected 50 docs, got \(index.docCount)")
        assertTrue(index.termCount > 0, "expected >0 terms")
        try index.verify()
        let info = try index.infoJSON()
        assertTrue(info.contains("\"doc_count\":50"), "info missing doc_count")
        let bounds = try index.fastFieldBoundsJSON()
        assertTrue(bounds.contains("price_yen"), "bounds missing price_yen")

        // 2. Japanese kana folding + facets + sort + stored fields + highlight
        let resp = try index.search(SiltQuery(
            q: "まぐかっぷ",
            facets: ["category"],
            sort: ["price_yen:asc"],
            limit: 5,
            attributesToRetrieve: ["title", "price_yen"],
            highlight: true
        ))
        assertTrue(resp.totalHits > 0, "expected Japanese hits")
        assertTrue(resp.hits.first?.fields?["title"]?.stringValue != nil, "expected stored title")
        assertTrue(resp.hits.first?.highlights?["title"] != nil, "expected highlight")
        assertTrue(!(resp.facets["category"] ?? []).isEmpty, "expected category facets")

        // 3. Typo tolerance
        let typoResp = try index.search(SiltQuery(q: "mabcook", limit: 5))
        assertTrue(typoResp.totalHits > 0, "expected typo hits for mabcook")

        // 3b. A record of the search for a log, one line of JSON each
        let logged = try index.search(SiltQuery(q: "ﾏｸﾞｶｯﾌﾟ", limit: 5, clickAnalytics: true, logRecord: true))
        assertTrue(logged.logRecord?.event == "search", "expected a log record")
        assertTrue(logged.logRecord?.queryNormalized == "まぐかっぷ", "expected the normalized query")
        assertTrue(logged.logRecord?.totalHits == logged.totalHits, "expected the hits of the search")
        assertTrue(logged.logRecord?.hitIds == logged.hits.map { String($0.externalId) }, "expected the IDs of the hits")
        assertTrue(logged.queryId != nil && logged.logRecord?.queryId == logged.queryId, "expected the ID for clicks")
        assertTrue(logged.logRecord?.siltVersion == SiltIndex.version, "expected the version that searched")
        let line = String(decoding: try JSONEncoder().encode(logged.logRecord), as: UTF8.self)
        assertTrue(line.contains("\"event\":\"search\"") && !line.contains("\n"), "expected one line of JSON")
        assertTrue(resp.logRecord == nil, "records are only for queries that ask for them")

        // 4. SearchPolicy strictPublic blocks bulk dump
        var blocked = false
        do {
            _ = try index.search(SiltQuery(q: "まぐかっぷ", limit: 500), policy: .strictPublic)
        } catch SiltError.invalidQuery {
            blocked = true
        }
        assertTrue(blocked, "strictPublic must block limit=500")

        // Attributes that are not public cannot be used for sorting either
        let byPrice = SiltQuery(q: "まぐかっぷ", sort: ["price_yen:asc"], limit: 5)
        var policy = SiltSearchPolicy.strictPublic
        policy.allowedAttributes = ["title"]
        blocked = false
        do {
            _ = try index.search(byPrice, policy: policy)
        } catch SiltError.invalidQuery {
            blocked = true
        }
        assertTrue(blocked, "sorting by an attribute that is not public must be refused")
        policy.allowedQueryAttributes = ["price_yen"]
        let sorted = try index.search(byPrice, policy: policy)
        assertTrue(sorted.totalHits > 0, "expected hits sorted by a query-only attribute")

        // A preset comes with its limits, and the strict one with the need to decide what is public
        blocked = false
        do {
            _ = try index.search(SiltQuery(q: "まぐかっぷ"), policy: SiltSearchPolicy(preset: .strictPublic))
        } catch SiltError.invalidQuery {
            blocked = true
        }
        assertTrue(blocked, "a strict policy must say which attributes are public")
        let preset = SiltSearchPolicy(preset: .strictPublic, maxOffset: 5_000, allowedAttributes: ["title"])
        let deep = try index.search(SiltQuery(q: "まぐかっぷ", limit: 50, offset: 4_950), policy: preset)
        assertTrue(deep.hits.isEmpty && deep.totalHits > 0, "the window must reach as far as the offset")
        index.close()

        // 5. In-memory Data open (CryptoKit decryption pattern) + corrupt rejection
        let bytes = try Data(contentsOf: tmpURL)
        let memIndex = try SiltIndex(data: bytes, verify: true)
        let memResp = try memIndex.search(SiltQuery(q: "まぐかっぷ", limit: 3))
        assertTrue(memResp.totalHits > 0, "expected in-memory hits")
        memIndex.close()

        var corruptRejected = false
        do {
            _ = try SiltIndex(data: Data([0, 1, 2, 3, 4]), verify: true)
        } catch SiltError.openFailed {
            corruptRejected = true
        }
        assertTrue(corruptRejected, "corrupt bytes must throw openFailed")

        // 6. Registry concurrent search + atomic reload
        let reg = try SiltRegistry()
        defer { reg.closeAll() }
        _ = try reg.open(alias: "catalog", path: tmpURL.path, verify: true)
        let group = DispatchGroup()
        let errLock = NSLock()
        var errors: [Error] = []
        for _ in 0..<8 {
            group.enter()
            DispatchQueue.global(qos: .userInitiated).async {
                defer { group.leave() }
                do {
                    let r = try reg.search(alias: "catalog", query: SiltQuery(q: "mabcook", limit: 5))
                    if r.totalHits == 0 {
                        throw SiltError.internalError("expected typo hit")
                    }
                } catch {
                    errLock.lock()
                    errors.append(error)
                    errLock.unlock()
                }
            }
        }
        group.wait()
        assertTrue(errors.isEmpty, "concurrent registry search errors: \(errors)")
        let reloaded = try reg.reload(alias: "catalog", path: tmpURL.path, verify: true)
        assertTrue(reloaded.contains("\"replaced\":true"), "expected replaced=true on reload")
        assertTrue(try reg.close(alias: "catalog"), "expected close=true")

        // 7. Encrypted .silt (Mode A: 32-byte Keychain-style raw key + HKDF-SHA256)
        let encRawURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("silt_swift_enc_raw_\(ProcessInfo.processInfo.processIdentifier).silt")
        let encRawKeyURL = URL(fileURLWithPath: encRawURL.path + ".key")
        defer {
            try? FileManager.default.removeItem(at: encRawURL)
            try? FileManager.default.removeItem(at: encRawKeyURL)
        }
        let procEncRaw = Process()
        procEncRaw.executableURL = URL(fileURLWithPath: cliPath)
        procEncRaw.arguments = ["sample", "--preset", "30", "--store", "--encrypt", "--out", encRawURL.path]
        try procEncRaw.run()
        procEncRaw.waitUntilExit()
        assertTrue(procEncRaw.terminationStatus == 0, "silt sample --encrypt failed")

        let keyHex = try String(contentsOf: encRawKeyURL, encoding: .utf8)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        var rawKeyBytes = Data()
        var hexIdx = keyHex.startIndex
        while hexIdx < keyHex.endIndex {
            let nextIdx = keyHex.index(hexIdx, offsetBy: 2)
            if let byte = UInt8(keyHex[hexIdx..<nextIdx], radix: 16) {
                rawKeyBytes.append(byte)
            }
            hexIdx = nextIdx
        }
        assertTrue(rawKeyBytes.count == 32, "expected 32-byte key from .key file")

        var unkeyedRejected = false
        do {
            _ = try SiltIndex(fileURL: encRawURL, verify: true)
        } catch SiltError.openFailed {
            unkeyedRejected = true
        }
        assertTrue(unkeyedRejected, "opening encrypted .silt without key must fail")

        let encRawIndex = try SiltIndex(fileURL: encRawURL, key: rawKeyBytes, verify: true)
        assertTrue(encRawIndex.isEncrypted, "expected isEncrypted == true")
        let encRawResp = try encRawIndex.search(SiltQuery(q: "まぐかっぷ", limit: 5))
        assertTrue(encRawResp.totalHits > 0, "expected hits from HKDF-encrypted .silt")
        encRawIndex.close()

        // 8. Encrypted .silt (Mode B: offline Argon2id passphrase)
        let encPassURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("silt_swift_enc_pass_\(ProcessInfo.processInfo.processIdentifier).silt")
        defer { try? FileManager.default.removeItem(at: encPassURL) }
        let procEncPass = Process()
        procEncPass.executableURL = URL(fileURLWithPath: cliPath)
        procEncPass.arguments = [
            "sample", "--preset", "30", "--store",
            "--passphrase", "swift-offline-passphrase-2026",
            "--out", encPassURL.path,
        ]
        try procEncPass.run()
        procEncPass.waitUntilExit()
        assertTrue(procEncPass.terminationStatus == 0, "silt sample --passphrase failed")

        let encPassIndex = try SiltIndex(
            fileURL: encPassURL,
            passphrase: "swift-offline-passphrase-2026",
            verify: true
        )
        assertTrue(encPassIndex.isEncrypted, "expected isEncrypted == true for Argon2id")
        let encPassResp = try encPassIndex.search(SiltQuery(q: "mabcook", limit: 5))
        assertTrue(encPassResp.totalHits > 0, "expected hits from Argon2id-encrypted .silt")
        encPassIndex.close()

        var wrongPassRejected = false
        do {
            _ = try SiltIndex(fileURL: encPassURL, passphrase: "wrong-passphrase", verify: true)
        } catch SiltError.openFailed {
            wrongPassRejected = true
        }
        assertTrue(wrongPassRejected, "wrong passphrase must fail authentication")

        print("Swift SDK smoke test PASSED (version=\(SiltIndex.version), docs=50, concurrent=8, encrypted=HKDF+Argon2id)")
    }
}
