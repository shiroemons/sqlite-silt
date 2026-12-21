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
}

// Float64Ptr is a convenience helper for constructing NumericRange bounds.
func Float64Ptr(v float64) *float64 { return &v }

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

// Query mirrors Silt's JSON query specification (`docs/query-spec.md`).
type Query struct {
	Q                string                     `json:"q,omitempty"`
	Filter           map[string]FilterPredicate `json:"filter,omitempty"`
	Facets               []string                   `json:"facets,omitempty"`
	FacetLimit           int                        `json:"facet_limit,omitempty"`
	Sort                 []string                   `json:"sort,omitempty"`
	Boost                map[string]float64         `json:"boost,omitempty"`
	Affinity             map[string]float64         `json:"affinity,omitempty"`
	Pin                  []int64                    `json:"pin,omitempty"`
	PinIgnoreFilters     bool                       `json:"pin_ignore_filters,omitempty"`
	Exclude              []int64                    `json:"exclude,omitempty"`
	Diversity            *DiversitySpec             `json:"diversity,omitempty"`
	Limit                int                        `json:"limit,omitempty"`
	Offset               int                        `json:"offset,omitempty"`
	CandidateLimit       int                        `json:"candidate_limit,omitempty"`
	Explain              bool                       `json:"explain,omitempty"`
	AttributesToRetrieve []string                   `json:"attributes_to_retrieve,omitempty"`
	Highlight            bool                       `json:"highlight,omitempty"`
	HighlightPreTag      string                     `json:"highlight_pre_tag,omitempty"`
	HighlightPostTag     string                     `json:"highlight_post_tag,omitempty"`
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
	TextScore     float64       `json:"text_score"`
	BusinessBoost float64       `json:"business_boost"`
	AffinityBoost float64       `json:"affinity_boost"`
	RuleBoost     float64       `json:"rule_boost"`
	RulePenalty   float64       `json:"rule_penalty"`
	Total         float64       `json:"total"`
	Terms         []TermExplain `json:"terms"`
}

// SearchHit represents a single ranked hit from `silt_search`.
type SearchHit struct {
	DocID      uint32            `json:"doc_id"`
	ExternalID int64             `json:"external_id"`
	Score      float64           `json:"score"`
	Pinned     bool              `json:"pinned"`
	Explain    *ScoreExplain     `json:"explain,omitempty"`
	Fields     map[string]any    `json:"fields,omitempty"`
	Highlights map[string]string `json:"highlights,omitempty"`
}

// FacetBucket represents a `(value, count)` bucket returned by Roaring facet aggregation.
// Label is populated for dictionary-encoded string / string[] facet fields.
type FacetBucket struct {
	Value uint32 `json:"value"`
	Count uint64 `json:"count"`
	Label string `json:"label,omitempty"`
}

// SearchResponse is returned by `silt_search`.
type SearchResponse struct {
	Hits      []SearchHit              `json:"hits"`
	TotalHits uint64                   `json:"total_hits"`
	Facets    map[string][]FacetBucket `json:"facets"`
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
	var raw string
	if err := c.db.QueryRowContext(ctx, "SELECT silt_search(?, ?)", alias, string(payload)).Scan(&raw); err != nil {
		return nil, fmt.Errorf("silt_search(%q): %w", alias, err)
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
	rows, err := c.db.QueryContext(
		ctx,
		"SELECT rank, doc_id, score, pinned FROM silt_hits(?, ?) ORDER BY rank ASC",
		alias,
		string(payload),
	)
	if err != nil {
		return nil, fmt.Errorf("silt_hits(%q): %w", alias, err)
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
