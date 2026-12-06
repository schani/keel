package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"sort"
	"sync"
	"sync/atomic"
	"time"

	"github.com/nats-io/nats.go"
)

type BenchResult struct {
	Scenario    string  `json:"scenario"`
	Pubs        int     `json:"pubs"`
	Subs        int     `json:"subs"`
	Queue       string  `json:"queue,omitempty"`
	PayloadSize int     `json:"payload_size"`
	PubMsgs     int64   `json:"pub_msgs"`
	DelMsgs     int64   `json:"del_msgs"`
	ElapsedSec  float64 `json:"elapsed_sec"`
	PubRate     float64 `json:"pub_msg_sec"`
	DelRate     float64 `json:"del_msg_sec"`
	TotalRate   float64 `json:"total_msg_sec"`
	ThroughputMB float64 `json:"mb_sec"`
	P50Us       float64 `json:"p50_us,omitempty"`
	P99Us       float64 `json:"p99_us,omitempty"`
}

func runPubSub(url, scenario, subSubject string, pubSubjects []string, queue string, pubs, subs, size, msgs int) BenchResult {
	payload := make([]byte, size)
	for i := range payload {
		payload[i] = byte('a' + (i % 26))
	}

	var expectedTotal int64
	if queue != "" {
		expectedTotal = int64(msgs)
	} else {
		expectedTotal = int64(msgs) * int64(subs)
	}

	var received atomic.Int64
	perSub := make([]atomic.Int64, subs)
	var finishedSubs atomic.Int64
	done := make(chan struct{})
	var closeOnce sync.Once

	subConns := make([]*nats.Conn, subs)
	for i := 0; i < subs; i++ {
		idx := i
		nc, err := nats.Connect(url)
		if err != nil {
			panic(err)
		}
		subConns[i] = nc
		cb := func(m *nats.Msg) {
			if queue != "" {
				if received.Add(1) >= expectedTotal {
					closeOnce.Do(func() { close(done) })
				}
			} else {
				c := perSub[idx].Add(1)
				received.Add(1)
				if c == int64(msgs) {
					if finishedSubs.Add(1) == int64(subs) {
						closeOnce.Do(func() { close(done) })
					}
				}
			}
		}
		if queue != "" {
			if _, err := nc.QueueSubscribe(subSubject, queue, cb); err != nil {
				panic(err)
			}
		} else {
			if _, err := nc.Subscribe(subSubject, cb); err != nil {
				panic(err)
			}
		}
		if err := nc.Flush(); err != nil {
			panic(err)
		}
	}
	defer func() {
		for _, nc := range subConns {
			nc.Close()
		}
	}()

	pubConns := make([]*nats.Conn, pubs)
	for i := 0; i < pubs; i++ {
		nc, err := nats.Connect(url)
		if err != nil {
			panic(err)
		}
		pubConns[i] = nc
	}
	defer func() {
		for _, nc := range pubConns {
			nc.Close()
		}
	}()

	perPub := msgs / pubs
	rem := msgs % pubs

	start := time.Now()
	var wg sync.WaitGroup
	wg.Add(pubs)
	for i := 0; i < pubs; i++ {
		count := perPub
		if i < rem {
			count++
		}
		nc := pubConns[i]
		go func(c *nats.Conn, n int) {
			defer wg.Done()
			nSubj := len(pubSubjects)
			for j := 0; j < n; j++ {
				if err := c.Publish(pubSubjects[j%nSubj], payload); err != nil {
					panic(err)
				}
			}
			if err := c.Flush(); err != nil {
				panic(err)
			}
		}(nc, count)
	}
	wg.Wait()
	select {
	case <-done:
	case <-time.After(30 * time.Second):
		panic(fmt.Sprintf("%s timed out: received %d / %d", scenario, received.Load(), expectedTotal))
	}
	elapsed := time.Since(start).Seconds()

	if queue == "" {
		for i := 0; i < subs; i++ {
			got := perSub[i].Load()
			if got != int64(msgs) {
				panic(fmt.Sprintf("%s sub[%d] received %d != expected %d", scenario, i, got, msgs))
			}
		}
	}

	pubMsgs := int64(msgs)
	delMsgs := received.Load()
	totalMsgs := pubMsgs + delMsgs
	totalBytes := float64(delMsgs) * float64(size)
	return BenchResult{
		Scenario:     scenario,
		Pubs:         pubs,
		Subs:         subs,
		Queue:        queue,
		PayloadSize:  size,
		PubMsgs:      pubMsgs,
		DelMsgs:      delMsgs,
		ElapsedSec:   elapsed,
		PubRate:      float64(pubMsgs) / elapsed,
		DelRate:      float64(delMsgs) / elapsed,
		TotalRate:    float64(totalMsgs) / elapsed,
		ThroughputMB: totalBytes / (1024.0 * 1024.0) / elapsed,
	}
}

// Measure end-to-end delivery latency (p50/p99) across fanout subscribers under active publish load.
func runFanoutLatency(url, scenario, subject string, subs, size, msgs int) BenchResult {
	if size < 8 {
		size = 8
	}
	perSub := make([]atomic.Int64, subs)
	latSlices := make([][]int64, subs)
	for i := 0; i < subs; i++ {
		latSlices[i] = make([]int64, msgs)
	}
	var finishedSubs atomic.Int64
	done := make(chan struct{})
	var closeOnce sync.Once

	subConns := make([]*nats.Conn, subs)
	for i := 0; i < subs; i++ {
		idx := i
		nc, err := nats.Connect(url)
		if err != nil {
			panic(err)
		}
		subConns[i] = nc
		if _, err := nc.Subscribe(subject, func(m *nats.Msg) {
			now := time.Now().UnixNano()
			var sent int64
			for b := 0; b < 8; b++ {
				sent = (sent << 8) | int64(m.Data[b])
			}
			c := perSub[idx].Add(1)
			if c <= int64(msgs) {
				latSlices[idx][c-1] = now - sent
			}
			if c == int64(msgs) {
				if finishedSubs.Add(1) == int64(subs) {
					closeOnce.Do(func() { close(done) })
				}
			}
		}); err != nil {
			panic(err)
		}
		if err := nc.Flush(); err != nil {
			panic(err)
		}
	}
	defer func() {
		for _, nc := range subConns {
			nc.Close()
		}
	}()

	pub, err := nats.Connect(url)
	if err != nil {
		panic(err)
	}
	defer pub.Close()

	buf := make([]byte, size)
	start := time.Now()
	for i := 0; i < msgs; i++ {
		now := time.Now().UnixNano()
		for b := 7; b >= 0; b-- {
			buf[b] = byte(now & 0xff)
			now >>= 8
		}
		if err := pub.Publish(subject, buf); err != nil {
			panic(err)
		}
		if (i+1)%64 == 0 {
			if err := pub.Flush(); err != nil {
				panic(err)
			}
		}
	}
	if err := pub.Flush(); err != nil {
		panic(err)
	}
	select {
	case <-done:
	case <-time.After(30 * time.Second):
		panic(fmt.Sprintf("%s timed out", scenario))
	}
	elapsed := time.Since(start).Seconds()

	all := make([]int64, 0, msgs*subs)
	for _, s := range latSlices {
		all = append(all, s...)
	}
	sort.Slice(all, func(i, j int) bool { return all[i] < all[j] })
	p50 := float64(all[len(all)*50/100]) / 1000.0
	p99 := float64(all[len(all)*99/100]) / 1000.0

	delMsgs := int64(msgs) * int64(subs)
	return BenchResult{
		Scenario:     scenario,
		Pubs:         1,
		Subs:         subs,
		PayloadSize:  size,
		PubMsgs:      int64(msgs),
		DelMsgs:      delMsgs,
		ElapsedSec:   elapsed,
		PubRate:      float64(msgs) / elapsed,
		DelRate:      float64(delMsgs) / elapsed,
		TotalRate:    float64(int64(msgs)+delMsgs) / elapsed,
		ThroughputMB: float64(delMsgs*int64(size)) / (1024.0 * 1024.0) / elapsed,
		P50Us:        p50,
		P99Us:        p99,
	}
}

// Connection + wildcard trie churn to exercise trie pruning and OutBuf cleanup under steady-state RSS.
func runWildcardChurn(url, scenario string, iterations int) BenchResult {
	pub, err := nats.Connect(url)
	if err != nil {
		panic(err)
	}
	defer pub.Close()

	payload := []byte("churn-payload-128b-padding-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
	start := time.Now()
	for i := 0; i < iterations; i++ {
		nc, err := nats.Connect(url)
		if err != nil {
			panic(err)
		}
		wild := fmt.Sprintf("churn.p%d.*", i)
		lit := fmt.Sprintf("churn.p%d.item", i)
		ch := make(chan struct{}, 1)
		sub, err := nc.Subscribe(wild, func(m *nats.Msg) {
			select {
			case ch <- struct{}{}:
			default:
			}
		})
		if err != nil {
			panic(err)
		}
		if err := nc.Flush(); err != nil {
			panic(err)
		}
		if err := pub.Publish(lit, payload); err != nil {
			panic(err)
		}
		if err := pub.Flush(); err != nil {
			panic(err)
		}
		select {
		case <-ch:
		case <-time.After(5 * time.Second):
			panic(fmt.Sprintf("%s timed out at iter %d", scenario, i))
		}
		_ = sub.Unsubscribe()
		nc.Close()
	}
	elapsed := time.Since(start).Seconds()
	return BenchResult{
		Scenario:     scenario,
		Pubs:         1,
		Subs:         1,
		PayloadSize:  len(payload),
		PubMsgs:      int64(iterations),
		DelMsgs:      int64(iterations),
		ElapsedSec:   elapsed,
		PubRate:      float64(iterations) / elapsed,
		DelRate:      float64(iterations) / elapsed,
		TotalRate:    float64(iterations*2) / elapsed,
		ThroughputMB: float64(iterations*len(payload)) / (1024.0 * 1024.0) / elapsed,
	}
}

func runReqReply(url, scenario, subject string, workers, size, totalReqs int) BenchResult {
	payload := make([]byte, size)
	for i := range payload {
		payload[i] = byte('x')
	}

	// Responder connections (queue group)
	respConns := make([]*nats.Conn, workers)
	for i := 0; i < workers; i++ {
		nc, err := nats.Connect(url)
		if err != nil {
			panic(err)
		}
		respConns[i] = nc
		if _, err := nc.QueueSubscribe(subject, "rpc", func(m *nats.Msg) {
			_ = m.Respond(m.Data)
		}); err != nil {
			panic(err)
		}
		_ = nc.Flush()
	}
	defer func() {
		for _, nc := range respConns {
			nc.Close()
		}
	}()

	reqConns := make([]*nats.Conn, workers)
	for i := 0; i < workers; i++ {
		nc, err := nats.Connect(url)
		if err != nil {
			panic(err)
		}
		reqConns[i] = nc
	}
	defer func() {
		for _, nc := range reqConns {
			nc.Close()
		}
	}()

	perWorker := totalReqs / workers
	latSlices := make([][]int64, workers)

	start := time.Now()
	var wg sync.WaitGroup
	wg.Add(workers)
	for i := 0; i < workers; i++ {
		idx := i
		nc := reqConns[i]
		latSlices[idx] = make([]int64, perWorker)
		go func() {
			defer wg.Done()
			lats := latSlices[idx]
			for j := 0; j < perWorker; j++ {
				t0 := time.Now()
				if _, err := nc.Request(subject, payload, 5*time.Second); err != nil {
					panic(err)
				}
				lats[j] = time.Since(t0).Nanoseconds()
			}
		}()
	}
	wg.Wait()
	elapsed := time.Since(start).Seconds()

	all := make([]int64, 0, perWorker*workers)
	for _, s := range latSlices {
		all = append(all, s...)
	}
	sort.Slice(all, func(i, j int) bool { return all[i] < all[j] })
	p50 := float64(all[len(all)*50/100]) / 1000.0
	p99 := float64(all[len(all)*99/100]) / 1000.0

	actual := int64(perWorker * workers)
	return BenchResult{
		Scenario:     scenario,
		Pubs:         workers,
		Subs:         workers,
		Queue:        "rpc",
		PayloadSize:  size,
		PubMsgs:      actual,
		DelMsgs:      actual,
		ElapsedSec:   elapsed,
		PubRate:      float64(actual) / elapsed,
		DelRate:      float64(actual) / elapsed,
		TotalRate:    float64(actual*2) / elapsed,
		ThroughputMB: float64(actual*2*int64(size)) / (1024.0 * 1024.0) / elapsed,
		P50Us:        p50,
		P99Us:        p99,
	}
}

func main() {
	url := flag.String("url", "nats://127.0.0.1:4222", "NATS server URL")
	flag.Parse()

	// Warmup
	_ = runPubSub(*url, "warmup", "bench.warm", []string{"bench.warm"}, "", 1, 1, 128, 50000)

	results := []BenchResult{
		runPubSub(*url, "pubsub_1p_1s_128b", "bench.p1s1", []string{"bench.p1s1"}, "", 1, 1, 128, 500000),
		runPubSub(*url, "pubsub_1p_1s_1kb", "bench.p1s1k", []string{"bench.p1s1k"}, "", 1, 1, 1024, 250000),
		runPubSub(*url, "pubsub_1p_1s_4kb", "bench.p1s1_4k", []string{"bench.p1s1_4k"}, "", 1, 1, 4096, 100000),
		runPubSub(*url, "fanout_1p_4s_128b", "bench.fanout4", []string{"bench.fanout4"}, "", 1, 4, 128, 250000),
		runPubSub(*url, "fanout_1p_8s_128b", "bench.fanout8", []string{"bench.fanout8"}, "", 1, 8, 128, 200000),
		runPubSub(*url, "fanout_1p_16s_128b", "bench.fanout16", []string{"bench.fanout16"}, "", 1, 16, 128, 100000),
		runPubSub(*url, "fanout_1p_64s_128b", "bench.fanout64", []string{"bench.fanout64"}, "", 1, 64, 128, 25000),
		runPubSub(*url, "wildcard_1p_4s_128b", "bench.wild.*", []string{"bench.wild.a", "bench.wild.b", "bench.wild.c", "bench.wild.d"}, "", 1, 4, 128, 200000),
		runPubSub(*url, "queue_2p_4s_128b", "bench.queue", []string{"bench.queue"}, "workers", 2, 4, 128, 400000),
		runPubSub(*url, "multi_4p_4s_128b", "bench.multi", []string{"bench.multi"}, "", 4, 4, 128, 300000),
		runFanoutLatency(*url, "fanout_lat_1p_8s", "bench.fanlat", 8, 128, 20000),
		runReqReply(*url, "reqreply_8w_128b", "bench.rpc", 8, 128, 40000),
		runWildcardChurn(*url, "churn_wild_300", 300),
	}

	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	if err := enc.Encode(results); err != nil {
		panic(err)
	}
}
