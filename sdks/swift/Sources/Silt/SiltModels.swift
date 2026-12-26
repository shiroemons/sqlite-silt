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

/// Numeric range filter predicate (`gte` / `gt` / `lte` / `lt` / `ne`).
public struct SiltNumericRange: Codable, Sendable, Equatable {
    public var gte: Double?
    public var gt: Double?
    public var lte: Double?
    public var lt: Double?
    public var ne: Double?

    public init(
        gte: Double? = nil,
        gt: Double? = nil,
        lte: Double? = nil,
        lt: Double? = nil,
        ne: Double? = nil
    ) {
        self.gte = gte
        self.gt = gt
        self.lte = lte
        self.lt = lt
        self.ne = ne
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

/// Geographic coordinate pair (`lat`, `lng`).
public struct SiltGeoPoint: Codable, Sendable, Equatable {
    public var lat: Double
    public var lng: Double

    public init(lat: Double, lng: Double) {
        self.lat = lat
        self.lng = lng
    }
}

/// Matched document coordinates and raw Haversine distance in meters (`_rankingInfo.matchedGeoLocation`).
public struct SiltMatchedGeoLocation: Codable, Sendable, Equatable {
    public let lat: Double
    public let lng: Double
    public let distance: UInt64
}

/// Query-scoped numeric Fast Field summary statistics (`facets_stats`).
public struct SiltFacetStats: Codable, Sendable, Equatable {
    public let min: Double
    public let max: Double
    public let avg: Double
    public let sum: Double
}

/// Per-hit ranking diagnostics returned when `getRankingInfo` is `true`.
public struct SiltRankingInfo: Codable, Sendable, Equatable {
    public let nbTypos: UInt32
    public let firstMatchedWord: UInt32
    public let nbExactWords: UInt32
    public let words: UInt32
    public let filters: UInt32
    public let promoted: Bool
    public let score: Double
    public let geoDistance: UInt64?
    public let geoPrecision: UInt64?
    public let matchedGeoLocation: SiltMatchedGeoLocation?
}

/// Structured Silt search query matching `docs/query-spec.md`.
public struct SiltQuery: Codable, Sendable, Equatable {
    public var q: String
    public var filter: [String: SiltFilterPredicate]?
    public var filters: String?
    public var facets: [String]?
    public var facetStats: [String]?
    public var facetLimit: Int?
    public var facetQuery: String?
    public var sortFacetValuesBy: String?
    public var sort: [String]?
    public var boost: [String: Double]?
    public var affinity: [String: Double]?
    public var diversity: SiltDiversityConfig?
    public var distinct: SiltJSONValue?
    public var attributeForDistinct: String?
    public var pin: [Int64]?
    public var exclude: [Int64]?
    public var limit: Int?
    public var offset: Int?
    public var candidateLimit: Int?
    public var explain: Bool?
    public var attributesToRetrieve: [String]?
    public var attributesToHighlight: [String]?
    public var highlight: Bool?
    public var highlightPreTag: String?
    public var highlightPostTag: String?
    public var attributesToSnippet: [String]?
    public var snippetEllipsisText: String?
    public var restrictSearchableAttributes: [String]?
    public var typoTolerance: SiltJSONValue?
    public var queryType: String?
    public var matchAllTerms: Bool?
    public var removeWordsIfNoResults: String?
    public var optionalWords: [String]?
    public var enableSynonyms: Bool?
    public var enableRules: Bool?
    public var ruleContexts: [String]?
    public var getRankingInfo: Bool?
    public var clickAnalytics: Bool?
    /// Adds `logRecord` to the response.
    public var logRecord: Bool?
    public var aroundLatLng: SiltGeoPoint?
    public var aroundRadius: SiltJSONValue?
    public var aroundPrecision: SiltJSONValue?
    public var minimumAroundRadius: UInt64?
    public var insideBoundingBox: [[Double]]?
    public var insidePolygon: [[Double]]?
    public var advancedSyntax: Bool?
    public var relevancyStrictness: UInt32?
    public var removeStopWords: SiltJSONValue?
    public var ignorePlurals: SiltJSONValue?
    public var queryLanguages: [String]?

    enum CodingKeys: String, CodingKey {
        case q, filter, filters, facets, sort, boost, affinity, diversity, distinct, pin, exclude, limit, offset, explain, highlight
        case facetStats = "facet_stats"
        case facetLimit = "facet_limit"
        case facetQuery = "facet_query"
        case sortFacetValuesBy = "sort_facet_values_by"
        case attributeForDistinct = "attribute_for_distinct"
        case candidateLimit = "candidate_limit"
        case attributesToRetrieve = "attributes_to_retrieve"
        case attributesToHighlight = "attributes_to_highlight"
        case highlightPreTag = "highlight_pre_tag"
        case highlightPostTag = "highlight_post_tag"
        case attributesToSnippet = "attributes_to_snippet"
        case snippetEllipsisText = "snippet_ellipsis_text"
        case restrictSearchableAttributes = "restrict_searchable_attributes"
        case typoTolerance = "typo_tolerance"
        case queryType = "query_type"
        case matchAllTerms = "match_all_terms"
        case removeWordsIfNoResults = "remove_words_if_no_results"
        case optionalWords = "optional_words"
        case enableSynonyms = "enable_synonyms"
        case enableRules = "enable_rules"
        case ruleContexts = "rule_contexts"
        case getRankingInfo = "get_ranking_info"
        case clickAnalytics = "click_analytics"
        case logRecord = "log_record"
        case aroundLatLng = "around_lat_lng"
        case aroundRadius = "around_radius"
        case aroundPrecision = "around_precision"
        case minimumAroundRadius = "minimum_around_radius"
        case insideBoundingBox = "inside_bounding_box"
        case insidePolygon = "inside_polygon"
        case advancedSyntax = "advanced_syntax"
        case relevancyStrictness = "relevancy_strictness"
        case removeStopWords = "remove_stop_words"
        case ignorePlurals = "ignore_plurals"
        case queryLanguages = "query_languages"
    }

    public init(
        q: String = "",
        filter: [String: SiltFilterPredicate]? = nil,
        filters: String? = nil,
        facets: [String]? = nil,
        facetStats: [String]? = nil,
        facetLimit: Int? = nil,
        facetQuery: String? = nil,
        sortFacetValuesBy: String? = nil,
        sort: [String]? = nil,
        boost: [String: Double]? = nil,
        affinity: [String: Double]? = nil,
        diversity: SiltDiversityConfig? = nil,
        distinct: SiltJSONValue? = nil,
        attributeForDistinct: String? = nil,
        pin: [Int64]? = nil,
        exclude: [Int64]? = nil,
        limit: Int? = nil,
        offset: Int? = nil,
        candidateLimit: Int? = nil,
        explain: Bool? = nil,
        attributesToRetrieve: [String]? = nil,
        attributesToHighlight: [String]? = nil,
        highlight: Bool? = nil,
        highlightPreTag: String? = nil,
        highlightPostTag: String? = nil,
        attributesToSnippet: [String]? = nil,
        snippetEllipsisText: String? = nil,
        restrictSearchableAttributes: [String]? = nil,
        typoTolerance: SiltJSONValue? = nil,
        queryType: String? = nil,
        matchAllTerms: Bool? = nil,
        removeWordsIfNoResults: String? = nil,
        optionalWords: [String]? = nil,
        enableSynonyms: Bool? = nil,
        enableRules: Bool? = nil,
        ruleContexts: [String]? = nil,
        getRankingInfo: Bool? = nil,
        clickAnalytics: Bool? = nil,
        logRecord: Bool? = nil,
        aroundLatLng: SiltGeoPoint? = nil,
        aroundRadius: SiltJSONValue? = nil,
        aroundPrecision: SiltJSONValue? = nil,
        minimumAroundRadius: UInt64? = nil,
        insideBoundingBox: [[Double]]? = nil,
        insidePolygon: [[Double]]? = nil,
        advancedSyntax: Bool? = nil,
        relevancyStrictness: UInt32? = nil,
        removeStopWords: SiltJSONValue? = nil,
        ignorePlurals: SiltJSONValue? = nil,
        queryLanguages: [String]? = nil
    ) {
        self.q = q
        self.filter = filter
        self.filters = filters
        self.facets = facets
        self.facetStats = facetStats
        self.facetLimit = facetLimit
        self.facetQuery = facetQuery
        self.sortFacetValuesBy = sortFacetValuesBy
        self.sort = sort
        self.boost = boost
        self.affinity = affinity
        self.diversity = diversity
        self.distinct = distinct
        self.attributeForDistinct = attributeForDistinct
        self.pin = pin
        self.exclude = exclude
        self.limit = limit
        self.offset = offset
        self.candidateLimit = candidateLimit
        self.explain = explain
        self.attributesToRetrieve = attributesToRetrieve
        self.attributesToHighlight = attributesToHighlight
        self.highlight = highlight
        self.highlightPreTag = highlightPreTag
        self.highlightPostTag = highlightPostTag
        self.attributesToSnippet = attributesToSnippet
        self.snippetEllipsisText = snippetEllipsisText
        self.restrictSearchableAttributes = restrictSearchableAttributes
        self.typoTolerance = typoTolerance
        self.queryType = queryType
        self.matchAllTerms = matchAllTerms
        self.removeWordsIfNoResults = removeWordsIfNoResults
        self.optionalWords = optionalWords
        self.enableSynonyms = enableSynonyms
        self.enableRules = enableRules
        self.ruleContexts = ruleContexts
        self.getRankingInfo = getRankingInfo
        self.clickAnalytics = clickAnalytics
        self.logRecord = logRecord
        self.aroundLatLng = aroundLatLng
        self.aroundRadius = aroundRadius
        self.aroundPrecision = aroundPrecision
        self.minimumAroundRadius = minimumAroundRadius
        self.insideBoundingBox = insideBoundingBox
        self.insidePolygon = insidePolygon
        self.advancedSyntax = advancedSyntax
        self.relevancyStrictness = relevancyStrictness
        self.removeStopWords = removeStopWords
        self.ignorePlurals = ignorePlurals
        self.queryLanguages = queryLanguages
    }
}

/// Where the limits and permissions of a `SiltSearchPolicy` that are `nil` come from.
public enum SiltSearchPolicyPreset: String, Codable, Sendable {
    /// Limits the work of a query.
    case standard = "default"
    /// For public endpoints. Needs `allowedAttributes` or `allowAllAttributes`.
    case strictPublic = "strict-public"
}

/// Anti-scraping and anti-DoS query policy matching `silt_engine::SearchPolicy`.
public struct SiltSearchPolicy: Codable, Sendable, Equatable {
    /// `nil` means `.standard`, but leaves limits alone that do not fit each other.
    public var preset: SiltSearchPolicyPreset?
    /// `true` confirms that every attribute of the index is public.
    public var allowAllAttributes: Bool?
    public var maxQueryBytes: Int?
    public var maxQueryTokens: Int?
    public var maxLimit: Int?
    public var maxOffset: Int?
    public var maxTotalWindow: Int?
    public var maxCandidateLimit: Int?
    public var maxFacetLimit: Int?
    public var maxFacets: Int?
    public var maxFilters: Int?
    public var maxFilterValues: Int?
    public var maxPinIds: Int?
    public var maxExcludeIds: Int?
    public var maxSorts: Int?
    public var maxBoosts: Int?
    public var maxPolygonVertices: Int?
    public var allowEmptyQuery: Bool?
    public var allowExplain: Bool?
    public var allowCustomHighlightTags: Bool?
    /// Attributes that callers may see. Queries that use any other attribute are refused.
    /// `nil` makes every attribute of the index public.
    public var allowedAttributes: [String]?
    /// Attributes besides `allowedAttributes` that queries may use, although hits leave them out.
    /// Facets, statistics, and scores still tell their values.
    public var allowedQueryAttributes: [String]?

    enum CodingKeys: String, CodingKey {
        case preset
        case allowAllAttributes = "allow_all_attributes"
        case maxQueryBytes = "max_query_bytes"
        case maxQueryTokens = "max_query_tokens"
        case maxLimit = "max_limit"
        case maxOffset = "max_offset"
        case maxTotalWindow = "max_total_window"
        case maxCandidateLimit = "max_candidate_limit"
        case maxFacetLimit = "max_facet_limit"
        case maxFacets = "max_facets"
        case maxFilters = "max_filters"
        case maxFilterValues = "max_filter_values"
        case maxPinIds = "max_pin_ids"
        case maxExcludeIds = "max_exclude_ids"
        case maxSorts = "max_sorts"
        case maxBoosts = "max_boosts"
        case maxPolygonVertices = "max_polygon_vertices"
        case allowEmptyQuery = "allow_empty_query"
        case allowExplain = "allow_explain"
        case allowCustomHighlightTags = "allow_custom_highlight_tags"
        case allowedAttributes = "allowed_attributes"
        case allowedQueryAttributes = "allowed_query_attributes"
    }

    public init(
        preset: SiltSearchPolicyPreset? = nil,
        allowAllAttributes: Bool? = nil,
        maxQueryBytes: Int? = nil,
        maxQueryTokens: Int? = nil,
        maxLimit: Int? = nil,
        maxOffset: Int? = nil,
        maxTotalWindow: Int? = nil,
        maxCandidateLimit: Int? = nil,
        maxFacetLimit: Int? = nil,
        maxFacets: Int? = nil,
        maxFilters: Int? = nil,
        maxFilterValues: Int? = nil,
        maxPinIds: Int? = nil,
        maxExcludeIds: Int? = nil,
        maxSorts: Int? = nil,
        maxBoosts: Int? = nil,
        maxPolygonVertices: Int? = nil,
        allowEmptyQuery: Bool? = nil,
        allowExplain: Bool? = nil,
        allowCustomHighlightTags: Bool? = nil,
        allowedAttributes: [String]? = nil,
        allowedQueryAttributes: [String]? = nil
    ) {
        self.preset = preset
        self.allowAllAttributes = allowAllAttributes
        self.maxQueryBytes = maxQueryBytes
        self.maxQueryTokens = maxQueryTokens
        self.maxLimit = maxLimit
        self.maxOffset = maxOffset
        self.maxTotalWindow = maxTotalWindow
        self.maxCandidateLimit = maxCandidateLimit
        self.maxFacetLimit = maxFacetLimit
        self.maxFacets = maxFacets
        self.maxFilters = maxFilters
        self.maxFilterValues = maxFilterValues
        self.maxPinIds = maxPinIds
        self.maxExcludeIds = maxExcludeIds
        self.maxSorts = maxSorts
        self.maxBoosts = maxBoosts
        self.maxPolygonVertices = maxPolygonVertices
        self.allowEmptyQuery = allowEmptyQuery
        self.allowExplain = allowExplain
        self.allowCustomHighlightTags = allowCustomHighlightTags
        self.allowedAttributes = allowedAttributes
        self.allowedQueryAttributes = allowedQueryAttributes
    }

    /// Hardened preset blocking bulk dumps, deep pagination, `explain`, and custom highlight tags.
    /// It hides no attribute: set `allowedAttributes` for that.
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
        maxFilterValues: 64,
        maxPinIds: 20,
        maxExcludeIds: 50,
        maxSorts: 4,
        maxBoosts: 32,
        maxPolygonVertices: 256,
        allowEmptyQuery: false,
        allowExplain: false,
        allowCustomHighlightTags: false,
        allowedAttributes: nil,
        allowedQueryAttributes: nil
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
    public let rankingInfo: SiltRankingInfo?
    public let fields: [String: SiltJSONValue]?
    public let highlights: [String: String]?
    public let highlightResult: [String: SiltJSONValue]?
    public let snippetResult: [String: SiltJSONValue]?

    enum CodingKeys: String, CodingKey {
        case docId = "doc_id"
        case externalId = "external_id"
        case rankingInfo = "ranking_info"
        case highlightResult = "highlight_result"
        case snippetResult = "snippet_result"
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

/// Description of one search for a search log. Every key always has the same type.
///
/// Encoded as JSON, it is one line of a search log. The caller adds the time and the duration.
public struct SiltSearchLogRecord: Codable, Sendable, Equatable {
    /// Always `"search"`.
    public let event: String
    /// Searched text as typed, up to 1,024 bytes.
    public let query: String
    /// `query` in the form the index compares, so that spellings that find the same can be counted together.
    public let queryNormalized: String
    public let queryId: String?
    public let totalHits: UInt64?
    /// External IDs of the first 100 returned hits.
    public let hitIds: [String]?
    public let offset: Int
    public let limit: Int
    /// All filters of the query in the syntax of `SiltQuery.filters`.
    public let filters: String?
    /// `<field>:asc` or `<field>:desc`, separated by commas.
    public let sort: String?
    public let appliedRules: [String]?
    /// Version of Silt that searched.
    public let siltVersion: String?

    enum CodingKeys: String, CodingKey {
        case event, query, offset, limit, filters, sort
        case queryNormalized = "query_normalized"
        case queryId = "query_id"
        case totalHits = "total_hits"
        case hitIds = "hit_ids"
        case appliedRules = "applied_rules"
        case siltVersion = "silt_version"
    }
}

/// Full search response returned by `SiltIndex.search(_:policy:)`.
public struct SiltSearchResponse: Codable, Sendable, Equatable {
    public let hits: [SiltSearchHit]
    public let totalHits: UInt64
    public let facets: [String: [SiltFacetBucket]]
    public let facetsStats: [String: SiltFacetStats]?
    public let ratingFacets: [String: [SiltFacetBucket]]?
    public let userData: [SiltJSONValue]?
    public let appliedRules: [String]?
    public let queryId: String?
    public let appliedRelevancyStrictness: UInt32?
    public let logRecord: SiltSearchLogRecord?

    enum CodingKeys: String, CodingKey {
        case hits
        case totalHits = "total_hits"
        case facets
        case facetsStats = "facets_stats"
        case ratingFacets = "rating_facets"
        case userData = "user_data"
        case appliedRules = "applied_rules"
        case queryId = "query_id"
        case appliedRelevancyStrictness = "applied_relevancy_strictness"
        case logRecord = "log_record"
    }
}
