package io.siltsearch

/**
 * Anti-scraping and anti-DoS query policy matching `silt_engine::SearchPolicy`.
 *
 * @property allowedAttributes Attributes that callers may see. Queries that use any other attribute are
 *   refused. `null` makes every attribute of the index public.
 * @property allowedQueryAttributes Attributes besides [allowedAttributes] that queries may use, although
 *   hits leave them out. Facets, statistics, and scores still tell their values.
 */
data class SiltSearchPolicy(
    val maxQueryBytes: Int = 1_024,
    val maxQueryTokens: Int = 32,
    val maxLimit: Int = 100,
    val maxOffset: Int = 1_000,
    val maxTotalWindow: Int = 1_000,
    val maxCandidateLimit: Int = 2_000,
    val maxFacetLimit: Int = 100,
    val maxFacets: Int = 20,
    val maxFilters: Int = 32,
    val allowEmptyQuery: Boolean = true,
    val allowExplain: Boolean = true,
    val allowCustomHighlightTags: Boolean = true,
    val allowedAttributes: List<String>? = null,
    val maxFilterValues: Int = 128,
    val maxPinIds: Int = 100,
    val maxExcludeIds: Int = 100,
    val maxSorts: Int = 8,
    val maxBoosts: Int = 128,
    val maxPolygonVertices: Int = 1_024,
    val allowedQueryAttributes: List<String>? = null,
) {
    /** Serializes this policy into JSON understood by `silt_index_search_with_policy`. */
    fun toJson(): String {
        val sb = StringBuilder(512)
        sb.append('{')
        sb.append("\"max_query_bytes\":").append(maxQueryBytes).append(',')
        sb.append("\"max_query_tokens\":").append(maxQueryTokens).append(',')
        sb.append("\"max_limit\":").append(maxLimit).append(',')
        sb.append("\"max_offset\":").append(maxOffset).append(',')
        sb.append("\"max_total_window\":").append(maxTotalWindow).append(',')
        sb.append("\"max_candidate_limit\":").append(maxCandidateLimit).append(',')
        sb.append("\"max_facet_limit\":").append(maxFacetLimit).append(',')
        sb.append("\"max_facets\":").append(maxFacets).append(',')
        sb.append("\"max_filters\":").append(maxFilters).append(',')
        sb.append("\"max_filter_values\":").append(maxFilterValues).append(',')
        sb.append("\"max_pin_ids\":").append(maxPinIds).append(',')
        sb.append("\"max_exclude_ids\":").append(maxExcludeIds).append(',')
        sb.append("\"max_sorts\":").append(maxSorts).append(',')
        sb.append("\"max_boosts\":").append(maxBoosts).append(',')
        sb.append("\"max_polygon_vertices\":").append(maxPolygonVertices).append(',')
        sb.append("\"allow_empty_query\":").append(allowEmptyQuery).append(',')
        sb.append("\"allow_explain\":").append(allowExplain).append(',')
        sb.append("\"allow_custom_highlight_tags\":").append(allowCustomHighlightTags)
        sb.appendNames("allowed_attributes", allowedAttributes)
        sb.appendNames("allowed_query_attributes", allowedQueryAttributes)
        sb.append('}')
        return sb.toString()
    }

    private fun StringBuilder.appendNames(key: String, names: List<String>?) {
        if (names == null) return
        append(",\"").append(key).append("\":[")
        names.forEachIndexed { idx, name ->
            if (idx > 0) append(',')
            append('"')
            for (ch in name) {
                when (ch) {
                    '\\' -> append("\\\\")
                    '"' -> append("\\\"")
                    else -> append(ch)
                }
            }
            append('"')
        }
        append(']')
    }

    companion object {
        /**
         * Hardened policy matching `SearchPolicy::strict_public()`. It hides no attribute: set
         * [allowedAttributes] with `copy` for that.
         */
        @JvmField
        val STRICT_PUBLIC = SiltSearchPolicy(
            maxQueryBytes = 256,
            maxQueryTokens = 16,
            maxLimit = 50,
            maxOffset = 500,
            maxTotalWindow = 500,
            maxCandidateLimit = 1_000,
            maxFacetLimit = 50,
            maxFacets = 10,
            maxFilters = 16,
            maxFilterValues = 64,
            maxPinIds = 20,
            maxExcludeIds = 50,
            maxSorts = 4,
            maxBoosts = 32,
            maxPolygonVertices = 256,
            allowEmptyQuery = false,
            allowExplain = false,
            allowCustomHighlightTags = false,
            allowedAttributes = null,
            allowedQueryAttributes = null,
        )
    }
}
