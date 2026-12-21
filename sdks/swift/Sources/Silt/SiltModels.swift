import Foundation

/// Any JSON value decoded from stored document fields (`SearchHit.fields`).
public enum SiltJSONValue: Codable, Sendable, Equatable {
    case string(String)
    case int(Int64)
    case double(Double)
    case bool(Bool)
    case array([SiltJSONValue])
    case object([String: SiltJSONValue])
    case null

    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() {
            self = .null
        } else if let b = try? container.decode(Bool.self) {
            self = .bool(b)
        } else if let i = try? container.decode(Int64.self) {
            self = .int(i)
        } else if let d = try? container.decode(Double.self) {
            self = .double(d)
        } else if let s = try? container.decode(String.self) {
            self = .string(s)
        } else if let arr = try? container.decode([SiltJSONValue].self) {
            self = .array(arr)
        } else if let obj = try? container.decode([String: SiltJSONValue].self) {
            self = .object(obj)
        } else {
            throw DecodingError.dataCorruptedError(
                in: container,
                debugDescription: "Unsupported JSON value"
            )
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .string(let s): try container.encode(s)
        case .int(let i): try container.encode(i)
        case .double(let d): try container.encode(d)
        case .bool(let b): try container.encode(b)
        case .array(let a): try container.encode(a)
        case .object(let o): try container.encode(o)
        case .null: try container.encodeNil()
        }
    }

    /// Convenience accessor for string values.
    public var stringValue: String? {
        if case .string(let s) = self { return s }
        return nil
    }

    /// Convenience accessor for integer values.
    public var intValue: Int64? {
        if case .int(let i) = self { return i }
        return nil
    }
}

/// Numeric range filter predicate (`gte` / `gt` / `lte` / `lt`).
public struct SiltNumericRange: Codable, Sendable, Equatable {
    public var gte: Double?
    public var gt: Double?
    public var lte: Double?
    public var lt: Double?

    public init(gte: Double? = nil, gt: Double? = nil, lte: Double? = nil, lt: Double? = nil) {
        self.gte = gte
        self.gt = gt
        self.lte = lte
        self.lt = lt
    }
}

/// Single filter predicate value in `SiltQuery.filter`.
public enum SiltFilterPredicate: Codable, Sendable, Equatable {
    case ints([Int64])
    case strings([String])
    case range(SiltNumericRange)

    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if let ints = try? container.decode([Int64].self) {
            self = .ints(ints)
        } else if let strings = try? container.decode([String].self) {
            self = .strings(strings)
        } else if let range = try? container.decode(SiltNumericRange.self) {
            self = .range(range)
        } else {
            throw DecodingError.dataCorruptedError(
                in: container,
                debugDescription: "Expected integer array, string array, or numeric range object"
            )
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .ints(let ints): try container.encode(ints)
        case .strings(let strings): try container.encode(strings)
        case .range(let range): try container.encode(range)
        }
    }
}

/// Top-window organic diversity configuration.
public struct SiltDiversityConfig: Codable, Sendable, Equatable {
    public var field: String
    public var maxPerWindow: Int
    public var window: Int

    enum CodingKeys: String, CodingKey {
        case field
        case maxPerWindow = "max_per_window"
        case window
    }

    public init(field: String, maxPerWindow: Int, window: Int) {
        self.field = field
        self.maxPerWindow = maxPerWindow
        self.window = window
    }
}

/// Structured Silt search query matching `docs/query-spec.md`.
public struct SiltQuery: Codable, Sendable, Equatable {
    public var q: String
    public var filter: [String: SiltFilterPredicate]?
    public var facets: [String]?
    public var facetLimit: Int?
    public var sort: [String]?
    public var boost: [String: Double]?
    public var affinity: [String: Double]?
    public var diversity: SiltDiversityConfig?
    public var pin: [Int64]?
    public var exclude: [Int64]?
    public var limit: Int?
    public var offset: Int?
    public var candidateLimit: Int?
    public var explain: Bool?
    public var attributesToRetrieve: [String]?
    public var highlight: Bool?
    public var highlightPreTag: String?
    public var highlightPostTag: String?

    enum CodingKeys: String, CodingKey {
        case q, filter, facets, sort, boost, affinity, diversity, pin, exclude, limit, offset, explain, highlight
        case facetLimit = "facet_limit"
        case candidateLimit = "candidate_limit"
        case attributesToRetrieve = "attributes_to_retrieve"
        case highlightPreTag = "highlight_pre_tag"
        case highlightPostTag = "highlight_post_tag"
    }

    public init(
        q: String = "",
        filter: [String: SiltFilterPredicate]? = nil,
        facets: [String]? = nil,
        facetLimit: Int? = nil,
        sort: [String]? = nil,
        boost: [String: Double]? = nil,
        affinity: [String: Double]? = nil,
        diversity: SiltDiversityConfig? = nil,
        pin: [Int64]? = nil,
        exclude: [Int64]? = nil,
        limit: Int? = nil,
        offset: Int? = nil,
        candidateLimit: Int? = nil,
        explain: Bool? = nil,
        attributesToRetrieve: [String]? = nil,
        highlight: Bool? = nil,
        highlightPreTag: String? = nil,
        highlightPostTag: String? = nil
    ) {
        self.q = q
        self.filter = filter
        self.facets = facets
        self.facetLimit = facetLimit
        self.sort = sort
        self.boost = boost
        self.affinity = affinity
        self.diversity = diversity
        self.pin = pin
        self.exclude = exclude
        self.limit = limit
        self.offset = offset
        self.candidateLimit = candidateLimit
        self.explain = explain
        self.attributesToRetrieve = attributesToRetrieve
        self.highlight = highlight
        self.highlightPreTag = highlightPreTag
        self.highlightPostTag = highlightPostTag
    }
}

/// Anti-scraping and anti-DoS query policy matching `silt_engine::SearchPolicy`.
public struct SiltSearchPolicy: Codable, Sendable, Equatable {
    public var maxQueryBytes: Int?
    public var maxQueryTokens: Int?
    public var maxLimit: Int?
    public var maxOffset: Int?
    public var maxTotalWindow: Int?
    public var maxCandidateLimit: Int?
    public var maxFacetLimit: Int?
    public var maxFacets: Int?
    public var maxFilters: Int?
    public var allowEmptyQuery: Bool?
    public var allowExplain: Bool?
    public var allowCustomHighlightTags: Bool?
    public var allowedAttributes: [String]?

    enum CodingKeys: String, CodingKey {
        case maxQueryBytes = "max_query_bytes"
        case maxQueryTokens = "max_query_tokens"
        case maxLimit = "max_limit"
        case maxOffset = "max_offset"
        case maxTotalWindow = "max_total_window"
        case maxCandidateLimit = "max_candidate_limit"
        case maxFacetLimit = "max_facet_limit"
        case maxFacets = "max_facets"
        case maxFilters = "max_filters"
        case allowEmptyQuery = "allow_empty_query"
        case allowExplain = "allow_explain"
        case allowCustomHighlightTags = "allow_custom_highlight_tags"
        case allowedAttributes = "allowed_attributes"
    }

    public init(
        maxQueryBytes: Int? = nil,
        maxQueryTokens: Int? = nil,
        maxLimit: Int? = nil,
        maxOffset: Int? = nil,
        maxTotalWindow: Int? = nil,
        maxCandidateLimit: Int? = nil,
        maxFacetLimit: Int? = nil,
        maxFacets: Int? = nil,
        maxFilters: Int? = nil,
        allowEmptyQuery: Bool? = nil,
        allowExplain: Bool? = nil,
        allowCustomHighlightTags: Bool? = nil,
        allowedAttributes: [String]? = nil
    ) {
        self.maxQueryBytes = maxQueryBytes
        self.maxQueryTokens = maxQueryTokens
        self.maxLimit = maxLimit
        self.maxOffset = maxOffset
        self.maxTotalWindow = maxTotalWindow
        self.maxCandidateLimit = maxCandidateLimit
        self.maxFacetLimit = maxFacetLimit
        self.maxFacets = maxFacets
        self.maxFilters = maxFilters
        self.allowEmptyQuery = allowEmptyQuery
        self.allowExplain = allowExplain
        self.allowCustomHighlightTags = allowCustomHighlightTags
        self.allowedAttributes = allowedAttributes
    }

    /// Hardened preset blocking bulk dumps, deep pagination, `explain`, and custom highlight tags.
    public static let strictPublic = SiltSearchPolicy(
        maxQueryBytes: 256,
        maxQueryTokens: 16,
        maxLimit: 50,
        maxOffset: 500,
        maxTotalWindow: 500,
        maxCandidateLimit: 1_000,
        maxFacetLimit: 50,
        maxFacets: 10,
        maxFilters: 16,
        allowEmptyQuery: false,
        allowExplain: false,
        allowCustomHighlightTags: false,
        allowedAttributes: nil
    )
}

/// Single facet count bucket returned by `SiltSearchResponse`.
public struct SiltFacetBucket: Codable, Sendable, Equatable {
    public let value: Int64
    public let label: String?
    public let count: UInt64
}

/// Single ranked search hit returned by `SiltSearchResponse`.
public struct SiltSearchHit: Codable, Sendable, Equatable {
    public let docId: UInt32
    public let externalId: Int64
    public let score: Double
    public let pinned: Bool
    public let fields: [String: SiltJSONValue]?
    public let highlights: [String: String]?

    enum CodingKeys: String, CodingKey {
        case docId = "doc_id"
        case externalId = "external_id"
        case score, pinned, fields, highlights
    }
}

/// Hierarchical facet definition persisted in `.silt` index metadata (`info.hierarchical_facets`).
public struct SiltHierarchicalFacetMeta: Codable, Sendable, Equatable {
    public let name: String
    public let attributes: [String]
    public let separator: String

    public init(name: String, attributes: [String], separator: String = " > ") {
        self.name = name
        self.attributes = attributes
        self.separator = separator
    }
}

/// Full search response returned by `SiltIndex.search(_:policy:)`.
public struct SiltSearchResponse: Codable, Sendable, Equatable {
    public let hits: [SiltSearchHit]
    public let totalHits: UInt64
    public let facets: [String: [SiltFacetBucket]]

    enum CodingKeys: String, CodingKey {
        case hits
        case totalHits = "total_hits"
        case facets
    }
}
