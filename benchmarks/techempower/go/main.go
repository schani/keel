package main

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"fmt"
	"html"
	"log"
	"math/rand/v2"
	"net/http"
	"os"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"

	_ "github.com/mattn/go-sqlite3"
	"github.com/valyala/fasthttp"
)

type Message struct {
	Message string `json:"message"`
}

type World struct {
	ID           int `json:"id"`
	RandomNumber int `json:"randomNumber"`
}

type Fortune struct {
	ID      int
	Message string
}

var (
	db           *sql.DB
	stmtWorld    *sql.Stmt
	stmtFortunes *sql.Stmt
	stmtUpdate   *sql.Stmt
	updateMu     sync.Mutex
)

func initDB(path string) {
	dsn := fmt.Sprintf("file:%s?_journal_mode=WAL&_synchronous=NORMAL&_busy_timeout=5000&_cache_size=-16000&_mmap_size=67108864", path)
	var err error
	db, err = sql.Open("sqlite3", dsn)
	if err != nil {
		log.Fatal(err)
	}
	db.SetMaxOpenConns(runtime.NumCPU() * 2)
	db.SetMaxIdleConns(runtime.NumCPU() * 2)

	stmtWorld, err = db.Prepare("SELECT id, randomNumber FROM World WHERE id = ?")
	if err != nil {
		log.Fatal(err)
	}
	stmtFortunes, err = db.Prepare("SELECT id, message FROM Fortune")
	if err != nil {
		log.Fatal(err)
	}
	stmtUpdate, err = db.Prepare("UPDATE World SET randomNumber = ? WHERE id = ?")
	if err != nil {
		log.Fatal(err)
	}
}

func parseCount(raw string) int {
	n, err := strconv.Atoi(raw)
	if err != nil || n < 1 {
		return 1
	}
	if n > 500 {
		return 500
	}
	return n
}

func queryOneWorld() (World, error) {
	id := rand.IntN(10000) + 1
	var w World
	err := stmtWorld.QueryRow(id).Scan(&w.ID, &w.RandomNumber)
	return w, err
}

func queryFortunesHTML() ([]byte, error) {
	rows, err := stmtFortunes.Query()
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	fortunes := make([]Fortune, 0, 16)
	for rows.Next() {
		var f Fortune
		if err := rows.Scan(&f.ID, &f.Message); err != nil {
			return nil, err
		}
		fortunes = append(fortunes, f)
	}
	fortunes = append(fortunes, Fortune{ID: 0, Message: "Additional fortune added at request time."})
	sort.Slice(fortunes, func(i, j int) bool {
		return fortunes[i].Message < fortunes[j].Message
	})

	var buf bytes.Buffer
	buf.Grow(2048)
	buf.WriteString("<!DOCTYPE html><html><head><title>Fortunes</title></head><body><table><tr><th>id</th><th>message</th></tr>")
	for _, f := range fortunes {
		buf.WriteString("<tr><td>")
		buf.WriteString(strconv.Itoa(f.ID))
		buf.WriteString("</td><td>")
		buf.WriteString(html.EscapeString(f.Message))
		buf.WriteString("</td></tr>")
	}
	buf.WriteString("</table></body></html>")
	return buf.Bytes(), nil
}

func runUpdates(count int) ([]World, error) {
	worlds := make([]World, count)
	for i := 0; i < count; i++ {
		w, err := queryOneWorld()
		if err != nil {
			return nil, err
		}
		w.RandomNumber = rand.IntN(10000) + 1
		worlds[i] = w
	}

	updateMu.Lock()
	defer updateMu.Unlock()

	tx, err := db.Begin()
	if err != nil {
		return nil, err
	}
	txStmt := tx.Stmt(stmtUpdate)
	for _, w := range worlds {
		if _, err := txStmt.Exec(w.RandomNumber, w.ID); err != nil {
			_ = tx.Rollback()
			return nil, err
		}
	}
	if err := tx.Commit(); err != nil {
		return nil, err
	}
	return worlds, nil
}

func fasthttpHandler(ctx *fasthttp.RequestCtx) {
	path := string(ctx.Path())
	switch path {
	case "/plaintext":
		ctx.SetContentType("text/plain; charset=utf-8")
		ctx.SetBodyString("Hello, World!")
	case "/json":
		ctx.SetContentType("application/json")
		_ = json.NewEncoder(ctx).Encode(Message{Message: "Hello, World!"})
	case "/db":
		w, err := queryOneWorld()
		if err != nil {
			ctx.SetStatusCode(fasthttp.StatusInternalServerError)
			return
		}
		ctx.SetContentType("application/json")
		_ = json.NewEncoder(ctx).Encode(w)
	case "/queries":
		count := parseCount(string(ctx.QueryArgs().Peek("queries")))
		worlds := make([]World, count)
		for i := 0; i < count; i++ {
			w, err := queryOneWorld()
			if err != nil {
				ctx.SetStatusCode(fasthttp.StatusInternalServerError)
				return
			}
			worlds[i] = w
		}
		ctx.SetContentType("application/json")
		_ = json.NewEncoder(ctx).Encode(worlds)
	case "/fortunes":
		body, err := queryFortunesHTML()
		if err != nil {
			ctx.SetStatusCode(fasthttp.StatusInternalServerError)
			return
		}
		ctx.SetContentType("text/html; charset=UTF-8")
		ctx.SetBody(body)
	case "/updates":
		count := parseCount(string(ctx.QueryArgs().Peek("queries")))
		worlds, err := runUpdates(count)
		if err != nil {
			ctx.SetStatusCode(fasthttp.StatusInternalServerError)
			return
		}
		ctx.SetContentType("application/json")
		_ = json.NewEncoder(ctx).Encode(worlds)
	default:
		ctx.SetStatusCode(fasthttp.StatusNotFound)
	}
}

func netHTTPMux() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/plaintext", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Server", "Go-nethttp")
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		_, _ = w.Write([]byte("Hello, World!"))
	})
	mux.HandleFunc("/json", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Server", "Go-nethttp")
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(Message{Message: "Hello, World!"})
	})
	mux.HandleFunc("/db", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Server", "Go-nethttp")
		row, err := queryOneWorld()
		if err != nil {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(row)
	})
	mux.HandleFunc("/queries", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Server", "Go-nethttp")
		count := parseCount(r.URL.Query().Get("queries"))
		worlds := make([]World, count)
		for i := 0; i < count; i++ {
			row, err := queryOneWorld()
			if err != nil {
				w.WriteHeader(http.StatusInternalServerError)
				return
			}
			worlds[i] = row
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(worlds)
	})
	mux.HandleFunc("/fortunes", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Server", "Go-nethttp")
		body, err := queryFortunesHTML()
		if err != nil {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "text/html; charset=UTF-8")
		_, _ = w.Write(body)
	})
	mux.HandleFunc("/updates", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Server", "Go-nethttp")
		count := parseCount(r.URL.Query().Get("queries"))
		worlds, err := runUpdates(count)
		if err != nil {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(worlds)
	})
	return mux
}

func main() {
	dbPath := os.Getenv("TE_DB")
	if dbPath == "" {
		dbPath = "/tmp/techempower.db"
	}
	initDB(dbPath)
	defer db.Close()

	port := os.Getenv("PORT")
	if port == "" {
		port = "8082"
	}
	engine := strings.ToLower(os.Getenv("ENGINE"))
	addr := "127.0.0.1:" + port

	if engine == "nethttp" {
		fmt.Printf("Go net/http TechEmpower R23 server listening on %s\n", addr)
		log.Fatal(http.ListenAndServe(addr, netHTTPMux()))
	}

	fmt.Printf("Go fasthttp TechEmpower R23 server listening on %s\n", addr)
	srv := &fasthttp.Server{
		Handler: fasthttpHandler,
		Name:    "Go-fasthttp",
	}
	log.Fatal(srv.ListenAndServe(addr))
}
