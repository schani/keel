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
	Name      string  `json:"name"`
	Workers   int     `json:"workers"`
	Requests  int64   `json:"requests"`
	Errors    int64   `json:"errors"`
	QPS       float64 `json:"qps"`
	P50Ms     float64 `json:"p50_ms"`
	P95Ms     float64 `json:"p95_ms"`
	P99Ms     float64 `json:"p99_ms"`
	AvgHits   float64 `json:"avg_hits"`
	SampleTop string  `json:"sample_top"`
}

type IndexResult struct {
	Docs          int     `json:"docs"`
	SettingsMs    float64 `json:"settings_ms"`
	UploadIndexMs float64 `json:"upload_index_ms"`
	TotalMs       float64 `json:"total_ms"`
	DocsPerSec    float64 `json:"docs_per_sec"`
}

type Output struct {
	Mode       string           `json:"mode"`
	Index      *IndexResult     `json:"index,omitempty"`
	Scenarios  []ScenarioResult `json:"scenarios,omitempty"`
	TopHits    map[string]string `json:"top_hits,omitempty"`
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

	return &IndexResult{
		Docs:          len(docs),
		SettingsMs:    settingsMs,
		UploadIndexMs: uploadMs,
		TotalMs:       totalMs,
		DocsPerSec:    float64(len(docs)) / (totalMs / 1000.0),
	}, nil
}

func extractTopHit(body []byte) (int, string) {
	var single struct {
		Hits []struct {
			Title string `json:"title"`
		} `json:"hits"`
		Results []struct {
			Hits []struct {
				Title string `json:"title"`
			} `json:"hits"`
		} `json:"results"`
	}
	if err := json.Unmarshal(body, &single); err != nil {
		return 0, ""
	}
	if len(single.Results) > 0 {
		total := 0
		top := ""
		for _, r := range single.Results {
			total += len(r.Hits)
			if top == "" && len(r.Hits) > 0 {
				top = r.Hits[0].Title
			}
		}
		return total, top
	}
	if len(single.Hits) > 0 {
		return len(single.Hits), single.Hits[0].Title
	}
	return 0, ""
}

func runScenario(client *http.Client, baseURL string, sc BenchScenario) ScenarioResult {
	url := baseURL + sc.Path
	// Warmup (200ms)
	warmEnd := time.Now().Add(200 * time.Millisecond)
	sampleTop := ""
	for i := 0; time.Now().Before(warmEnd) || i < len(sc.Bodies); i++ {
		code, resp, err := doJSON(client, "POST", url, []byte(sc.Bodies[i%len(sc.Bodies)]))
		if err == nil && code == 200 && i == 0 {
			_, sampleTop = extractTopHit(resp)
		}
	}

	var totalReqs int64
	var totalErrs int64
	var totalHits int64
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
			var localReqs, localErrs, localHits int64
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
						nh, _ := extractTopHit(resp)
						localHits += int64(nh)
					}
				}
			}
			atomic.AddInt64(&totalReqs, localReqs)
			atomic.AddInt64(&totalErrs, localErrs)
			atomic.AddInt64(&totalHits, localHits)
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
	sampledCount := (totalReqs + 63) / 64
	avgHits := 0.0
	if sampledCount > 0 {
		avgHits = float64(totalHits) / float64(sampledCount)
	}
	return ScenarioResult{
		Name:      sc.Name,
		Workers:   sc.Workers,
		Requests:  totalReqs,
		Errors:    totalErrs,
		QPS:       float64(totalReqs) / elapsed,
		P50Ms:     pct(0.50),
		P95Ms:     pct(0.95),
		P99Ms:     pct(0.99),
		AvgHits:   avgHits,
		SampleTop: sampleTop,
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
	mode := flag.String("mode", "search", "index | search | single")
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
