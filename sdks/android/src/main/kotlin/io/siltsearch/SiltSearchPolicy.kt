package io.siltsearch

/**
 * Anti-scraping and anti-DoS query policy matching `silt_engine::SearchPolicy`.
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
) {
    /** Serializes this policy into JSON understood by `silt_index_search_with_policy`. */
    fun toJson(): String {
        val sb = StringBuilder(256)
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
        sb.append("\"allow_empty_query\":").append(allowEmptyQuery).append(',')
        sb.append("\"allow_explain\":").append(allowExplain).append(',')
        sb.append("\"allow_custom_highlight_tags\":").append(allowCustomHighlightTags)
        if (allowedAttributes != null) {
            sb.append(",\"allowed_attributes\":[")
            allowedAttributes.forEachIndexed { idx, attr ->
                if (idx > 0) sb.append(',')
                sb.append('"')
                for (ch in attr) {
                    when (ch) {
                        '\\' -> sb.append("\\\\")
                        '"' -> sb.append("\\\"")
                        else -> sb.append(ch)
                    }
                }
                sb.append('"')
            }
            sb.append(']')
        }
        sb.append('}')
        return sb.toString()
    }

    companion object {
        /** Hardened policy matching `SearchPolicy::strict_public()`. */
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
            allowEmptyQuery = false,
            allowExplain = false,
            allowCustomHighlightTags = false,
            allowedAttributes = null,
        )
    }
}
