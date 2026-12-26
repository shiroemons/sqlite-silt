package silt

import (
	"bytes"
	"context"
	"database/sql"
	"database/sql/driver"
	"encoding/json"
	"io"
	"os"
	"reflect"
	"strings"
	"testing"
)

// lastSQL and lastArgs are what the last call got. lastQueryJSON is its second argument.
var (
	lastSQL       string
	lastArgs      []any
	lastQueryJSON string
)

type stubDriver struct{}

type stubConn struct{}

type stubRows struct {
	cols []string
	data [][]driver.Value
	idx  int
}

func (d stubDriver) Open(_ string) (driver.Conn, error) { return stubConn{}, nil }
func (stubConn) Prepare(_ string) (driver.Stmt, error)  { return nil, driver.ErrSkip }
func (stubConn) Close() error                           { return nil }
func (stubConn) Begin() (driver.Tx, error)              { return nil, driver.ErrSkip }

func (stubConn) QueryContext(_ context.Context, query string, args []driver.NamedValue) (driver.Rows, error) {
	lastSQL, lastArgs = query, nil
	for _, arg := range args {
		lastArgs = append(lastArgs, arg.Value)
	}
	switch {
	case strings.HasPrefix(query, "SELECT silt_open"):
		return &stubRows{
			cols: []string{"res"},
			data: [][]driver.Value{{`{"status":"ok","alias":"catalog","doc_count":3,"term_count":17,"extension_version":"0.1.0"}`}},
		}, nil
	case strings.HasPrefix(query, "SELECT silt_reload"):
		return &stubRows{
			cols: []string{"res"},
			data: [][]driver.Value{{`{"status":"reloaded","alias":"catalog","doc_count":4,"term_count":21,"extension_version":"0.1.0"}`}},
		}, nil
	case strings.HasPrefix(query, "SELECT silt_info"):
		return &stubRows{
			cols: []string{"res"},
			data: [][]driver.Value{{`{"alias":"catalog","extension_version":"0.1.0","info":{"doc_count":3},"policy":{"max_limit":50,"allow_explain":false,"allowed_attributes":["title"]}}`}},
		}, nil
	case strings.HasPrefix(query, "SELECT silt_close"):
		return &stubRows{
			cols: []string{"res"},
			data: [][]driver.Value{{int64(1)}},
		}, nil
	case strings.HasPrefix(query, "SELECT silt_search"):
		lastQueryJSON, _ = args[1].Value.(string)
		return &stubRows{
			cols: []string{"res"},
			data: [][]driver.Value{{`{"hits":[{"doc_id":1,"external_id":102,"score":0.95,"pinned":false}],"total_hits":1,"facets":{"category_id":[{"value":10,"count":1}]}}`}},
		}, nil
	default:
		lastQueryJSON, _ = args[1].Value.(string)
		return &stubRows{
			cols: []string{"rank", "doc_id", "score", "pinned"},
			data: [][]driver.Value{
				{int64(1), int64(102), float64(0.95), int64(0)},
				{int64(2), int64(104), float64(0.81), int64(1)},
			},
		}, nil
	}
}

func (r *stubRows) Columns() []string { return r.cols }
func (r *stubRows) Close() error      { return nil }
func (r *stubRows) Next(dest []driver.Value) error {
	if r.idx >= len(r.data) {
		return io.EOF
	}
	copy(dest, r.data[r.idx])
	r.idx++
	return nil
}

func init() {
	sql.Register("silt_stub", stubDriver{})
}

func TestResolveLibraryPath(t *testing.T) {
	p, err := ResolveLibraryPath("")
	if err != nil {
		t.Fatalf("ResolveLibraryPath failed: %v", err)
	}
	if !strings.Contains(p, "libsilt") {
		t.Fatalf("unexpected library path: %s", p)
	}
}

func TestQueryWireEncoding(t *testing.T) {
	q := Query{
		Q: "まぐかっぷ",
		Filter: map[string]FilterPredicate{
			"category_id": FilterIn(10, 20),
			"tags":        FilterInStrings("gift", "sale"),
			"price_yen":   FilterRange(NumericRange{Gte: Float64Ptr(500), Lte: Float64Ptr(5000)}),
		},
		Facets:               []string{"brand_id", "tags"},
		Sort:                 []string{"price_yen:asc", "_score:desc"},
		Limit:                20,
		Explain:              true,
		AttributesToRetrieve: []string{"title", "price_yen"},
		Highlight:            true,
		HighlightPreTag:      "<mark>",
		HighlightPostTag:     "</mark>",
	}
	raw, err := json.Marshal(q)
	if err != nil {
		t.Fatalf("marshal failed: %v", err)
	}
	s := string(raw)
	if !strings.Contains(s, `"category_id":[10,20]`) {
		t.Fatalf("expected untagged array filter, got: %s", s)
	}
	if !strings.Contains(s, `"tags":["gift","sale"]`) {
		t.Fatalf("expected untagged string array filter, got: %s", s)
	}
	if !strings.Contains(s, `"price_yen":{"gte":500,"lte":5000}`) {
		t.Fatalf("expected numeric range filter, got: %s", s)
	}
	if !strings.Contains(s, `"sort":["price_yen:asc","_score:desc"]`) {
		t.Fatalf("expected sort clauses, got: %s", s)
	}
	if !strings.Contains(s, `"attributes_to_retrieve":["title","price_yen"]`) || !strings.Contains(s, `"highlight":true`) {
		t.Fatalf("expected stored fields and highlight flags, got: %s", s)
	}
}

func TestLogRecordsKeepTheirJSON(t *testing.T) {
	const record = `{"event":"search","query":"マグ","query_normalized":"まぐ","query_id":"0123456789abcdef0123456789abcdef","total_hits":0,"hit_ids":["102"],"offset":0,"limit":10,"filters":"category_id:10","sort":"price_yen:asc","applied_rules":["r1"],"silt_version":"0.21.0"}`
	var res SearchResponse
	if err := json.Unmarshal([]byte(`{"hits":[],"total_hits":0,"facets":{},"log_record":`+record+`}`), &res); err != nil {
		t.Fatalf("unmarshal failed: %v", err)
	}
	line, err := json.Marshal(res.LogRecord)
	if err != nil || string(line) != record {
		t.Fatalf("expected %s, got: %s, err=%v", record, line, err)
	}

	query, err := json.Marshal(Query{Q: "マグ", LogRecord: true})
	if err != nil || !strings.Contains(string(query), `"log_record":true`) {
		t.Fatalf("expected the query to ask for a record, got: %s, err=%v", query, err)
	}
}

func TestClientLifecycleAndSearch(t *testing.T) {
	db, err := sql.Open("silt_stub", ":memory:")
	if err != nil {
		t.Fatalf("sql.Open: %v", err)
	}
	defer db.Close()

	client, err := NewClient(db)
	if err != nil {
		t.Fatalf("NewClient: %v", err)
	}

	ctx := context.Background()
	opened, err := client.Open(ctx, "catalog", "/data/catalog.silt")
	if err != nil || opened.Status != "ok" || opened.DocCount != 3 {
		t.Fatalf("Open unexpected: %+v, err=%v", opened, err)
	}

	info, err := client.Info(ctx, "catalog")
	if err != nil || info.Alias != "catalog" {
		t.Fatalf("Info unexpected: %+v, err=%v", info, err)
	}

	res, err := client.Search(ctx, "catalog", Query{Q: "まぐかっぷ", Limit: 10})
	if err != nil || res.TotalHits != 1 || len(res.Hits) != 1 || res.Hits[0].ExternalID != 102 {
		t.Fatalf("Search unexpected: %+v, err=%v", res, err)
	}

	hits, err := client.Hits(ctx, "catalog", Query{Q: "まぐかっぷ", Limit: 10})
	if err != nil || len(hits) != 2 || hits[0].DocID != 102 || !hits[1].Pinned {
		t.Fatalf("Hits unexpected: %+v, err=%v", hits, err)
	}

	reloaded, err := client.Reload(ctx, "catalog", "/data/catalog_v2.silt")
	if err != nil || reloaded.Status != "reloaded" || reloaded.DocCount != 4 {
		t.Fatalf("Reload unexpected: %+v, err=%v", reloaded, err)
	}

	closed, err := client.Close(ctx, "catalog")
	if err != nil || !closed {
		t.Fatalf("Close unexpected: closed=%v, err=%v", closed, err)
	}
}

func TestQueriesLeaveTheDefaultsToTheIndex(t *testing.T) {
	db, err := sql.Open("silt_stub", ":memory:")
	if err != nil {
		t.Fatalf("sql.Open: %v", err)
	}
	defer db.Close()
	client, err := NewClient(db)
	if err != nil {
		t.Fatalf("NewClient: %v", err)
	}

	ctx := context.Background()
	query := Query{Q: "mug"}
	queryJSON := `{"q":"mug","highlight":false,"boost":{}}`
	for _, call := range []struct {
		search func() error
		want   string
	}{
		{func() error { _, err := client.Search(ctx, "catalog", query); return err }, `{"q":"mug"}`},
		{func() error { _, err := client.Hits(ctx, "catalog", query); return err }, `{"q":"mug"}`},
		{func() error { _, err := client.SearchJSON(ctx, "catalog", queryJSON); return err }, queryJSON},
		{func() error { _, err := client.HitsJSON(ctx, "catalog", queryJSON); return err }, queryJSON},
	} {
		lastQueryJSON = ""
		if err := call.search(); err != nil || lastQueryJSON != call.want {
			t.Fatalf("the index got %s instead of %s, err=%v", lastQueryJSON, call.want, err)
		}
	}
}

func newStubClient(t *testing.T) *Client {
	t.Helper()
	db, err := sql.Open("silt_stub", ":memory:")
	if err != nil {
		t.Fatalf("sql.Open: %v", err)
	}
	t.Cleanup(func() { db.Close() })
	client, err := NewClient(db)
	if err != nil {
		t.Fatalf("NewClient: %v", err)
	}
	return client
}

func TestPoliciesReachTheExtension(t *testing.T) {
	client := newStubClient(t)
	ctx := context.Background()
	raw, err := os.ReadFile("../testdata/policy.json")
	if err != nil {
		t.Fatal(err)
	}
	var cases struct {
		Policy json.RawMessage `json:"policy"`
	}
	if err := json.Unmarshal(raw, &cases); err != nil {
		t.Fatal(err)
	}
	var want bytes.Buffer
	if err := json.Compact(&want, cases.Policy); err != nil {
		t.Fatal(err)
	}

	policy := SearchPolicy{Preset: PresetStrictPublic, AllowedAttributes: []string{"title"}}
	query := Query{Q: "mug"}
	queryJSON := `{"q":"mug"}`
	joinSQL := "SELECT h.rank, h.doc_id, h.score, h.pinned FROM Silt_Hits( ?1, ?2 ,?3) AS h WHERE h.rank > ?4"
	for _, call := range []struct {
		sql  string
		args []any
		run  func() error
	}{
		{"SELECT silt_search(?, ?, ?)", []any{"catalog", queryJSON, want.String()}, func() error {
			_, err := client.SearchWithPolicy(ctx, "catalog", query, policy)
			return err
		}},
		{"SELECT silt_search(?, ?, ?)", []any{"catalog", queryJSON, want.String()}, func() error {
			_, err := client.SearchJSONWithPolicy(ctx, "catalog", queryJSON, policy)
			return err
		}},
		{"SELECT rank, doc_id, score, pinned FROM silt_hits(?, ?, ?) ORDER BY rank ASC", []any{"catalog", queryJSON, want.String()}, func() error {
			_, err := client.HitsWithPolicy(ctx, "catalog", query, policy)
			return err
		}},
		{"SELECT rank, doc_id, score, pinned FROM silt_hits(?, ?, ?) ORDER BY rank ASC", []any{"catalog", queryJSON, want.String()}, func() error {
			_, err := client.HitsJSONWithPolicy(ctx, "catalog", queryJSON, policy)
			return err
		}},
		{"SELECT silt_info(?, ?)", []any{"catalog", want.String()}, func() error {
			_, err := client.InfoWithPolicy(ctx, "catalog", policy)
			return err
		}},
		{joinSQL, []any{"catalog", queryJSON, want.String(), int64(0)}, func() error {
			rows, err := client.QueryJoinWithPolicy(ctx, "catalog", query, policy, joinSQL, 0)
			if err != nil {
				return err
			}
			return rows.Close()
		}},
	} {
		lastSQL, lastArgs = "", nil
		if err := call.run(); err != nil {
			t.Fatalf("%s: %v", call.sql, err)
		}
		if lastSQL != call.sql || !reflect.DeepEqual(lastArgs, call.args) {
			t.Fatalf("got %s with %q instead of %s with %q", lastSQL, lastArgs, call.sql, call.args)
		}
	}

	info, err := client.InfoWithPolicy(ctx, "catalog", policy)
	if err != nil || info.Alias != "catalog" || *info.Policy.MaxLimit != 50 || *info.Policy.AllowExplain {
		t.Fatalf("InfoWithPolicy unexpected: %+v, err=%v", info, err)
	}
}

func TestQueryJoinWithPolicyNeedsAPlaceForThePolicy(t *testing.T) {
	client := newStubClient(t)
	lastSQL = ""
	for _, joinSQL := range []string{
		"SELECT * FROM silt_hits(?, ?)",
		"SELECT * FROM silt_hits(?, ?) WHERE rank > ?",
		"SELECT ?, ?, ?",
	} {
		_, err := client.QueryJoinWithPolicy(context.Background(), "catalog", Query{}, SearchPolicy{}, joinSQL)
		if err == nil || !strings.Contains(err.Error(), "silt_hits(?, ?, ?)") || lastSQL != "" {
			t.Fatalf("%s: err=%v, ran %q", joinSQL, err, lastSQL)
		}
	}
}

func TestPolicyKeepsZeroValues(t *testing.T) {
	for _, tc := range []struct {
		policy SearchPolicy
		want   string
	}{
		{SearchPolicy{}, `{}`},
		{SearchPolicy{Preset: PresetStrictPublic}, `{"preset":"strict-public"}`},
		{SearchPolicy{Preset: PresetStrictPublic, AllowAllAttributes: true}, `{"preset":"strict-public","allow_all_attributes":true}`},
		{SearchPolicy{AllowedAttributes: []string{}}, `{"allowed_attributes":[]}`},
		{SearchPolicy{AllowedQueryAttributes: []string{}}, `{"allowed_query_attributes":[]}`},
		{SearchPolicy{MaxPinIDs: IntPtr(0), AllowExplain: BoolPtr(false)}, `{"max_pin_ids":0,"allow_explain":false}`},
	} {
		got, err := json.Marshal(tc.policy)
		if err != nil || string(got) != tc.want {
			t.Fatalf("got %s instead of %s, err=%v", got, tc.want, err)
		}
	}
}
