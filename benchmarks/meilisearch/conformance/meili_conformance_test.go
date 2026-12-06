package conformance

import (
	"context"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	meili "github.com/meilisearch/meilisearch-go"
)

func freePort(t *testing.T) int {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	port := ln.Addr().(*net.TCPAddr).Port
	_ = ln.Close()
	return port
}

func serverBin(t *testing.T) (string, []string) {
	t.Helper()
	if env := os.Getenv("MEILI_SERVER_BIN"); env != "" {
		return env, []string{"--no-analytics", "--log-level", "ERROR"}
	}
	root, err := filepath.Abs("../../..")
	if err != nil {
		t.Fatalf("abs: %v", err)
	}
	return filepath.Join(root, "build", "keel-meili"), []string{"-q"}
}

func startServer(t *testing.T, dbPath string, masterKey string) (string, func()) {
	t.Helper()
	bin, extra := serverBin(t)
	port := freePort(t)
	addr := fmt.Sprintf("127.0.0.1:%d", port)
	args := append([]string{"--http-addr", addr, "--db-path", dbPath}, extra...)
	if masterKey != "" {
		args = append(args, "--master-key", masterKey)
	}
	cmd := exec.Command(bin, args...)
	outBuf := &strings.Builder{}
	cmd.Stdout = outBuf
	cmd.Stderr = outBuf
	if err := cmd.Start(); err != nil {
		t.Fatalf("start %s: %v", bin, err)
	}

	url := fmt.Sprintf("http://%s", addr)
	client := meili.New(url)
	ctx := context.Background()
	deadline := time.Now().Add(5 * time.Second)
	ready := false
	for time.Now().Before(deadline) {
		if h, err := client.Health(ctx); err == nil && h.Status == "available" {
			ready = true
			break
		}
		time.Sleep(20 * time.Millisecond)
	}
	if !ready {
		_ = cmd.Process.Kill()
		_ = cmd.Wait()
		t.Fatalf("server %s never became healthy; output:\n%s", bin, outBuf.String())
	}

	stop := func() {
		_ = cmd.Process.Signal(os.Interrupt)
		done := make(chan error, 1)
		go func() { done <- cmd.Wait() }()
		select {
		case <-done:
		case <-time.After(2 * time.Second):
			_ = cmd.Process.Kill()
			<-done
		}
	}
	return url, stop
}

type taskWaiter struct {
	t *testing.T
	c meili.ServiceManager
}

func (w taskWaiter) ok(ti *meili.TaskInfo, err error) *meili.Task {
	w.t.Helper()
	if err != nil {
		w.t.Fatalf("task call failed: %v", err)
	}
	task, err := w.c.WaitForTask(context.Background(), ti.TaskUID, 10*time.Millisecond)
	if err != nil {
		w.t.Fatalf("WaitForTask(%d): %v", ti.TaskUID, err)
	}
	if task.Status != meili.TaskStatusSucceeded {
		w.t.Fatalf("task %d (%s) status=%s err=%+v", task.UID, task.Type, task.Status, task.Error)
	}
	return task
}

type Movie struct {
	ID          int      `json:"id"`
	Title       string   `json:"title"`
	Overview    string   `json:"overview"`
	Genres      []string `json:"genres"`
	ReleaseDate int64    `json:"release_date"`
	Rating      float64  `json:"rating,omitempty"`
	Director    string   `json:"director,omitempty"`
}

func sampleMovies() []Movie {
	return []Movie{
		{ID: 1, Title: "The Matrix", Overview: "A computer hacker learns from mysterious rebels about the true nature of his reality", Genres: []string{"Action", "Sci-Fi"}, ReleaseDate: 922838400, Rating: 8.7, Director: "Wachowski"},
		{ID: 2, Title: "The Matrix Reloaded", Overview: "Neo and the rebel leaders estimate that they have 72 hours until Zion falls", Genres: []string{"Action", "Sci-Fi"}, ReleaseDate: 1052956800, Rating: 7.2, Director: "Wachowski"},
		{ID: 3, Title: "Interstellar", Overview: "A team of explorers travel through a wormhole in space to ensure humanity survives", Genres: []string{"Adventure", "Drama", "Sci-Fi"}, ReleaseDate: 1415145600, Rating: 8.6, Director: "Nolan"},
		{ID: 4, Title: "Inception", Overview: "A thief who steals corporate secrets through dream-sharing technology plants an idea", Genres: []string{"Action", "Sci-Fi", "Thriller"}, ReleaseDate: 1279238400, Rating: 8.8, Director: "Nolan"},
		{ID: 5, Title: "The Godfather", Overview: "The aging patriarch of an organized crime dynasty transfers control of his empire", Genres: []string{"Crime", "Drama"}, ReleaseDate: 69552000, Rating: 9.2, Director: "Coppola"},
		{ID: 6, Title: "Toy Story", Overview: "A cowboy doll is profoundly threatened when a new spaceman action figure arrives", Genres: []string{"Animation", "Comedy", "Family"}, ReleaseDate: 816912000, Rating: 8.3, Director: "Lasseter"},
		{ID: 7, Title: "Dark Knight", Overview: "Batman faces the Joker who wreaks havoc and chaos on the people of Gotham", Genres: []string{"Action", "Crime", "Drama"}, ReleaseDate: 1216339200, Rating: 9.0, Director: "Nolan"},
		{ID: 8, Title: "Space Odyssey", Overview: "Humanity discovers a mysterious monolith buried beneath the lunar surface in space", Genres: []string{"Sci-Fi", "Mystery"}, ReleaseDate: -55123200, Rating: 8.3, Director: "Kubrick"},
	}
}

func hitID(t *testing.T, raw meili.Hit) int {
	t.Helper()
	var m struct {
		ID int `json:"id"`
	}
	b, err := json.Marshal(raw)
	if err != nil {
		t.Fatalf("marshal hit: %v", err)
	}
	if err := json.Unmarshal(b, &m); err != nil {
		t.Fatalf("unmarshal hit: %v", err)
	}
	return m.ID
}

func TestHealthVersionAndStats(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)

	h, err := c.Health(ctx)
	if err != nil || h.Status != "available" {
		t.Fatalf("Health: %+v err=%v", h, err)
	}
	v, err := c.Version(ctx)
	if err != nil || v.PkgVersion == "" {
		t.Fatalf("Version: %+v err=%v", v, err)
	}
	st, err := c.GetStats(ctx, nil)
	if err != nil || st == nil {
		t.Fatalf("GetStats: %+v err=%v", st, err)
	}
}

func TestIndexLifecycleAndTasks(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}

	w.ok(c.CreateIndex(ctx, &meili.IndexConfig{Uid: "books", PrimaryKey: "book_id"}))

	idx, err := c.GetIndex(ctx, "books")
	if err != nil || idx.UID != "books" || idx.PrimaryKey != "book_id" {
		t.Fatalf("GetIndex: %+v err=%v", idx, err)
	}

	list, err := c.ListIndexes(ctx, nil)
	if err != nil || len(list.Results) != 1 || list.Results[0].UID != "books" {
		t.Fatalf("ListIndexes: %+v err=%v", list, err)
	}

	w.ok(c.DeleteIndex(ctx, "books"))

	if _, err := c.GetIndex(ctx, "books"); err == nil {
		t.Fatalf("expected 404 after DeleteIndex")
	}
}

func TestDocumentCRUDAndPartialUpdate(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}

	idx := c.Index("movies")
	w.ok(idx.AddDocuments(ctx, sampleMovies()[:3], nil))

	var m Movie
	if err := idx.GetDocument(ctx, "1", nil, &m); err != nil {
		t.Fatalf("GetDocument: %v", err)
	}
	if m.Title != "The Matrix" {
		t.Fatalf("expected The Matrix, got %q", m.Title)
	}

	w.ok(idx.UpdateDocuments(ctx, []map[string]any{{"id": 1, "rating": 9.9}}, nil))

	var m2 Movie
	if err := idx.GetDocument(ctx, "1", nil, &m2); err != nil {
		t.Fatalf("GetDocument after patch: %v", err)
	}
	if m2.Title != "The Matrix" || m2.Rating < 9.8 {
		t.Fatalf("partial update failed: %+v", m2)
	}

	w.ok(idx.DeleteDocument(ctx, "2", nil))
	stats, err := idx.GetStats(ctx, nil)
	if err != nil || stats.NumberOfDocuments != 2 {
		t.Fatalf("expected 2 docs, got %+v err=%v", stats, err)
	}

	w.ok(idx.DeleteDocuments(ctx, []string{"1"}, nil))
	stats, _ = idx.GetStats(ctx, nil)
	if stats.NumberOfDocuments != 1 {
		t.Fatalf("expected 1 doc after batch delete, got %d", stats.NumberOfDocuments)
	}

	w.ok(idx.DeleteAllDocuments(ctx, nil))
	stats, _ = idx.GetStats(ctx, nil)
	if stats.NumberOfDocuments != 0 {
		t.Fatalf("expected 0 docs after deleteAll, got %d", stats.NumberOfDocuments)
	}
}

func TestTypoToleranceAndPrefixSearch(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}
	idx := c.Index("movies")
	w.ok(idx.AddDocuments(ctx, sampleMovies(), nil))

	// 1-typo deletion: "matrx" -> The Matrix
	res, err := idx.Search(ctx, "matrx", &meili.SearchRequest{})
	if err != nil || len(res.Hits) < 1 || hitID(t, res.Hits[0]) != 1 {
		t.Fatalf("1-typo deletion search failed: hits=%d err=%v", len(res.Hits), err)
	}

	// 1-typo transposition: "matirx" -> The Matrix
	res, err = idx.Search(ctx, "matirx", &meili.SearchRequest{})
	if err != nil || len(res.Hits) < 1 || hitID(t, res.Hits[0]) != 1 {
		t.Fatalf("1-typo transposition search failed: hits=%d err=%v", len(res.Hits), err)
	}

	// 2-typo (word len >= 9): "intrstelar" -> Interstellar
	res, err = idx.Search(ctx, "intrstelar", &meili.SearchRequest{})
	if err != nil || len(res.Hits) < 1 || hitID(t, res.Hits[0]) != 3 {
		t.Fatalf("2-typo search failed: hits=%d err=%v", len(res.Hits), err)
	}

	// Prefix search: "interst" -> Interstellar
	res, err = idx.Search(ctx, "interst", &meili.SearchRequest{})
	if err != nil || len(res.Hits) < 1 || hitID(t, res.Hits[0]) != 3 {
		t.Fatalf("prefix search failed: hits=%d err=%v", len(res.Hits), err)
	}
}

func TestRankingRulesWordsProximityAttribute(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}
	idx := c.Index("movies")
	w.ok(idx.UpdateSearchableAttributes(ctx, &[]string{"title", "overview"}))
	w.ok(idx.AddDocuments(ctx, sampleMovies(), nil))

	// "space" appears in title of #8 (Space Odyssey) and overview of #3 (Interstellar) -> #8 ranks first!
	res, err := idx.Search(ctx, "space", &meili.SearchRequest{})
	if err != nil || len(res.Hits) < 2 {
		t.Fatalf("search 'space' failed: hits=%d err=%v", len(res.Hits), err)
	}
	if hitID(t, res.Hits[0]) != 8 {
		t.Fatalf("expected title match #8 (Space Odyssey) first, got #%d", hitID(t, res.Hits[0]))
	}

	// "matrix reloaded" -> #2 matches both words, must beat #1!
	res2, err := idx.Search(ctx, "matrix reloaded", &meili.SearchRequest{})
	if err != nil || len(res2.Hits) < 1 || hitID(t, res2.Hits[0]) != 2 {
		t.Fatalf("expected #2 (The Matrix Reloaded) first, got err=%v", err)
	}
}

func TestFilterExpressionsAndErrorHandling(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}
	idx := c.Index("movies")
	w.ok(idx.AddDocuments(ctx, sampleMovies(), nil))

	if _, err := idx.Search(ctx, "", &meili.SearchRequest{Filter: `genres = "Action"`}); err == nil {
		t.Fatalf("expected error when filtering on non-filterable attribute")
	}

	w.ok(idx.UpdateFilterableAttributes(ctx, &[]any{"genres", "release_date", "rating", "director"}))

	res, err := idx.Search(ctx, "", &meili.SearchRequest{
		Filter: `genres = "Sci-Fi" AND release_date >= 1000000000 AND rating 8.0 TO 9.0`,
	})
	if err != nil {
		t.Fatalf("complex filter search: %v", err)
	}
	if len(res.Hits) != 2 {
		t.Fatalf("expected 2 filtered hits, got %d", len(res.Hits))
	}

	res2, err := idx.Search(ctx, "", &meili.SearchRequest{
		Filter: `director IN ["Nolan", "Coppola"] AND NOT genres = "Crime"`,
	})
	if err != nil {
		t.Fatalf("IN/NOT filter: %v", err)
	}
	if len(res2.Hits) != 2 {
		t.Fatalf("expected 2 IN/NOT hits, got %d", len(res2.Hits))
	}

	res3, err := idx.Search(ctx, "", &meili.SearchRequest{
		Filter: []any{[]string{`genres = "Animation"`, `genres = "Mystery"`}},
	})
	if err != nil || len(res3.Hits) != 2 {
		t.Fatalf("array filter syntax failed: hits=%d err=%v", len(res3.Hits), err)
	}
}

func TestSortingAscDescAndErrors(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}
	idx := c.Index("movies")
	w.ok(idx.AddDocuments(ctx, sampleMovies(), nil))

	if _, err := idx.Search(ctx, "", &meili.SearchRequest{Sort: []string{"release_date:desc"}}); err == nil {
		t.Fatalf("expected error sorting on non-sortable attribute")
	}

	w.ok(idx.UpdateSortableAttributes(ctx, &[]string{"release_date", "title"}))

	resDesc, err := idx.Search(ctx, "", &meili.SearchRequest{Sort: []string{"release_date:desc"}})
	if err != nil || len(resDesc.Hits) != 8 {
		t.Fatalf("sort desc: %v", err)
	}
	if hitID(t, resDesc.Hits[0]) != 3 || hitID(t, resDesc.Hits[7]) != 8 {
		t.Fatalf("sort desc order wrong: first=%d last=%d", hitID(t, resDesc.Hits[0]), hitID(t, resDesc.Hits[7]))
	}

	resAsc, err := idx.Search(ctx, "", &meili.SearchRequest{Sort: []string{"title:asc"}})
	if err != nil || hitID(t, resAsc.Hits[0]) != 7 {
		t.Fatalf("sort title:asc wrong: first=%d err=%v", hitID(t, resAsc.Hits[0]), err)
	}
}

func TestFacetsDistributionAndStats(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}
	idx := c.Index("movies")
	w.ok(idx.UpdateFilterableAttributes(ctx, &[]any{"genres", "release_date"}))
	w.ok(idx.AddDocuments(ctx, sampleMovies(), nil))

	res, err := idx.Search(ctx, "", &meili.SearchRequest{
		Facets: []string{"genres", "release_date"},
	})
	if err != nil {
		t.Fatalf("facet search: %v", err)
	}
	var fd map[string]map[string]int
	if err := json.Unmarshal(res.FacetDistribution, &fd); err != nil {
		t.Fatalf("unmarshal facetDistribution: %v", err)
	}
	if fd["genres"]["Sci-Fi"] != 5 || fd["genres"]["Action"] != 4 {
		t.Fatalf("unexpected genre facets: %+v", fd["genres"])
	}
}

func TestHighlightingCroppingAndMatchesPosition(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}
	idx := c.Index("movies")
	w.ok(idx.AddDocuments(ctx, sampleMovies(), nil))

	res, err := idx.Search(ctx, "matrix", &meili.SearchRequest{
		AttributesToRetrieve:  []string{"id", "title"},
		AttributesToHighlight: []string{"title"},
		HighlightPreTag:       "<mark>",
		HighlightPostTag:      "</mark>",
		ShowMatchesPosition:   true,
	})
	if err != nil || len(res.Hits) < 1 {
		t.Fatalf("highlight search failed: %v", err)
	}
	b, _ := json.Marshal(res.Hits[0])
	var decoded struct {
		ID        int    `json:"id"`
		Title     string `json:"title"`
		Overview  string `json:"overview"`
		Formatted struct {
			Title string `json:"title"`
		} `json:"_formatted"`
		MatchesPosition map[string][]struct {
			Start  int `json:"start"`
			Length int `json:"length"`
		} `json:"_matchesPosition"`
	}
	if err := json.Unmarshal(b, &decoded); err != nil {
		t.Fatalf("unmarshal hit: %v", err)
	}
	if !strings.Contains(decoded.Formatted.Title, "<mark>Matrix</mark>") {
		t.Fatalf("missing highlighted tag in _formatted.title: %q", decoded.Formatted.Title)
	}
	if len(decoded.MatchesPosition["title"]) == 0 {
		t.Fatalf("missing _matchesPosition.title in hit: %+v", decoded.MatchesPosition)
	}
	if decoded.Overview != "" {
		t.Fatalf("attributesToRetrieve did not exclude overview: %q", decoded.Overview)
	}
}

func TestPaginationAndMatchingStrategy(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}
	idx := c.Index("movies")
	w.ok(idx.AddDocuments(ctx, sampleMovies(), nil))

	hpp := int64(3)
	res, err := idx.Search(ctx, "", &meili.SearchRequest{Page: 2, HitsPerPage: &hpp})
	if err != nil {
		t.Fatalf("paginated search: %v", err)
	}
	if len(res.Hits) != 3 || res.TotalHits != 8 || res.TotalPages != 3 {
		t.Fatalf("unexpected pagination: hits=%d totalHits=%d totalPages=%d", len(res.Hits), res.TotalHits, res.TotalPages)
	}

	resAll, err := idx.Search(ctx, "matrix nonexistentword", &meili.SearchRequest{MatchingStrategy: meili.All})
	if err != nil || len(resAll.Hits) != 0 {
		t.Fatalf("expected 0 hits for matchingStrategy=all, got %d err=%v", len(resAll.Hits), err)
	}
}

func TestSynonymsStopWordsAndDistinct(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}
	idx := c.Index("movies")
	w.ok(idx.UpdateSynonyms(ctx, &map[string][]string{"cyber": {"hacker"}}))
	w.ok(idx.UpdateStopWords(ctx, &[]string{"the"}))
	w.ok(idx.UpdateDistinctAttribute(ctx, "director"))
	w.ok(idx.AddDocuments(ctx, sampleMovies(), nil))

	res, err := idx.Search(ctx, "cyber", &meili.SearchRequest{})
	if err != nil || len(res.Hits) != 1 || hitID(t, res.Hits[0]) != 1 {
		t.Fatalf("synonym search failed: hits=%d err=%v", len(res.Hits), err)
	}

	res2, err := idx.Search(ctx, "nolan", &meili.SearchRequest{})
	if err != nil || len(res2.Hits) != 1 {
		t.Fatalf("distinctAttribute failed: expected 1 Nolan hit, got %d err=%v", len(res2.Hits), err)
	}
}

func TestMultiSearch(t *testing.T) {
	ctx := context.Background()
	url, stop := startServer(t, t.TempDir(), "")
	defer stop()
	c := meili.New(url)
	w := taskWaiter{t, c}
	idx := c.Index("movies")
	w.ok(idx.AddDocuments(ctx, sampleMovies(), nil))

	ms, err := c.MultiSearch(ctx, &meili.MultiSearchRequest{
		Queries: []*meili.SearchRequest{
			{IndexUID: "movies", Query: "matrix"},
			{IndexUID: "movies", Query: "godfather"},
		},
	})
	if err != nil || len(ms.Results) != 2 {
		t.Fatalf("MultiSearch failed: %+v err=%v", ms, err)
	}
	if hitID(t, ms.Results[0].Hits[0]) != 1 || hitID(t, ms.Results[1].Hits[0]) != 5 {
		t.Fatalf("MultiSearch wrong results")
	}
}

func TestMasterKeyAuthentication(t *testing.T) {
	ctx := context.Background()
	secret := "keel-super-secret-master-key-1234"
	url, stop := startServer(t, t.TempDir(), secret)
	defer stop()

	noAuth := meili.New(url)
	if h, err := noAuth.Health(ctx); err != nil || h.Status != "available" {
		t.Fatalf("health without auth should succeed: %v", err)
	}
	if _, err := noAuth.ListIndexes(ctx, nil); err == nil {
		t.Fatalf("expected 401 without master key")
	}
	badAuth := meili.New(url, meili.WithAPIKey("wrong-key"))
	if _, err := badAuth.ListIndexes(ctx, nil); err == nil {
		t.Fatalf("expected 403 with wrong master key")
	}
	goodAuth := meili.New(url, meili.WithAPIKey(secret))
	if _, err := goodAuth.ListIndexes(ctx, nil); err != nil {
		t.Fatalf("valid master key failed: %v", err)
	}
}

func TestCrashRestartPersistence(t *testing.T) {
	ctx := context.Background()
	dbDir := t.TempDir()
	url1, stop1 := startServer(t, dbDir, "")
	c1 := meili.New(url1)
	w1 := taskWaiter{t, c1}
	idx1 := c1.Index("movies")
	w1.ok(idx1.UpdateFilterableAttributes(ctx, &[]any{"genres"}))
	w1.ok(idx1.AddDocuments(ctx, sampleMovies(), nil))
	stop1()

	url2, stop2 := startServer(t, dbDir, "")
	defer stop2()
	c2 := meili.New(url2)
	idx2 := c2.Index("movies")
	res, err := idx2.Search(ctx, "interstelar", &meili.SearchRequest{Filter: `genres = "Sci-Fi"`})
	if err != nil || len(res.Hits) != 1 || hitID(t, res.Hits[0]) != 3 {
		t.Fatalf("persistence replay failed: hits=%d err=%v", len(res.Hits), err)
	}
}
