// Package silt provides a zero-dependency database/sql adapter for the Silt
// SQLite loadable extension (libsilt.so / libsilt.dylib).
//
// Register a SQLite driver that loads the Silt extension on connect (for example,
// mattn/go-sqlite3 with a ConnectHook calling conn.LoadExtension(libPath, silt.EntryPoint)),
// then wrap *sql.DB with silt.NewClient(db).
package silt

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
)

// EntryPoint is the C-ABI entry point exported by libsilt.so / libsilt.dylib.
const EntryPoint = "sqlite3_silt_init"

// LibraryFilename returns the platform-specific shared library filename.
func LibraryFilename() string {
	switch runtime.GOOS {
	case "darwin":
		return "libsilt.dylib"
	case "windows":
		return "silt.dll"
	default:
		return "libsilt.so"
	}
}

// ResolveLibraryPath locates the Silt SQLite extension in priority order:
//  1. explicitPath (if non-empty)
//  2. SILT_LIB_PATH environment variable
//  3. /usr/local/lib and /opt/homebrew/lib
//  4. Local Cargo target directories (walking up from cwd)
func ResolveLibraryPath(explicitPath string) (string, error) {
	filename := LibraryFilename()
	candidates := make([]string, 0, 16)

	if explicitPath != "" {
		if abs, err := filepath.Abs(explicitPath); err == nil {
			candidates = append(candidates, abs)
		} else {
			candidates = append(candidates, explicitPath)
		}
	}
	if envPath := os.Getenv("SILT_LIB_PATH"); envPath != "" {
		if abs, err := filepath.Abs(envPath); err == nil {
			candidates = append(candidates, abs)
		} else {
			candidates = append(candidates, envPath)
		}
	}

	candidates = append(candidates,
		filepath.Join("/usr/local/lib", filename),
		filepath.Join("/opt/homebrew/lib", filename),
	)

	if cwd, err := os.Getwd(); err == nil {
		dir := cwd
		for range 6 {
			candidates = append(candidates,
				filepath.Join(dir, "target", "release-ext", filename),
				filepath.Join(dir, "target", "release", filename),
				filepath.Join(dir, "target", "debug", filename),
			)
			parent := filepath.Dir(dir)
			if parent == dir {
				break
			}
			dir = parent
		}
	}

	for _, c := range candidates {
		if info, err := os.Stat(c); err == nil && !info.IsDir() {
			return c, nil
		}
	}

	return "", fmt.Errorf(
		"could not locate Silt SQLite extension (%s): set SILT_LIB_PATH, pass an explicit path, or run `just build-ext`",
		filename,
	)
}

// NumericRange expresses an inclusive/exclusive numeric Fast Field filter.
type NumericRange struct {
	Gte *float64 `json:"gte,omitempty"`
	Gt  *float64 `json:"gt,omitempty"`
	Lte *float64 `json:"lte,omitempty"`
	Lt  *float64 `json:"lt,omitempty"`
	Ne  *float64 `json:"ne,omitempty"`
}

// Float64Ptr is a convenience helper for constructing NumericRange bounds.
func Float64Ptr(v float64) *float64 { return &v }

// IntPtr returns a pointer to v for the limits of a SearchPolicy.
func IntPtr(v int) *int { return &v }

// BoolPtr returns a pointer to v for the permissions of a SearchPolicy.
func BoolPtr(v bool) *bool { return &v }

// FilterPredicate encodes an integer IN-list (`[10, 20]`), a string label IN-list
// (`["kitchen", "sale"]`), or a numeric range object.
type FilterPredicate struct {
	in        []uint32
	inStrings []string
	rng       *NumericRange
	isStrings bool
	isRng     bool
}

// FilterIn matches any document whose integer facet field equals one of the given values.
func FilterIn(values ...uint32) FilterPredicate {
	cp := make([]uint32, len(values))
	copy(cp, values)
	return FilterPredicate{in: cp}
}

// FilterInStrings matches any document whose string or string[] facet field contains one of the given labels.
func FilterInStrings(values ...string) FilterPredicate {
	cp := make([]string, len(values))
	copy(cp, values)
	return FilterPredicate{inStrings: cp, isStrings: true}
}

// FilterRange matches documents whose numeric Fast Field satisfies r.
func FilterRange(r NumericRange) FilterPredicate {
	cp := r
	return FilterPredicate{rng: &cp, isRng: true}
}

// MarshalJSON encodes FilterPredicate in Silt's untagged JSON wire format.
func (f FilterPredicate) MarshalJSON() ([]byte, error) {
	if f.isRng {
		if f.rng == nil {
			return []byte("{}"), nil
		}
		return json.Marshal(f.rng)
	}
	if f.isStrings {
		if f.inStrings == nil {
			return []byte("[]"), nil
		}
		return json.Marshal(f.inStrings)
	}
	if f.in == nil {
		return []byte("[]"), nil
	}
	return json.Marshal(f.in)
}

// DiversitySpec limits repeated facet values in the top organic result window.
type DiversitySpec struct {
	Field        string `json:"field"`
	MaxPerWindow int    `json:"max_per_window"`
	Window       int    `json:"window"`
}

// GeoPoint represents a geographic coordinate pair (`lat`, `lng`).
type GeoPoint struct {
	Lat float64 `json:"lat"`
	Lng float64 `json:"lng"`
}

// MatchedGeoLocation represents a matched document's coordinates and distance in meters.
type MatchedGeoLocation struct {
	Lat      float64 `json:"lat"`
	Lng      float64 `json:"lng"`
	Distance uint64  `json:"distance"`
}

// RankingInfo contains per-hit ranking diagnostics when `GetRankingInfo` is true (`_rankingInfo`).
type RankingInfo struct {
	NbTypos            uint32              `json:"nbTypos"`
	FirstMatchedWord   uint32              `json:"firstMatchedWord"`
	NbExactWords       uint32              `json:"nbExactWords"`
	Words              uint32              `json:"words"`
	Filters            uint32              `json:"filters"`
	Promoted           bool                `json:"promoted"`
	Score              float64             `json:"score"`
	GeoDistance        *uint64             `json:"geoDistance,omitempty"`
	GeoPrecision       *uint64             `json:"geoPrecision,omitempty"`
	MatchedGeoLocation *MatchedGeoLocation `json:"matchedGeoLocation,omitempty"`
}

// FacetStats holds query-scoped numeric Fast Field summary statistics.
type FacetStats struct {
	Min float64 `json:"min"`
	Max float64 `json:"max"`
	Avg float64 `json:"avg"`
	Sum float64 `json:"sum"`
}

// Query mirrors Silt's JSON query specification (`docs/query-spec.md`).
//
// Fields with their zero value are left out, so that the defaults of the index (`[search]` in
// schema.toml) apply. Use SearchJSON or HitsJSON to replace such a default by a zero value, for example
// with {"highlight": false}.
type Query struct {
	Q                                string                     `json:"q,omitempty"`
	Filter                           map[string]FilterPredicate `json:"filter,omitempty"`
	FilterExpr                       any                        `json:"filter_expr,omitempty"`
	Filters                          string                     `json:"filters,omitempty"`
	OptionalFilters                  any                        `json:"optional_filters,omitempty"`
	SumOrFiltersScores               bool                       `json:"sum_or_filters_scores,omitempty"`
	Facets                           []string                   `json:"facets,omitempty"`
	FacetStats                       []string                   `json:"facet_stats,omitempty"`
	FacetLimit                       int                        `json:"facet_limit,omitempty"`
	FacetQuery                       string                     `json:"facet_query,omitempty"`
	SortFacetValuesBy                string                     `json:"sort_facet_values_by,omitempty"`
	RatingFacets                     any                        `json:"rating_facets,omitempty"`
	Sort                             []string                   `json:"sort,omitempty"`
	Boost                            map[string]float64         `json:"boost,omitempty"`
	Affinity                         map[string]float64         `json:"affinity,omitempty"`
	Pin                              []int64                    `json:"pin,omitempty"`
	PinIgnoreFilters                 bool                       `json:"pin_ignore_filters,omitempty"`
	Exclude                          []int64                    `json:"exclude,omitempty"`
	Diversity                        *DiversitySpec             `json:"diversity,omitempty"`
	Distinct                         any                        `json:"distinct,omitempty"`
	AttributeForDistinct             string                     `json:"attribute_for_distinct,omitempty"`
	Limit                            int                        `json:"limit,omitempty"`
	Offset                           int                        `json:"offset,omitempty"`
	CandidateLimit                   int                        `json:"candidate_limit,omitempty"`
	Explain                          bool                       `json:"explain,omitempty"`
	AttributesToRetrieve             []string                   `json:"attributes_to_retrieve,omitempty"`
	AttributesToHighlight            []string                   `json:"attributes_to_highlight,omitempty"`
	Highlight                        bool                       `json:"highlight,omitempty"`
	HighlightPreTag                  string                     `json:"highlight_pre_tag,omitempty"`
	HighlightPostTag                 string                     `json:"highlight_post_tag,omitempty"`
	AttributesToSnippet              []string                   `json:"attributes_to_snippet,omitempty"`
	SnippetEllipsisText              string                     `json:"snippet_ellipsis_text,omitempty"`
	RestrictSearchableAttributes     []string                   `json:"restrict_searchable_attributes,omitempty"`
	TypoTolerance                    any                        `json:"typo_tolerance,omitempty"`
	MinWordSizeFor1Typo              *int                       `json:"min_word_size_for_1_typo,omitempty"`
	MinWordSizeFor2Typos             *int                       `json:"min_word_size_for_2_typos,omitempty"`
	DisableTypoToleranceOnAttributes []string                   `json:"disable_typo_tolerance_on_attributes,omitempty"`
	QueryType                        string                     `json:"query_type,omitempty"`
	MatchAllTerms                    bool                       `json:"match_all_terms,omitempty"`
	RemoveWordsIfNoResults           string                     `json:"remove_words_if_no_results,omitempty"`
	OptionalWords                    []string                   `json:"optional_words,omitempty"`
	EnableSynonyms                   *bool                      `json:"enable_synonyms,omitempty"`
	EnableRules                      *bool                      `json:"enable_rules,omitempty"`
	RuleContexts                     []string                   `json:"rule_contexts,omitempty"`
	GetRankingInfo                   bool                       `json:"get_ranking_info,omitempty"`
	ClickAnalytics                   bool                       `json:"click_analytics,omitempty"`
	LogRecord                        bool                       `json:"log_record,omitempty"`
	AroundLatLng                     any                        `json:"around_lat_lng,omitempty"`
	AroundRadius                     any                        `json:"around_radius,omitempty"`
	AroundPrecision                  any                        `json:"around_precision,omitempty"`
	MinimumAroundRadius              *uint64                    `json:"minimum_around_radius,omitempty"`
	InsideBoundingBox                any                        `json:"inside_bounding_box,omitempty"`
	InsidePolygon                    any                        `json:"inside_polygon,omitempty"`
	AdvancedSyntax                   bool                       `json:"advanced_syntax,omitempty"`
	RelevancyStrictness              *uint32                    `json:"relevancy_strictness,omitempty"`
	RemoveStopWords                  any                        `json:"remove_stop_words,omitempty"`
	IgnorePlurals                    any                        `json:"ignore_plurals,omitempty"`
	QueryLanguages                   []string                   `json:"query_languages,omitempty"`
}

// Presets that a SearchPolicy can start from.
const (
	// PresetDefault limits the work of a query. An empty Preset means the same.
	PresetDefault = "default"
	// PresetStrictPublic is for public endpoints, and needs AllowedAttributes or AllowAllAttributes.
	PresetStrictPublic = "strict-public"
)

// SearchPolicy says what callers may search for (`docs/configuration.md`).
//
// Preset decides about the limits and permissions that are nil.
type SearchPolicy struct {
	Preset string `json:"preset,omitempty"`
	// AllowAllAttributes confirms that every attribute of the index is public.
	AllowAllAttributes bool `json:"allow_all_attributes,omitempty"`
	// AllowedAttributes are the only ones that hits contain and that queries may name. An empty list
	// allows none, but nil means that there is no list. Only PresetStrictPublic refuses nil.
	AllowedAttributes []string `json:"allowed_attributes,omitempty"`
	// AllowedQueryAttributes may be named by queries as well, although hits leave them out. None of
	// them may be secret.
	AllowedQueryAttributes []string `json:"allowed_query_attributes,omitempty"`

	MaxQueryBytes            *int  `json:"max_query_bytes,omitempty"`
	MaxQueryTokens           *int  `json:"max_query_tokens,omitempty"`
	MaxLimit                 *int  `json:"max_limit,omitempty"`
	MaxOffset                *int  `json:"max_offset,omitempty"`
	MaxTotalWindow           *int  `json:"max_total_window,omitempty"`
	MaxCandidateLimit        *int  `json:"max_candidate_limit,omitempty"`
	MaxFacetLimit            *int  `json:"max_facet_limit,omitempty"`
	MaxFacets                *int  `json:"max_facets,omitempty"`
	MaxFilters               *int  `json:"max_filters,omitempty"`
	MaxFilterValues          *int  `json:"max_filter_values,omitempty"`
	MaxPinIDs                *int  `json:"max_pin_ids,omitempty"`
	MaxExcludeIDs            *int  `json:"max_exclude_ids,omitempty"`
	MaxSorts                 *int  `json:"max_sorts,omitempty"`
	MaxBoosts                *int  `json:"max_boosts,omitempty"`
	MaxPolygonVertices       *int  `json:"max_polygon_vertices,omitempty"`
	AllowEmptyQuery          *bool `json:"allow_empty_query,omitempty"`
	AllowExplain             *bool `json:"allow_explain,omitempty"`
	AllowCustomHighlightTags *bool `json:"allow_custom_highlight_tags,omitempty"`
}

// MarshalJSON keeps empty lists. Leaving them out would allow every attribute instead of none.
func (p SearchPolicy) MarshalJSON() ([]byte, error) {
	type fields SearchPolicy
	return json.Marshal(struct {
		fields
		AllowedAttributes      *[]string `json:"allowed_attributes,omitempty"`
		AllowedQueryAttributes *[]string `json:"allowed_query_attributes,omitempty"`
	}{fields(p), listPtr(p.AllowedAttributes), listPtr(p.AllowedQueryAttributes)})
}

func listPtr(list []string) *[]string {
	if list == nil {
		return nil
	}
	return &list
}

// TermExplain details a single query token's BM25F score contribution.
type TermExplain struct {
	QueryTerm    string  `json:"query_term"`
	MatchedTerm  string  `json:"matched_term"`
	MatchKind    string  `json:"match_kind"`
	Decay        float64 `json:"decay"`
	BM25F        float64 `json:"bm25f"`
	Contribution float64 `json:"contribution"`
}

// ScoreExplain breaks down a hit's final score into additive components.
type ScoreExplain struct {
	TextScore           float64       `json:"text_score"`
	BusinessBoost       float64       `json:"business_boost"`
	AffinityBoost       float64       `json:"affinity_boost"`
	OptionalFilterBoost float64       `json:"optional_filter_boost,omitempty"`
	RuleBoost           float64       `json:"rule_boost"`
	RulePenalty         float64       `json:"rule_penalty"`
	Total               float64       `json:"total"`
	Terms               []TermExplain `json:"terms"`
}

// SearchHit represents a single ranked hit from `silt_search`.
type SearchHit struct {
	DocID           uint32            `json:"doc_id"`
	ExternalID      int64             `json:"external_id"`
	Score           float64           `json:"score"`
	Pinned          bool              `json:"pinned"`
	Explain         *ScoreExplain     `json:"explain,omitempty"`
	RankingInfo     *RankingInfo      `json:"ranking_info,omitempty"`
	Fields          map[string]any    `json:"fields,omitempty"`
	Highlights      map[string]string `json:"highlights,omitempty"`
	HighlightResult map[string]any    `json:"highlight_result,omitempty"`
	SnippetResult   map[string]any    `json:"snippet_result,omitempty"`
}

// FacetBucket represents a `(value, count)` bucket returned by Roaring facet aggregation.
// Label is populated for dictionary-encoded string / string[] facet fields.
type FacetBucket struct {
	Value uint32 `json:"value"`
	Count uint64 `json:"count"`
	Label string `json:"label,omitempty"`
}

// SearchLogRecord describes one search for a search log. Every key always has the same type.
type SearchLogRecord struct {
	// Event is always "search".
	Event string `json:"event"`
	// Query is the searched text as typed, up to 1,024 bytes.
	Query string `json:"query"`
	// QueryNormalized is Query in the form the index compares, so that spellings that find the
	// same can be counted together.
	QueryNormalized string `json:"query_normalized"`
	QueryID         string `json:"query_id,omitempty"`
	TotalHits       uint64 `json:"total_hits"`
	// HitIDs has the external IDs of the first 100 returned hits.
	HitIDs []string `json:"hit_ids,omitempty"`
	Offset int      `json:"offset"`
	Limit  int      `json:"limit"`
	// Filters has all filters of the query in the syntax of [Query.Filters].
	Filters string `json:"filters,omitempty"`
	// Sort has `<field>:asc` or `<field>:desc`, separated by commas.
	Sort         string   `json:"sort,omitempty"`
	AppliedRules []string `json:"applied_rules,omitempty"`
	// SiltVersion is the version of Silt that searched.
	SiltVersion string `json:"silt_version,omitempty"`
}

// SearchResponse is returned by `silt_search`.
type SearchResponse struct {
	Hits                       []SearchHit              `json:"hits"`
	TotalHits                  uint64                   `json:"total_hits"`
	Facets                     map[string][]FacetBucket `json:"facets"`
	FacetsStats                map[string]FacetStats    `json:"facets_stats,omitempty"`
	RatingFacets               map[string][]FacetBucket `json:"rating_facets,omitempty"`
	RenderingContent           map[string]any           `json:"rendering_content,omitempty"`
	UserData                   []any                    `json:"user_data,omitempty"`
	AppliedRules               []string                 `json:"applied_rules,omitempty"`
	QueryID                    string                   `json:"query_id,omitempty"`
	AppliedRelevancyStrictness *uint32                  `json:"applied_relevancy_strictness,omitempty"`
	LogRecord                  *SearchLogRecord         `json:"log_record,omitempty"`
}

// OpenResponse is returned by `silt_open` and `silt_reload`.
type OpenResponse struct {
	Status           string `json:"status"`
	Alias            string `json:"alias"`
	DocCount         uint32 `json:"doc_count"`
	TermCount        uint32 `json:"term_count"`
	Encrypted        bool   `json:"encrypted,omitempty"`
	ExtensionVersion string `json:"extension_version"`
}

// HierarchicalFacetMeta describes an ordered hierarchical facet tree (`lvl0`, `lvl1`, ...)
// persisted in index metadata (`InfoResponse.Info`).
type HierarchicalFacetMeta struct {
	Name       string   `json:"name"`
	Attributes []string `json:"attributes"`
	Separator  string   `json:"separator"`
}

// InfoResponse is returned by `silt_info`.
type InfoResponse struct {
	Alias            string          `json:"alias"`
	ExtensionVersion string          `json:"extension_version"`
	Info             json.RawMessage `json:"info"`
}

// InfoWithPolicyResponse is returned by `silt_info` with a policy.
type InfoWithPolicyResponse struct {
	InfoResponse
	// Policy has a value for every limit and permission.
	Policy SearchPolicy `json:"policy"`
}

// HitRow represents a row streamed from the `silt_hits(alias, query_json)` virtual table.
type HitRow struct {
	Rank   int64
	DocID  int64
	Score  float64
	Pinned bool
}

// Queryer is satisfied by *sql.DB, *sql.Conn, and *sql.Tx.
type Queryer interface {
	QueryContext(ctx context.Context, query string, args ...any) (*sql.Rows, error)
	QueryRowContext(ctx context.Context, query string, args ...any) *sql.Row
}

// Client is a thin typed wrapper over a SQLite connection with Silt loaded.
type Client struct {
	db Queryer
}

// NewClient wraps a *sql.DB, *sql.Conn, or *sql.Tx that has loaded libsilt.
func NewClient(db Queryer) (*Client, error) {
	if db == nil {
		return nil, errors.New("silt: db must not be nil")
	}
	return &Client{db: db}, nil
}

// Open maps an immutable `.silt` snapshot under alias via O(1) mmap.
func (c *Client) Open(ctx context.Context, alias, indexPath string) (*OpenResponse, error) {
	var raw string
	if err := c.db.QueryRowContext(ctx, "SELECT silt_open(?, ?)", alias, indexPath).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_open(%q): %w", alias, err)
	}
	var resp OpenResponse
	if err := json.Unmarshal([]byte(raw), &resp); err != nil {
		return nil, fmt.Errorf("silt_open decode: %w", err)
	}
	return &resp, nil
}

// OpenEncrypted opens an encrypted (`SILTENC\0`) `.silt` snapshot using a 64-char hex 256-bit key (HKDF-SHA256).
func (c *Client) OpenEncrypted(ctx context.Context, alias, indexPath, keyHex string) (*OpenResponse, error) {
	var raw string
	if err := c.db.QueryRowContext(ctx, "SELECT silt_open_encrypted(?, ?, ?)", alias, indexPath, keyHex).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_open_encrypted(%q): %w", alias, err)
	}
	var resp OpenResponse
	if err := json.Unmarshal([]byte(raw), &resp); err != nil {
		return nil, fmt.Errorf("silt_open_encrypted decode: %w", err)
	}
	return &resp, nil
}

// OpenWithPassphrase opens an encrypted (`SILTENC\0`) `.silt` snapshot using an Argon2id passphrase.
func (c *Client) OpenWithPassphrase(ctx context.Context, alias, indexPath, passphrase string) (*OpenResponse, error) {
	var raw string
	if err := c.db.QueryRowContext(ctx, "SELECT silt_open_passphrase(?, ?, ?)", alias, indexPath, passphrase).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_open_passphrase(%q): %w", alias, err)
	}
	var resp OpenResponse
	if err := json.Unmarshal([]byte(raw), &resp); err != nil {
		return nil, fmt.Errorf("silt_open_passphrase decode: %w", err)
	}
	return &resp, nil
}

// Reload validates a new `.silt` snapshot and atomically swaps it under alias with zero downtime.
func (c *Client) Reload(ctx context.Context, alias, indexPath string) (*OpenResponse, error) {
	var raw string
	if err := c.db.QueryRowContext(ctx, "SELECT silt_reload(?, ?)", alias, indexPath).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_reload(%q): %w", alias, err)
	}
	var resp OpenResponse
	if err := json.Unmarshal([]byte(raw), &resp); err != nil {
		return nil, fmt.Errorf("silt_reload decode: %w", err)
	}
	return &resp, nil
}

// ReloadEncrypted atomically reloads an encrypted `.silt` snapshot using a 64-char hex 256-bit key.
func (c *Client) ReloadEncrypted(ctx context.Context, alias, indexPath, keyHex string) (*OpenResponse, error) {
	var raw string
	if err := c.db.QueryRowContext(ctx, "SELECT silt_reload_encrypted(?, ?, ?)", alias, indexPath, keyHex).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_reload_encrypted(%q): %w", alias, err)
	}
	var resp OpenResponse
	if err := json.Unmarshal([]byte(raw), &resp); err != nil {
		return nil, fmt.Errorf("silt_reload_encrypted decode: %w", err)
	}
	return &resp, nil
}

// ReloadWithPassphrase atomically reloads an encrypted `.silt` snapshot using an Argon2id passphrase.
func (c *Client) ReloadWithPassphrase(ctx context.Context, alias, indexPath, passphrase string) (*OpenResponse, error) {
	var raw string
	if err := c.db.QueryRowContext(ctx, "SELECT silt_reload_passphrase(?, ?, ?)", alias, indexPath, passphrase).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_reload_passphrase(%q): %w", alias, err)
	}
	var resp OpenResponse
	if err := json.Unmarshal([]byte(raw), &resp); err != nil {
		return nil, fmt.Errorf("silt_reload_passphrase decode: %w", err)
	}
	return &resp, nil
}

// Info returns header metadata and section diagnostics for alias.
func (c *Client) Info(ctx context.Context, alias string) (*InfoResponse, error) {
	var raw string
	if err := c.db.QueryRowContext(ctx, "SELECT silt_info(?)", alias).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_info(%q): %w", alias, err)
	}
	var resp InfoResponse
	if err := json.Unmarshal([]byte(raw), &resp); err != nil {
		return nil, fmt.Errorf("silt_info decode: %w", err)
	}
	return &resp, nil
}

// InfoWithPolicy is like Info, but only returns what callers under policy may know about alias.
func (c *Client) InfoWithPolicy(ctx context.Context, alias string, policy SearchPolicy) (*InfoWithPolicyResponse, error) {
	policyJSON, err := json.Marshal(policy)
	if err != nil {
		return nil, fmt.Errorf("silt_info encode policy: %w", err)
	}
	var raw string
	if err := c.db.QueryRowContext(ctx, "SELECT silt_info(?, ?)", alias, string(policyJSON)).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_info(%q): %w", alias, err)
	}
	var resp InfoWithPolicyResponse
	if err := json.Unmarshal([]byte(raw), &resp); err != nil {
		return nil, fmt.Errorf("silt_info decode: %w", err)
	}
	return &resp, nil
}

// Close unregisters alias, returning true if an index was closed.
func (c *Client) Close(ctx context.Context, alias string) (bool, error) {
	var closed int64
	if err := c.db.QueryRowContext(ctx, "SELECT silt_close(?)", alias).Scan(&closed); err != nil {
		return false, fmt.Errorf("silt_close(%q): %w", alias, err)
	}
	return closed == 1, nil
}

// Search executes a full JSON search and decodes hits, total_hits, facets, and optional explain.
func (c *Client) Search(ctx context.Context, alias string, query Query) (*SearchResponse, error) {
	payload, err := json.Marshal(query)
	if err != nil {
		return nil, fmt.Errorf("silt_search encode query: %w", err)
	}
	return c.SearchJSON(ctx, alias, string(payload))
}

// SearchJSON is like Search, but takes the query as JSON (`docs/query-spec.md`).
func (c *Client) SearchJSON(ctx context.Context, alias, queryJSON string) (*SearchResponse, error) {
	return c.readSearch(ctx, "SELECT silt_search(?, ?)", alias, queryJSON)
}

// SearchWithPolicy is like Search, but returns an error if policy does not allow the query.
func (c *Client) SearchWithPolicy(ctx context.Context, alias string, query Query, policy SearchPolicy) (*SearchResponse, error) {
	payload, err := json.Marshal(query)
	if err != nil {
		return nil, fmt.Errorf("silt_search encode query: %w", err)
	}
	return c.SearchJSONWithPolicy(ctx, alias, string(payload), policy)
}

// SearchJSONWithPolicy is like SearchWithPolicy, but takes the query as JSON (`docs/query-spec.md`).
// Use it to pass on what a caller sent.
func (c *Client) SearchJSONWithPolicy(ctx context.Context, alias, queryJSON string, policy SearchPolicy) (*SearchResponse, error) {
	policyJSON, err := json.Marshal(policy)
	if err != nil {
		return nil, fmt.Errorf("silt_search encode policy: %w", err)
	}
	return c.readSearch(ctx, "SELECT silt_search(?, ?, ?)", alias, queryJSON, string(policyJSON))
}

func (c *Client) readSearch(ctx context.Context, query string, args ...any) (*SearchResponse, error) {
	var raw string
	if err := c.db.QueryRowContext(ctx, query, args...).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_search(%q): %w", args[0], err)
	}
	var resp SearchResponse
	if err := json.Unmarshal([]byte(raw), &resp); err != nil {
		return nil, fmt.Errorf("silt_search decode: %w", err)
	}
	return &resp, nil
}

// Hits streams ranked rows from the `silt_hits(alias, query_json)` table-valued function.
func (c *Client) Hits(ctx context.Context, alias string, query Query) ([]HitRow, error) {
	payload, err := json.Marshal(query)
	if err != nil {
		return nil, fmt.Errorf("silt_hits encode query: %w", err)
	}
	return c.HitsJSON(ctx, alias, string(payload))
}

// HitsJSON is like Hits, but takes the query as JSON (`docs/query-spec.md`).
func (c *Client) HitsJSON(ctx context.Context, alias, queryJSON string) ([]HitRow, error) {
	return c.readHits(ctx, "silt_hits(?, ?)", alias, queryJSON)
}

// HitsWithPolicy is like Hits, but returns an error if policy does not allow the query.
func (c *Client) HitsWithPolicy(ctx context.Context, alias string, query Query, policy SearchPolicy) ([]HitRow, error) {
	payload, err := json.Marshal(query)
	if err != nil {
		return nil, fmt.Errorf("silt_hits encode query: %w", err)
	}
	return c.HitsJSONWithPolicy(ctx, alias, string(payload), policy)
}

// HitsJSONWithPolicy is like HitsWithPolicy, but takes the query as JSON (`docs/query-spec.md`).
func (c *Client) HitsJSONWithPolicy(ctx context.Context, alias, queryJSON string, policy SearchPolicy) ([]HitRow, error) {
	policyJSON, err := json.Marshal(policy)
	if err != nil {
		return nil, fmt.Errorf("silt_hits encode policy: %w", err)
	}
	return c.readHits(ctx, "silt_hits(?, ?, ?)", alias, queryJSON, string(policyJSON))
}

func (c *Client) readHits(ctx context.Context, source string, args ...any) ([]HitRow, error) {
	rows, err := c.db.QueryContext(ctx, "SELECT rank, doc_id, score, pinned FROM "+source+" ORDER BY rank ASC", args...)
	if err != nil {
		return nil, fmt.Errorf("silt_hits(%q): %w", args[0], err)
	}
	defer rows.Close()

	var out []HitRow
	for rows.Next() {
		var r HitRow
		var pinned int64
		if err := rows.Scan(&r.Rank, &r.DocID, &r.Score, &pinned); err != nil {
			return nil, fmt.Errorf("silt_hits scan: %w", err)
		}
		r.Pinned = pinned != 0
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("silt_hits rows: %w", err)
	}
	return out, nil
}

// QueryJoin executes a hybrid SQL query joining `silt_hits(?, ?)` against live SQLite tables.
// The first two `?` placeholders in joinSQL must correspond to `(alias, query_json)`, followed by extraArgs.
func (c *Client) QueryJoin(ctx context.Context, alias string, query Query, joinSQL string, extraArgs ...any) (*sql.Rows, error) {
	payload, err := json.Marshal(query)
	if err != nil {
		return nil, fmt.Errorf("silt QueryJoin encode query: %w", err)
	}
	args := make([]any, 0, 2+len(extraArgs))
	args = append(args, alias, string(payload))
	args = append(args, extraArgs...)
	return c.db.QueryContext(ctx, joinSQL, args...)
}

// hitsWithPolicy matches `silt_hits` with a policy as its third argument.
var hitsWithPolicy = regexp.MustCompile(`(?i)\bsilt_hits\s*\(\s*\?\d*\s*,\s*\?\d*\s*,\s*\?\d*\s*\)`)

// QueryJoinWithPolicy is like QueryJoin, but only searches as far as policy allows it.
//
// joinSQL has to contain `silt_hits(?, ?, ?)`. Its first three `?` placeholders must correspond to
// `(alias, query_json, policy_json)`, followed by extraArgs. Errors of the search can come from Err of
// the rows.
func (c *Client) QueryJoinWithPolicy(ctx context.Context, alias string, query Query, policy SearchPolicy, joinSQL string, extraArgs ...any) (*sql.Rows, error) {
	if !hitsWithPolicy.MatchString(joinSQL) {
		// With two arguments, `silt_hits` would search without the policy, and some drivers ignore the
		// argument that is left over.
		return nil, errors.New("silt QueryJoinWithPolicy: the SQL needs silt_hits(?, ?, ?)")
	}
	payload, err := json.Marshal(query)
	if err != nil {
		return nil, fmt.Errorf("silt QueryJoinWithPolicy encode query: %w", err)
	}
	policyJSON, err := json.Marshal(policy)
	if err != nil {
		return nil, fmt.Errorf("silt QueryJoinWithPolicy encode policy: %w", err)
	}
	args := make([]any, 0, 3+len(extraArgs))
	args = append(args, alias, string(payload), string(policyJSON))
	args = append(args, extraArgs...)
	return c.db.QueryContext(ctx, joinSQL, args...)
}
