package conformance

import (
	"bytes"
	"crypto/sha256"
	"errors"
	"fmt"
	"net"
	"os"
	"os/exec"
	"strconv"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/nats-io/nats.go"
)

func serverBin(t *testing.T) string {
	t.Helper()
	bin := os.Getenv("NATS_SERVER_BIN")
	if bin == "" {
		bin = "/opt/homebrew/bin/nats-server"
	}
	return bin
}

func freePort(t *testing.T) int {
	t.Helper()
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("freePort: %v", err)
	}
	port := l.Addr().(*net.TCPAddr).Port
	_ = l.Close()
	return port
}

func startServer(t *testing.T, extraArgs ...string) (string, func()) {
	t.Helper()
	port := freePort(t)
	args := append([]string{"-a", "127.0.0.1", "-p", strconv.Itoa(port)}, extraArgs...)
	cmd := exec.Command(serverBin(t), args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Start(); err != nil {
		t.Fatalf("failed to start %s: %v", serverBin(t), err)
	}
	addr := fmt.Sprintf("127.0.0.1:%d", port)
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		c, err := net.DialTimeout("tcp", addr, 100*time.Millisecond)
		if err == nil {
			_ = c.Close()
			return "nats://" + addr, func() {
				_ = cmd.Process.Kill()
				_ = cmd.Wait()
			}
		}
		time.Sleep(15 * time.Millisecond)
	}
	_ = cmd.Process.Kill()
	_ = cmd.Wait()
	t.Fatalf("server %s did not listen on %s; stderr=%s", serverBin(t), addr, stderr.String())
	return "", nil
}

func TestBasicPubSubAndBinaryPayloads(t *testing.T) {
	url, stop := startServer(t)
	defer stop()

	nc, err := nats.Connect(url)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer nc.Close()

	sub, err := nc.SubscribeSync("orders.created")
	if err != nil {
		t.Fatalf("subscribe: %v", err)
	}
	if err := nc.Flush(); err != nil {
		t.Fatalf("flush: %v", err)
	}

	// Empty, small, binary with embedded CRLF/NUL, and large 512 KB payloads
	binPayload := []byte("alpha\r\n\x00beta\r\nPUB fake 1\r\nx\r\n")
	largePayload := bytes.Repeat([]byte("KeelNATS01234567"), 32768) // 512 KB
	payloads := [][]byte{{}, []byte("hello keel nats"), binPayload, largePayload}

	for _, p := range payloads {
		if err := nc.Publish("orders.created", p); err != nil {
			t.Fatalf("publish len=%d: %v", len(p), err)
		}
	}
	if err := nc.Flush(); err != nil {
		t.Fatalf("flush: %v", err)
	}

	for i, want := range payloads {
		msg, err := sub.NextMsg(2 * time.Second)
		if err != nil {
			t.Fatalf("NextMsg[%d]: %v", i, err)
		}
		if msg.Subject != "orders.created" {
			t.Fatalf("subject mismatch: got %q", msg.Subject)
		}
		if !bytes.Equal(msg.Data, want) {
			t.Fatalf("payload[%d] mismatch: got len=%d want len=%d", i, len(msg.Data), len(want))
		}
	}
}

func TestWildcardRouting(t *testing.T) {
	url, stop := startServer(t)
	defer stop()

	nc, err := nats.Connect(url)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer nc.Close()

	sStar, _ := nc.SubscribeSync("metrics.*.cpu")
	sTail, _ := nc.SubscribeSync("metrics.>")
	sAll, _ := nc.SubscribeSync(">")
	_ = nc.Flush()

	// 1. "metrics" (single token): matches ONLY ">" (NOT "metrics.>" and NOT "metrics.*.cpu")
	_ = nc.Publish("metrics", []byte("one"))
	// 2. "metrics.us.cpu": matches ALL THREE
	_ = nc.Publish("metrics.us.cpu", []byte("two"))
	// 3. "metrics.us.east.cpu": matches "metrics.>" and ">" (NOT "metrics.*.cpu")
	_ = nc.Publish("metrics.us.east.cpu", []byte("three"))
	_ = nc.Flush()

	expectSubjects := func(name string, s *nats.Subscription, want []string) {
		t.Helper()
		for i, ws := range want {
			m, err := s.NextMsg(1 * time.Second)
			if err != nil {
				t.Fatalf("%s[%d]: %v", name, i, err)
			}
			if m.Subject != ws {
				t.Fatalf("%s[%d]: got %q want %q", name, i, m.Subject, ws)
			}
		}
		if m, err := s.NextMsg(80 * time.Millisecond); err == nil {
			t.Fatalf("%s: unexpected extra msg on %q", name, m.Subject)
		}
	}

	expectSubjects("metrics.*.cpu", sStar, []string{"metrics.us.cpu"})
	expectSubjects("metrics.>", sTail, []string{"metrics.us.cpu", "metrics.us.east.cpu"})
	expectSubjects(">", sAll, []string{"metrics", "metrics.us.cpu", "metrics.us.east.cpu"})
}

func TestQueueGroups(t *testing.T) {
	url, stop := startServer(t)
	defer stop()

	nc, err := nats.Connect(url)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer nc.Close()

	const workers = 4
	const total = 400
	var counts [workers]atomic.Int64
	var observerCount atomic.Int64
	var wg sync.WaitGroup
	wg.Add(total * 2) // 1 queue delivery + 1 non-queue observer delivery per msg

	for i := 0; i < workers; i++ {
		idx := i
		if _, err := nc.QueueSubscribe("jobs.run", "workers", func(m *nats.Msg) {
			counts[idx].Add(1)
			wg.Done()
		}); err != nil {
			t.Fatalf("QueueSubscribe: %v", err)
		}
	}
	if _, err := nc.Subscribe("jobs.run", func(m *nats.Msg) {
		observerCount.Add(1)
		wg.Done()
	}); err != nil {
		t.Fatalf("Subscribe observer: %v", err)
	}
	_ = nc.Flush()

	for i := 0; i < total; i++ {
		_ = nc.Publish("jobs.run", []byte("job"))
	}
	_ = nc.Flush()

	done := make(chan struct{})
	go func() {
		wg.Wait()
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatalf("timeout waiting for queue deliveries")
	}

	var sum int64
	for i := 0; i < workers; i++ {
		c := counts[i].Load()
		if c == 0 {
			t.Fatalf("worker %d received 0 messages", i)
		}
		sum += c
	}
	if sum != total {
		t.Fatalf("queue group total got %d want %d", sum, total)
	}
	if observerCount.Load() != total {
		t.Fatalf("observer total got %d want %d", observerCount.Load(), total)
	}
}

func TestRequestReplyAndNoResponders(t *testing.T) {
	url, stop := startServer(t)
	defer stop()

	nc, err := nats.Connect(url)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer nc.Close()

	// No responders must fail fast with ErrNoResponders (not wait for timeout!)
	start := time.Now()
	_, err = nc.Request("svc.nobody", []byte("ping"), 2*time.Second)
	elapsed := time.Since(start)
	if !errors.Is(err, nats.ErrNoResponders) {
		t.Fatalf("expected ErrNoResponders, got %v", err)
	}
	if elapsed > 500*time.Millisecond {
		t.Fatalf("NoResponders took too long: %v", elapsed)
	}

	// Register responder
	sub, err := nc.Subscribe("svc.echo", func(m *nats.Msg) {
		_ = m.Respond(append([]byte("echo:"), m.Data...))
	})
	if err != nil {
		t.Fatalf("subscribe: %v", err)
	}
	_ = nc.Flush()

	// Parallel requests
	var wg sync.WaitGroup
	errs := make(chan error, 50)
	for i := 0; i < 50; i++ {
		wg.Add(1)
		id := i
		go func() {
			defer wg.Done()
			req := fmt.Sprintf("req-%d", id)
			resp, err := nc.Request("svc.echo", []byte(req), 2*time.Second)
			if err != nil {
				errs <- err
				return
			}
			want := "echo:" + req
			if string(resp.Data) != want {
				errs <- fmt.Errorf("got %q want %q", string(resp.Data), want)
			}
		}()
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatalf("parallel request error: %v", err)
	}

	_ = sub.Unsubscribe()
	_ = nc.Flush()
	if _, err := nc.Request("svc.echo", []byte("after"), 1*time.Second); !errors.Is(err, nats.ErrNoResponders) {
		t.Fatalf("expected ErrNoResponders after unsub, got %v", err)
	}
}

func TestNoEcho(t *testing.T) {
	url, stop := startServer(t)
	defer stop()

	nc1, err := nats.Connect(url, nats.NoEcho())
	if err != nil {
		t.Fatalf("connect nc1: %v", err)
	}
	defer nc1.Close()

	nc2, err := nats.Connect(url)
	if err != nil {
		t.Fatalf("connect nc2: %v", err)
	}
	defer nc2.Close()

	s1, _ := nc1.SubscribeSync("chat.room")
	s2, _ := nc2.SubscribeSync("chat.room")
	_ = nc1.Flush()
	_ = nc2.Flush()

	_ = nc1.Publish("chat.room", []byte("from-1"))
	_ = nc1.Flush()

	m2, err := s2.NextMsg(1 * time.Second)
	if err != nil || string(m2.Data) != "from-1" {
		t.Fatalf("nc2 expected from-1, got msg=%v err=%v", m2, err)
	}
	if m1, err := s1.NextMsg(100 * time.Millisecond); err == nil {
		t.Fatalf("nc1 with NoEcho unexpectedly received own message: %q", string(m1.Data))
	}
}

func TestAutoUnsubscribe(t *testing.T) {
	url, stop := startServer(t)
	defer stop()

	nc, err := nats.Connect(url)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer nc.Close()

	sub, err := nc.SubscribeSync("limited")
	if err != nil {
		t.Fatalf("subscribe: %v", err)
	}
	if err := sub.AutoUnsubscribe(5); err != nil {
		t.Fatalf("AutoUnsubscribe: %v", err)
	}
	_ = nc.Flush()

	for i := 0; i < 12; i++ {
		_ = nc.Publish("limited", []byte(strconv.Itoa(i)))
	}
	_ = nc.Flush()

	for i := 0; i < 5; i++ {
		m, err := sub.NextMsg(1 * time.Second)
		if err != nil {
			t.Fatalf("NextMsg[%d]: %v", i, err)
		}
		if string(m.Data) != strconv.Itoa(i) {
			t.Fatalf("got %q want %d", string(m.Data), i)
		}
	}
	if m, err := sub.NextMsg(100 * time.Millisecond); err == nil {
		t.Fatalf("expected auto-unsub after 5, got extra %q", string(m.Data))
	}

	// Responder with AutoUnsubscribe(1): 1st request succeeds, 2nd returns ErrNoResponders
	rsub, _ := nc.Subscribe("once.svc", func(m *nats.Msg) {
		_ = m.Respond([]byte("only-once"))
	})
	_ = rsub.AutoUnsubscribe(1)
	_ = nc.Flush()

	resp, err := nc.Request("once.svc", []byte("1"), 1*time.Second)
	if err != nil || string(resp.Data) != "only-once" {
		t.Fatalf("1st request failed: resp=%v err=%v", resp, err)
	}
	time.Sleep(30 * time.Millisecond)
	if _, err := nc.Request("once.svc", []byte("2"), 1*time.Second); !errors.Is(err, nats.ErrNoResponders) {
		t.Fatalf("2nd request after AutoUnsubscribe(1) expected ErrNoResponders, got %v", err)
	}
}

func TestHeaders(t *testing.T) {
	url, stop := startServer(t)
	defer stop()

	nc, err := nats.Connect(url)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer nc.Close()

	sub, err := nc.SubscribeSync("hdr.test")
	if err != nil {
		t.Fatalf("subscribe: %v", err)
	}
	_ = nc.Flush()

	msg := nats.NewMsg("hdr.test")
	msg.Header.Add("X-Trace-Id", "abc-123")
	msg.Header.Add("X-Role", "admin")
	msg.Header.Add("X-Role", "auditor")
	msg.Data = []byte("payload-with-headers")

	if err := nc.PublishMsg(msg); err != nil {
		t.Fatalf("PublishMsg: %v", err)
	}
	_ = nc.Flush()

	got, err := sub.NextMsg(1 * time.Second)
	if err != nil {
		t.Fatalf("NextMsg: %v", err)
	}
	if got.Header.Get("X-Trace-Id") != "abc-123" {
		t.Fatalf("header X-Trace-Id got %q", got.Header.Get("X-Trace-Id"))
	}
	roles := got.Header.Values("X-Role")
	if len(roles) != 2 || roles[0] != "admin" || roles[1] != "auditor" {
		t.Fatalf("header X-Role got %v", roles)
	}
	if string(got.Data) != "payload-with-headers" {
		t.Fatalf("data got %q", string(got.Data))
	}

	// RequestMsg with headers
	_, _ = nc.Subscribe("hdr.svc", func(m *nats.Msg) {
		r := nats.NewMsg(m.Reply)
		r.Header.Set("X-Resp", m.Header.Get("X-Req"))
		r.Data = []byte("ok")
		_ = nc.PublishMsg(r)
	})
	_ = nc.Flush()

	req := nats.NewMsg("hdr.svc")
	req.Header.Set("X-Req", "keel-2026")
	req.Data = []byte("ask")
	resp, err := nc.RequestMsg(req, 2*time.Second)
	if err != nil {
		t.Fatalf("RequestMsg: %v", err)
	}
	if resp.Header.Get("X-Resp") != "keel-2026" || string(resp.Data) != "ok" {
		t.Fatalf("unexpected hdr response: hdr=%v data=%q", resp.Header, string(resp.Data))
	}
}

func TestMaxPayload(t *testing.T) {
	url, stop := startServer(t)
	defer stop()

	nc, err := nats.Connect(url)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer nc.Close()

	if nc.MaxPayload() != 1048576 {
		t.Fatalf("MaxPayload got %d want 1048576", nc.MaxPayload())
	}
	if err := nc.Publish("big", make([]byte, 1048577)); !errors.Is(err, nats.ErrMaxPayload) {
		t.Fatalf("expected ErrMaxPayload, got %v", err)
	}

	// Also verify server-side wire enforcement via raw TCP
	raw, err := net.DialTimeout("tcp", url[len("nats://"):], time.Second)
	if err != nil {
		t.Fatalf("raw dial: %v", err)
	}
	defer raw.Close()
	_ = raw.SetDeadline(time.Now().Add(2 * time.Second))
	buf := make([]byte, 4096)
	_, _ = raw.Read(buf) // INFO
	_, _ = raw.Write([]byte("CONNECT {\"verbose\":false}\r\nPUB big 2000000\r\n"))
	n, _ := raw.Read(buf)
	if !bytes.Contains(buf[:n], []byte("-ERR 'Maximum Payload Violation'")) {
		t.Fatalf("expected -ERR 'Maximum Payload Violation', got %q", string(buf[:n]))
	}
}

func TestTokenAuth(t *testing.T) {
	url, stop := startServer(t, "--auth", "keel-secret-token-99")
	defer stop()

	if nc, err := nats.Connect(url); err == nil {
		nc.Close()
		t.Fatalf("expected connection without token to fail")
	}
	if nc, err := nats.Connect(url, nats.Token("wrong-token")); err == nil {
		nc.Close()
		t.Fatalf("expected connection with wrong token to fail")
	}

	nc, err := nats.Connect(url, nats.Token("keel-secret-token-99"))
	if err != nil {
		t.Fatalf("valid token connect failed: %v", err)
	}
	defer nc.Close()
	if err := nc.Flush(); err != nil {
		t.Fatalf("flush: %v", err)
	}
}

func TestUserPassAuth(t *testing.T) {
	url, stop := startServer(t, "--user", "alice", "--pass", "s3cr3t!")
	defer stop()

	if nc, err := nats.Connect(url, nats.UserInfo("alice", "bad")); err == nil {
		nc.Close()
		t.Fatalf("expected wrong password to fail")
	}
	nc, err := nats.Connect(url, nats.UserInfo("alice", "s3cr3t!"))
	if err != nil {
		t.Fatalf("valid user/pass connect failed: %v", err)
	}
	defer nc.Close()
	if err := nc.Flush(); err != nil {
		t.Fatalf("flush: %v", err)
	}
}

func TestHighConcurrencyFanOutIntegrity(t *testing.T) {
	url, stop := startServer(t)
	defer stop()

	const numPubs = 4
	const numSubs = 4
	const msgsPerPub = 10000
	const totalPerSub = numPubs * msgsPerPub

	payload := bytes.Repeat([]byte("A1B2C3D4"), 16) // 128 B
	wantHash := sha256.Sum256(payload)

	var subWg sync.WaitGroup
	subWg.Add(numSubs)
	subConns := make([]*nats.Conn, numSubs)
	var corrupt atomic.Int64

	for i := 0; i < numSubs; i++ {
		nc, err := nats.Connect(url)
		if err != nil {
			t.Fatalf("sub connect: %v", err)
		}
		subConns[i] = nc
		defer nc.Close()

		var got atomic.Int64
		if _, err := nc.Subscribe("fanout.stress", func(m *nats.Msg) {
			if sha256.Sum256(m.Data) != wantHash {
				corrupt.Add(1)
			}
			if got.Add(1) == totalPerSub {
				subWg.Done()
			}
		}); err != nil {
			t.Fatalf("sub: %v", err)
		}
		_ = nc.Flush()
	}

	var pubWg sync.WaitGroup
	pubWg.Add(numPubs)
	for i := 0; i < numPubs; i++ {
		go func() {
			defer pubWg.Done()
			nc, err := nats.Connect(url)
			if err != nil {
				t.Errorf("pub connect: %v", err)
				return
			}
			defer nc.Close()
			for j := 0; j < msgsPerPub; j++ {
				if err := nc.Publish("fanout.stress", payload); err != nil {
					t.Errorf("publish: %v", err)
					return
				}
			}
			_ = nc.Flush()
		}()
	}

	pubWg.Wait()
	done := make(chan struct{})
	go func() {
		subWg.Wait()
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(10 * time.Second):
		t.Fatalf("timeout waiting for %d fan-out messages", totalPerSub*numSubs)
	}
	if corrupt.Load() > 0 {
		t.Fatalf("detected %d corrupted payloads", corrupt.Load())
	}
}
