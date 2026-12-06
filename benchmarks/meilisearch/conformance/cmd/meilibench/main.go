package main

import (
	"bytes"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"sort"
	"sync"
	"sync/atomic"
	"time"
)

type BenchScenario struct {
	Name        string   `json:"name"`
	Path        string   `json:"path"`
	Bodies      []string `json:"-"`
	Workers     int      `json:"workers"`
	DurationSec float64  `json:"duration_sec"`
}

type ScenarioResult struct {
	Name          string         `json:"name"`
	Workers       int            `json:"workers"`
	Requests      int64          `json:"requests"`
	Errors        int64          `json:"errors"`
	QPS           float64        `json:"qps"`
	P50Ms         float64        `json:"p50_ms"`
	P95Ms         float64        `json:"p95_ms"`
	P99Ms         float64        `json:"p99_ms"`
	AvgHits       float64        `json:"avg_hits"`
	SampleTop     string         `json:"sample_top"`
	SampleTop3    []string       `json:"sample_top3,omitempty"`
	SampleEstHits int64          `json:"sample_est_hits"`
	SampleFacets  map[string]int `json:"sample_facets,omitempty"`
}

type IndexResult struct {
	Docs          int     `json:"docs"`
	VerifiedDocs  int     `json:"verified_docs"`
	SettingsMs    float64 `json:"settings_ms"`
	UploadIndexMs float64 `json:"upload_index_ms"`
	TotalMs       float64 `json:"total_ms"`
	DocsPerSec    float64 `json:"docs_per_sec"`
}

type IncrementalResult struct {
	UpsertDocs    int     `json:"upsert_docs"`
	DeleteDocs    int     `json:"delete_docs"`
	Upsert100Ms   float64 `json:"upsert_100_ms"`
	Delete20Ms    float64 `json:"delete_20_ms"`
	TotalMs       float64 `json:"total_ms"`
	FinalDocCount int     `json:"final_doc_count"`
}

type Output struct {
	Mode        string             `json:"mode"`
	Index       *IndexResult       `json:"index,omitempty"`
	Incremental *IncrementalResult `json:"incremental,omitempty"`
	Scenarios   []ScenarioResult   `json:"scenarios,omitempty"`
	TopHits     map[string]string  `json:"top_hits,omitempty"`
}

func makeClient(maxConns int) *http.Client {
	tr := &http.Transport{
		MaxIdleConns:        maxConns * 2,
		MaxIdleConnsPerHost: maxConns * 2,
		MaxConnsPerHost:     maxConns * 2,
		IdleConnTimeout:     90 * time.Second,
		DisableCompression:  true,
	}
	return &http.Client{
		Transport: tr,
		Timeout:   120 * time.Second,
	}
}

func doJSON(client *http.Client, method, url string, body []byte) (int, []byte, error) {
	var r io.Reader
	if body != nil {
		r = bytes.NewReader(body)
	}
	req, err := http.NewRequest(method, url, r)
	if err != nil {
		return 0, nil, err
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := client.Do(req)
	if err != nil {
		return 0, nil, err
	}
	defer resp.Body.Close()
	b, err := io.ReadAll(resp.Body)
	return resp.StatusCode, b, err
}

func waitTask(client *http.Client, baseURL string, uid int64) error {
	for {
		code, body, err := doJSON(client, "GET", fmt.Sprintf("%s/tasks/%d", baseURL, uid), nil)
		if err != nil {
			return err
		}
		if code != 200 {
			return fmt.Errorf("GET /tasks/%d status=%d body=%s", uid, code, string(body))
		}
		var t struct {
			Status string `json:"status"`
			Error  any    `json:"error"`
		}
		if err := json.Unmarshal(body, &t); err != nil {
			return err
		}
		if t.Status == "succeeded" {
			return nil
		}
		if t.Status == "failed" || t.Status == "canceled" {
			return fmt.Errorf("task %d %s: %+v", uid, t.Status, t.Error)
		}
		time.Sleep(2 * time.Millisecond)
	}
}

func getIndexDocCount(client *http.Client, baseURL string) (int, error) {
	code, body, err := doJSON(client, "GET", baseURL+"/indexes/movies/stats", nil)
	if err != nil {
		return 0, err
	}
	if code != 200 {
		return 0, fmt.Errorf("GET /indexes/movies/stats status=%d body=%s", code, string(body))
	}
	var st struct {
		NumberOfDocuments int `json:"numberOfDocuments"`
	}
	if err := json.Unmarshal(body, &st); err != nil {
		return 0, err
	}
	return st.NumberOfDocuments, nil
}

func runIndex(baseURL, datasetPath string) (*IndexResult, error) {
	raw, err := os.ReadFile(datasetPath)
	if err != nil {
		return nil, err
	}
	var docs []json.RawMessage
	if err := json.Unmarshal(raw, &docs); err != nil {
		return nil, err
	}
	client := makeClient(4)

	tTotal := time.Now()

	// 1. Configure settings first (best practice for Meilisearch so it only indexes once!)
	tSettings := time.Now()
	settingsBody := []byte(`{
		"searchableAttributes": ["title", "overview", "genres"],
		"filterableAttributes": ["genres", "release_date"],
		"sortableAttributes": ["release_date", "title"]
	}`)
	code, respBody, err := doJSON(client, "PATCH", baseURL+"/indexes/movies/settings", settingsBody)
	if err != nil || (code != 202 && code != 200) {
		return nil, fmt.Errorf("PATCH settings code=%d err=%v body=%s", code, err, string(respBody))
	}
	var ti struct {
		TaskUID int64 `json:"taskUid"`
	}
	if err := json.Unmarshal(respBody, &ti); err != nil {
		return nil, err
	}
	if err := waitTask(client, baseURL, ti.TaskUID); err != nil {
		return nil, err
	}
	settingsMs := float64(time.Since(tSettings).Microseconds()) / 1000.0

	// 2. Upload and index all 31,944 movies
	tUpload := time.Now()
	code, respBody, err = doJSON(client, "POST", baseURL+"/indexes/movies/documents?primaryKey=id", raw)
	if err != nil || (code != 202 && code != 200) {
		return nil, fmt.Errorf("POST documents code=%d err=%v body=%s", code, err, string(respBody))
	}
	if err := json.Unmarshal(respBody, &ti); err != nil {
		return nil, err
	}
	if err := waitTask(client, baseURL, ti.TaskUID); err != nil {
		return nil, err
	}
	uploadMs := float64(time.Since(tUpload).Microseconds()) / 1000.0
	totalMs := float64(time.Since(tTotal).Microseconds()) / 1000.0

	// Verify /indexes/movies/stats reports exact imported doc count!
	verified, err := getIndexDocCount(client, baseURL)
	if err != nil {
		return nil, err
	}
	if verified != len(docs) {
		return nil, fmt.Errorf("stats numberOfDocuments=%d != imported docs=%d", verified, len(docs))
	}

	return &IndexResult{
		Docs:          len(docs),
		VerifiedDocs:  verified,
		SettingsMs:    settingsMs,
		UploadIndexMs: uploadMs,
		TotalMs:       totalMs,
		DocsPerSec:    float64(len(docs)) / (totalMs / 1000.0),
	}, nil
}

func runIncremental(baseURL, datasetPath string) (*IncrementalResult, error) {
	client := makeClient(4)
	beforeCount, err := getIndexDocCount(client, baseURL)
	if err != nil {
		return nil, err
	}

	// Load the first 50 movie IDs deterministically from movies.json so Keel and Rust
	// overwrite the exact same 50 existing documents regardless of internal doc order.
	raw, err := os.ReadFile(datasetPath)
	if err != nil {
		return nil, fmt.Errorf("read dataset %s: %w", datasetPath, err)
	}
	var corpus []struct {
		ID any `json:"id"`
	}
	if err := json.Unmarshal(raw, &corpus); err != nil {
		return nil, fmt.Errorf("parse dataset %s: %w", datasetPath, err)
	}
	if len(corpus) < 50 {
		return nil, fmt.Errorf("dataset has only %d docs, need at least 50", len(corpus))
	}

	batch := make([]map[string]any, 0, 100)
	for i := 0; i < 50; i++ {
		batch = append(batch, map[string]any{
			"id":           corpus[i].ID,
			"title":        fmt.Sprintf("Updated Benchmark Film %d", i),
			"overview":     fmt.Sprintf("Revised director cut edition number %d featuring remastered soundtrack", i),
			"genres":       []string{"Action", "Drama"},
			"release_date": 1700000000 + i*86400,
		})
	}
	newIDs := make([]int, 0, 50)
	for i := 0; i < 50; i++ {
		id := 99000001 + i
		newIDs = append(newIDs, id)
		batch = append(batch, map[string]any{
			"id":           id,
			"title":        fmt.Sprintf("Quantum Horizon Chronicle %d", i),
			"overview":     fmt.Sprintf("An interstellar expedition uncovers ancient nebula relics across sector %d", i),
			"genres":       []string{"Science Fiction", "Adventure"},
			"release_date": 1730000000 + i*86400,
		})
	}
	upsertPayload, err := json.Marshal(batch)
	if err != nil {
		return nil, err
	}

	var ti struct {
		TaskUID int64 `json:"taskUid"`
	}

	// 1. Timed incremental upsert of 100 documents (50 overwrites + 50 inserts)
	tUpsert := time.Now()
	code, respBody, err := doJSON(client, "POST", baseURL+"/indexes/movies/documents", upsertPayload)
	if err != nil || (code != 202 && code != 200) {
		return nil, fmt.Errorf("incremental upsert code=%d err=%v body=%s", code, err, string(respBody))
	}
	if err := json.Unmarshal(respBody, &ti); err != nil {
		return nil, err
	}
	if err := waitTask(client, baseURL, ti.TaskUID); err != nil {
		return nil, err
	}
	upsertMs := float64(time.Since(tUpsert).Microseconds()) / 1000.0

	afterUpsert, err := getIndexDocCount(client, baseURL)
	if err != nil {
		return nil, err
	}
	if afterUpsert != beforeCount+50 {
		return nil, fmt.Errorf("after upsert doc count=%d, expected %d", afterUpsert, beforeCount+50)
	}

	// Verify overwritten doc & newly inserted sentinel doc are searchable
	checkHitTitle := func(q, wantTitle string) error {
		c, b, e := doJSON(client, "POST", baseURL+"/indexes/movies/search", []byte(fmt.Sprintf(`{"q":%q,"limit":10}`, q)))
		if e != nil || c != 200 {
			return fmt.Errorf("search %q failed: code=%d err=%v body=%s", q, c, e, string(b))
		}
		var r struct {
			Hits []struct {
				Title string `json:"title"`
			} `json:"hits"`
		}
		if err := json.Unmarshal(b, &r); err != nil {
			return fmt.Errorf("parse search %q: %w", q, err)
		}
		for _, h := range r.Hits {
			if h.Title == wantTitle {
				return nil
			}
		}
		return fmt.Errorf("search %q missing expected hit %q (got %+v)", q, wantTitle, r.Hits)
	}
	if err := checkHitTitle("Updated Benchmark Film 0", "Updated Benchmark Film 0"); err != nil {
		return nil, fmt.Errorf("post-upsert overwrite verification failed: %w", err)
	}
	if err := checkHitTitle("Quantum Horizon Chronicle 49", "Quantum Horizon Chronicle 49"); err != nil {
		return nil, fmt.Errorf("post-upsert insert verification failed: %w", err)
	}

	// 2. Timed incremental batch delete of 20 documents
	delIDs := newIDs[:20]
	delPayload, err := json.Marshal(delIDs)
	if err != nil {
		return nil, err
	}
	tDel := time.Now()
	code, respBody, err = doJSON(client, "POST", baseURL+"/indexes/movies/documents/delete-batch", delPayload)
	if err != nil || (code != 202 && code != 200) {
		return nil, fmt.Errorf("incremental delete-batch code=%d err=%v body=%s", code, err, string(respBody))
	}
	if err := json.Unmarshal(respBody, &ti); err != nil {
		return nil, err
	}
	if err := waitTask(client, baseURL, ti.TaskUID); err != nil {
		return nil, err
	}
	delMs := float64(time.Since(tDel).Microseconds()) / 1000.0

	finalCount, err := getIndexDocCount(client, baseURL)
	if err != nil {
		return nil, err
	}
	if finalCount != beforeCount+30 {
		return nil, fmt.Errorf("after delete doc count=%d, expected %d", finalCount, beforeCount+30)
	}

	// Verify deleted doc 99000001 is gone from GET and search, while surviving doc 99000050 remains
	code, _, err = doJSON(client, "GET", baseURL+"/indexes/movies/documents/99000001", nil)
	if err != nil || code != 404 {
		return nil, fmt.Errorf("deleted doc 99000001 expected 404, got code=%d err=%v", code, err)
	}
	code, srBody, err := doJSON(client, "POST", baseURL+"/indexes/movies/search", []byte(`{"q":"Quantum Horizon Chronicle 0","limit":10}`))
	if err != nil || code != 200 {
		return nil, fmt.Errorf("post-delete search failed: code=%d err=%v body=%s", code, err, string(srBody))
	}
	var delSearch struct {
		Hits []struct {
			ID    int    `json:"id"`
			Title string `json:"title"`
		} `json:"hits"`
	}
	if err := json.Unmarshal(srBody, &delSearch); err != nil {
		return nil, fmt.Errorf("parse post-delete search: %w", err)
	}
	for _, h := range delSearch.Hits {
		if h.ID == 99000001 || h.Title == "Quantum Horizon Chronicle 0" {
			return nil, fmt.Errorf("deleted doc still appears in search hits: %+v", h)
		}
	}
	if err := checkHitTitle("Quantum Horizon Chronicle 49", "Quantum Horizon Chronicle 49"); err != nil {
		return nil, fmt.Errorf("surviving doc missing after delete: %w", err)
	}

	return &IncrementalResult{
		UpsertDocs:    len(batch),
		DeleteDocs:    len(delIDs),
		Upsert100Ms:   upsertMs,
		Delete20Ms:    delMs,
		TotalMs:       upsertMs + delMs,
		FinalDocCount: finalCount,
	}, nil
}

func extractSampleDetails(body []byte) (int, string, []string, int64, map[string]int) {
	var single struct {
		EstimatedTotalHits int64 `json:"estimatedTotalHits"`
		Hits               []struct {
			Title string `json:"title"`
		} `json:"hits"`
		FacetDistribution map[string]map[string]int `json:"facetDistribution"`
		Results           []struct {
			EstimatedTotalHits int64 `json:"estimatedTotalHits"`
			Hits               []struct {
				Title string `json:"title"`
			} `json:"hits"`
		} `json:"results"`
	}
	if err := json.Unmarshal(body, &single); err != nil {
		return 0, "", nil, 0, nil
	}
	if len(single.Results) > 0 {
		total := 0
		var estSum int64
		var top3 []string
		for _, r := range single.Results {
			total += len(r.Hits)
			estSum += r.EstimatedTotalHits
			if len(r.Hits) > 0 && len(top3) < 3 {
				top3 = append(top3, r.Hits[0].Title)
			}
		}
		top := ""
		if len(top3) > 0 {
			top = top3[0]
		}
		return total, top, top3, estSum, nil
	}
	var top3 []string
	for i := 0; i < len(single.Hits) && i < 3; i++ {
		top3 = append(top3, single.Hits[i].Title)
	}
	top := ""
	if len(top3) > 0 {
		top = top3[0]
	}
	var facets map[string]int
	if g, ok := single.FacetDistribution["genres"]; ok && len(g) > 0 {
		facets = g
	}
	return len(single.Hits), top, top3, single.EstimatedTotalHits, facets
}

func runScenario(client *http.Client, baseURL string, sc BenchScenario) ScenarioResult {
	url := baseURL + sc.Path
	// Warmup (200ms)
	warmEnd := time.Now().Add(200 * time.Millisecond)
	sampleTop := ""
	var sampleTop3 []string
	var sampleEstHits int64
	var sampleFacets map[string]int
	for i := 0; time.Now().Before(warmEnd) || i < len(sc.Bodies); i++ {
		code, resp, err := doJSON(client, "POST", url, []byte(sc.Bodies[i%len(sc.Bodies)]))
		if err == nil && code == 200 && i == 0 {
			_, sampleTop, sampleTop3, sampleEstHits, sampleFacets = extractSampleDetails(resp)
		}
	}

	var totalReqs int64
	var totalErrs int64
	var totalHits int64
	var totalSamples int64
	latPerWorker := make([][]int64, sc.Workers)

	start := time.Now()
	deadline := start.Add(time.Duration(sc.DurationSec * float64(time.Second)))
	var wg sync.WaitGroup
	for w := 0; w < sc.Workers; w++ {
		wg.Add(1)
		go func(wid int) {
			defer wg.Done()
			lats := make([]int64, 0, 16384)
			nb := len(sc.Bodies)
			idx := wid
			var localReqs, localErrs, localHits, localSamples int64
			for time.Now().Before(deadline) {
				b := []byte(sc.Bodies[idx%nb])
				idx++
				t0 := time.Now()
				code, resp, err := doJSON(client, "POST", url, b)
				dt := time.Since(t0).Nanoseconds()
				if err != nil || code != 200 {
					localErrs++
				} else {
					localReqs++
					if len(lats) < 200000 {
						lats = append(lats, dt)
					}
					if localReqs%64 == 1 {
						nh, _, _, _, _ := extractSampleDetails(resp)
						localHits += int64(nh)
						localSamples++
					}
				}
			}
			atomic.AddInt64(&totalReqs, localReqs)
			atomic.AddInt64(&totalErrs, localErrs)
			atomic.AddInt64(&totalHits, localHits)
			atomic.AddInt64(&totalSamples, localSamples)
			latPerWorker[wid] = lats
		}(w)
	}
	wg.Wait()
	elapsed := time.Since(start).Seconds()

	allLats := make([]int64, 0, totalReqs)
	for _, ls := range latPerWorker {
		allLats = append(allLats, ls...)
	}
	sort.Slice(allLats, func(i, j int) bool { return allLats[i] < allLats[j] })
	pct := func(p float64) float64 {
		if len(allLats) == 0 {
			return 0
		}
		i := int(float64(len(allLats)-1) * p)
		return float64(allLats[i]) / 1e6
	}
	avgHits := 0.0
	if totalSamples > 0 {
		avgHits = float64(totalHits) / float64(totalSamples)
	}
	return ScenarioResult{
		Name:          sc.Name,
		Workers:       sc.Workers,
		Requests:      totalReqs,
		Errors:        totalErrs,
		QPS:           float64(totalReqs) / elapsed,
		P50Ms:         pct(0.50),
		P95Ms:         pct(0.95),
		P99Ms:         pct(0.99),
		AvgHits:       avgHits,
		SampleTop:     sampleTop,
		SampleTop3:    sampleTop3,
		SampleEstHits: sampleEstHits,
		SampleFacets:  sampleFacets,
	}
}

func defaultScenarios(workers int, dur float64) []BenchScenario {
	return []BenchScenario{
		{
			Name: "search_exact", Path: "/indexes/movies/search", Workers: workers, DurationSec: dur,
			Bodies: []string{
				`{"q":"matrix","limit":20}`,
				`{"q":"godfather","limit":20}`,
				`{"q":"inception","limit":20}`,
				`{"q":"alien","limit":20}`,
				`{"q":"batman","limit":20}`,
			},
		},
		{
			Name: "search_prefix", Path: "/indexes/movies/search", Workers: workers, DurationSec: dur,
			Bodies: []string{
				`{"q":"interst","limit":20}`,
				`{"q":"star w","limit":20}`,
				`{"q":"harry p","limit":20}`,
				`{"q":"jurass","limit":20}`,
				`{"q":"termin","limit":20}`,
			},
		},
		{
			Name: "search_typo_1", Path: "/indexes/movies/search", Workers: workers, DurationSec: dur,
			Bodies: []string{
				`{"q":"matrx","limit":20}`,
				`{"q":"incpetion","limit":20}`,
				`{"q":"godfater","limit":20}`,
				`{"q":"interstelar","limit":20}`,
				`{"q":"jurasic","limit":20}`,
			},
		},
		{
			Name: "search_multiword", Path: "/indexes/movies/search", Workers: workers, DurationSec: dur,
			Bodies: []string{
				`{"q":"dark knight","limit":20}`,
				`{"q":"lord rings","limit":20}`,
				`{"q":"pulp fiction","limit":20}`,
				`{"q":"space odyssey","limit":20}`,
				`{"q":"toy story","limit":20}`,
			},
		},
		{
			Name: "search_filter_sort", Path: "/indexes/movies/search", Workers: workers, DurationSec: dur,
			Bodies: []string{
				`{"q":"war","filter":"genres = \"Action\" AND release_date >= 946684800","sort":["release_date:desc"],"limit":20}`,
				`{"q":"love","filter":"genres = \"Drama\" AND release_date >= 631152000","sort":["release_date:desc"],"limit":20}`,
				`{"q":"world","filter":"genres = \"Science Fiction\"","sort":["release_date:desc"],"limit":20}`,
			},
		},
		{
			Name: "search_facets", Path: "/indexes/movies/search", Workers: workers, DurationSec: dur,
			Bodies: []string{
				`{"q":"love","facets":["genres"],"limit":20}`,
				`{"q":"war","facets":["genres"],"limit":20}`,
				`{"q":"star","facets":["genres"],"limit":20}`,
			},
		},
		{
			Name: "search_highlight", Path: "/indexes/movies/search", Workers: workers, DurationSec: dur,
			Bodies: []string{
				`{"q":"matrix","attributesToHighlight":["title","overview"],"showMatchesPosition":true,"limit":10}`,
				`{"q":"interstellar","attributesToHighlight":["title","overview"],"showMatchesPosition":true,"limit":10}`,
				`{"q":"godfather","attributesToHighlight":["title","overview"],"showMatchesPosition":true,"limit":10}`,
			},
		},
		{
			Name: "multi_search_4q", Path: "/multi-search", Workers: workers, DurationSec: dur,
			Bodies: []string{
				`{"queries":[{"indexUid":"movies","q":"matrix","limit":5},{"indexUid":"movies","q":"inception","limit":5},{"indexUid":"movies","q":"godfather","limit":5},{"indexUid":"movies","q":"interstellar","limit":5}]}`,
			},
		},
	}
}

func main() {
	mode := flag.String("mode", "search", "index | search | single | incremental")
	url := flag.String("url", "http://127.0.0.1:7700", "Meilisearch URL")
	dataset := flag.String("dataset", "../movies.json", "Path to movies.json")
	workers := flag.Int("workers", 16, "Concurrent workers for search")
	dur := flag.Float64("duration", 2.0, "Duration per scenario in seconds")
	scenarioFilter := flag.String("scenario", "", "Run only this scenario name")
	flag.Parse()

	out := Output{Mode: *mode}
	switch *mode {
	case "index":
		res, err := runIndex(*url, *dataset)
		if err != nil {
			fmt.Fprintf(os.Stderr, "index error: %v\n", err)
			os.Exit(1)
		}
		out.Index = res
	case "incremental":
		res, err := runIncremental(*url, *dataset)
		if err != nil {
			fmt.Fprintf(os.Stderr, "incremental error: %v\n", err)
			os.Exit(1)
		}
		out.Incremental = res
	case "search", "single":
		w := *workers
		if *mode == "single" {
			w = 1
		}
		client := makeClient(w + 4)
		scs := defaultScenarios(w, *dur)
		out.TopHits = map[string]string{}
		for _, sc := range scs {
			if *scenarioFilter != "" && sc.Name != *scenarioFilter {
				continue
			}
			r := runScenario(client, *url, sc)
			out.Scenarios = append(out.Scenarios, r)
			out.TopHits[sc.Name] = r.SampleTop
		}
	default:
		fmt.Fprintf(os.Stderr, "unknown mode: %s\n", *mode)
		os.Exit(1)
	}

	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	_ = enc.Encode(out)
}
