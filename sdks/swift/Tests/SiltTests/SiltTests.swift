import Foundation
import Silt
import XCTest

final class SiltTests: XCTestCase {
    private static var sampleIndexURL: URL!

    override class func setUp() {
        super.setUp()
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
            .appendingPathComponent("silt_swift_test_\(ProcessInfo.processInfo.processIdentifier).silt")

        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: cliPath)
        proc.arguments = ["sample", "--preset", "50", "--store", "--out", tmpURL.path]
        let pipe = Pipe()
        proc.standardOutput = pipe
        proc.standardError = pipe
        do {
            try proc.run()
            proc.waitUntilExit()
            if proc.terminationStatus != 0 {
                let output = String(data: pipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
                XCTFail("Failed to build sample .silt fixture via \(cliPath): \(output)")
            }
        } catch {
            XCTFail("Failed to launch silt CLI at \(cliPath): \(error)")
        }
        sampleIndexURL = tmpURL
    }

    override class func tearDown() {
        if let url = sampleIndexURL {
            try? FileManager.default.removeItem(at: url)
        }
        super.tearDown()
    }

    func testMmapOpenSearchTypoHighlightAndPolicy() throws {
        XCTAssertFalse(SiltIndex.version.isEmpty)
        let index = try SiltIndex(fileURL: Self.sampleIndexURL, verify: true)
        defer { index.close() }

        XCTAssertEqual(index.docCount, 50)
        XCTAssertGreaterThan(index.termCount, 0)
        try index.verify()

        let info = try index.infoJSON()
        XCTAssertTrue(info.contains("\"doc_count\":50"))

        let bounds = try index.fastFieldBoundsJSON()
        XCTAssertTrue(bounds.contains("price_yen"))

        // Japanese kana folding + stored fields + highlight + sort + facets
        let query = SiltQuery(
            q: "まぐかっぷ",
            facets: ["category"],
            sort: ["price_yen:asc"],
            limit: 5,
            attributesToRetrieve: ["title", "price_yen"],
            highlight: true
        )
        let response = try index.search(query)
        XCTAssertGreaterThan(response.totalHits, 0)
        XCTAssertFalse(response.hits.isEmpty)
        XCTAssertNotNil(response.hits.first?.fields?["title"]?.stringValue)
        XCTAssertNotNil(response.hits.first?.highlights?["title"])
        XCTAssertFalse((response.facets["category"] ?? []).isEmpty)

        // Typo tolerance ("mabcook" -> "MacBook")
        let typoResp = try index.search(SiltQuery(q: "mabcook", limit: 5))
        XCTAssertGreaterThan(typoResp.totalHits, 0)

        // SearchPolicy blocks bulk extraction and explain
        let dumpQuery = SiltQuery(q: "まぐかっぷ", limit: 500)
        XCTAssertThrowsError(try index.search(dumpQuery, policy: .strictPublic))

        // Attributes that are not public cannot be used for sorting either
        let byPrice = SiltQuery(q: "まぐかっぷ", sort: ["price_yen:asc"], limit: 5)
        var policy = SiltSearchPolicy.strictPublic
        policy.allowedAttributes = ["title"]
        XCTAssertThrowsError(try index.search(byPrice, policy: policy))
        policy.allowedQueryAttributes = ["price_yen"]
        XCTAssertGreaterThan(try index.search(byPrice, policy: policy).totalHits, 0)
    }

    func testInMemoryBytesOpenAndCorruptRejection() throws {
        let data = try Data(contentsOf: Self.sampleIndexURL)
        let index = try SiltIndex(data: data, verify: true)
        defer { index.close() }

        let resp = try index.search(SiltQuery(q: "まぐかっぷ", limit: 3))
        XCTAssertGreaterThan(resp.totalHits, 0)

        // Corrupt bytes must throw a typed SiltError, never crash.
        XCTAssertThrowsError(try SiltIndex(data: Data([0, 1, 2, 3, 4]), verify: true)) { err in
            guard case SiltError.openFailed = err else {
                XCTFail("Expected openFailed error, got \(err)")
                return
            }
        }
    }

    func testRegistryAtomicReloadAndConcurrentSearches() throws {
        let registry = try SiltRegistry()
        defer { registry.closeAll() }

        let openJSON = try registry.open(alias: "catalog", path: Self.sampleIndexURL.path, verify: true)
        XCTAssertTrue(openJSON.contains("\"status\":\"ok\""))

        // Invalid reload preserves active snapshot.
        XCTAssertThrowsError(try registry.reload(alias: "catalog", data: Data([9, 8, 7]), verify: true))

        // Concurrent queries across GCD worker threads.
        let group = DispatchGroup()
        let errLock = NSLock()
        var failures: [Error] = []
        for _ in 0..<8 {
            group.enter()
            DispatchQueue.global(qos: .userInitiated).async {
                defer { group.leave() }
                do {
                    let res = try registry.search(alias: "catalog", query: SiltQuery(q: "mabcook", limit: 5))
                    XCTAssertGreaterThan(res.totalHits, 0)
                } catch {
                    errLock.lock()
                    failures.append(error)
                    errLock.unlock()
                }
            }
        }
        group.wait()
        XCTAssertTrue(failures.isEmpty, "Concurrent search errors: \(failures)")

        let reloadJSON = try registry.reload(alias: "catalog", path: Self.sampleIndexURL.path, verify: true)
        XCTAssertTrue(reloadJSON.contains("\"replaced\":true"))
        XCTAssertTrue(try registry.close(alias: "catalog"))
        XCTAssertFalse(try registry.close(alias: "catalog"))
    }
}
