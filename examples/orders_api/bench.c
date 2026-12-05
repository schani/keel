#define _DARWIN_C_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

typedef struct {
    const char *host;
    int port;
    const char *req;
    size_t req_len;
    int duration_ms;
    int expected_status;
    int keep_alive;
    uint64_t ok_count;
    uint64_t err_count;
    uint64_t *lat_us;
    size_t lat_cap;
    size_t lat_len;
} BenchWorker;

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static int connect_tcp(const char *host, int port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
    struct sockaddr_in sin;
    memset(&sin, 0, sizeof(sin));
    sin.sin_family = AF_INET;
    sin.sin_port = htons((uint16_t)port);
    inet_pton(AF_INET, host, &sin.sin_addr);
    if (connect(fd, (struct sockaddr *)&sin, sizeof(sin)) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int send_all(int fd, const char *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = send(fd, buf + off, len - off, 0);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            return -1;
        }
        off += (size_t)n;
    }
    return 0;
}

static int read_http_response(int fd, char *buf, size_t cap, int *out_status) {
    size_t got = 0;
    char *hdr_end = NULL;
    while (got < cap - 1) {
        ssize_t n = recv(fd, buf + got, cap - 1 - got, 0);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            return -1;
        }
        got += (size_t)n;
        buf[got] = '\0';
        hdr_end = strstr(buf, "\r\n\r\n");
        if (hdr_end) break;
    }
    if (!hdr_end) return -1;

    int status = 0;
    if (got >= 12 && strncmp(buf, "HTTP/1.", 7) == 0) {
        status = atoi(buf + 9);
    }
    *out_status = status;

    size_t cl = 0;
    char *clp = strstr(buf, "Content-Length:");
    if (!clp) clp = strstr(buf, "content-length:");
    if (clp && clp < hdr_end) {
        cl = (size_t)strtoull(clp + 15, NULL, 10);
    }

    size_t header_bytes = (size_t)(hdr_end - buf) + 4;
    size_t need_total = header_bytes + cl;
    while (got < need_total && got < cap - 1) {
        ssize_t n = recv(fd, buf + got, cap - 1 - got, 0);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            return -1;
        }
        got += (size_t)n;
    }
    return got >= need_total ? 0 : -1;
}

static void *worker_fn(void *arg) {
    BenchWorker *w = (BenchWorker *)arg;
#ifdef __APPLE__
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0);
#endif
    char buf[8192];
    int fd = -1;
    uint64_t end_ns = now_ns() + (uint64_t)w->duration_ms * 1000000ULL;

    while (now_ns() < end_ns) {
        if (fd < 0) {
            fd = connect_tcp(w->host, w->port);
            if (fd < 0) {
                w->err_count++;
                continue;
            }
        }
        uint64_t t0 = now_ns();
        int status = 0;
        if (send_all(fd, w->req, w->req_len) != 0 ||
            read_http_response(fd, buf, sizeof(buf), &status) != 0) {
            close(fd);
            fd = -1;
            w->err_count++;
            continue;
        }
        uint64_t dt_us = (now_ns() - t0) / 1000ULL;
        if (status == w->expected_status) {
            w->ok_count++;
            if (w->lat_len < w->lat_cap) {
                w->lat_us[w->lat_len++] = dt_us;
            }
        } else {
            w->err_count++;
        }
        if (!w->keep_alive) {
            close(fd);
            fd = -1;
        }
    }
    if (fd >= 0) close(fd);
    return NULL;
}

static int cmp_u64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a;
    uint64_t y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

int main(int argc, char **argv) {
    if (argc < 6) {
        fprintf(stderr, "Usage: %s <host> <port> <path> <threads> <duration_ms> [expected_status] [keep_alive]\n", argv[0]);
        return 1;
    }
    const char *host = argv[1];
    int port = atoi(argv[2]);
    const char *path = argv[3];
    int nthreads = atoi(argv[4]);
    int duration_ms = atoi(argv[5]);
    int expected_status = argc >= 7 ? atoi(argv[6]) : 200;
    int keep_alive = argc >= 8 ? atoi(argv[7]) : 1;

    char req[1024];
    int req_len = snprintf(
        req, sizeof(req),
        "GET %s HTTP/1.1\r\nHost: %s:%d\r\nConnection: %s\r\n\r\n",
        path, host, port, keep_alive ? "keep-alive" : "close");

    pthread_t *tids = calloc((size_t)nthreads, sizeof(pthread_t));
    BenchWorker *ws = calloc((size_t)nthreads, sizeof(BenchWorker));
    size_t per_thread_cap = 200000;

    uint64_t t_start = now_ns();
    for (int i = 0; i < nthreads; i++) {
        ws[i].host = host;
        ws[i].port = port;
        ws[i].req = req;
        ws[i].req_len = (size_t)req_len;
        ws[i].duration_ms = duration_ms;
        ws[i].expected_status = expected_status;
        ws[i].keep_alive = keep_alive;
        ws[i].lat_cap = per_thread_cap;
        ws[i].lat_us = malloc(per_thread_cap * sizeof(uint64_t));
        pthread_create(&tids[i], NULL, worker_fn, &ws[i]);
    }

    uint64_t total_ok = 0, total_err = 0;
    size_t total_samples = 0;
    for (int i = 0; i < nthreads; i++) {
        pthread_join(tids[i], NULL);
        total_ok += ws[i].ok_count;
        total_err += ws[i].err_count;
        total_samples += ws[i].lat_len;
    }
    double elapsed_s = (double)(now_ns() - t_start) / 1e9;

    uint64_t *all = malloc((total_samples > 0 ? total_samples : 1) * sizeof(uint64_t));
    size_t off = 0;
    for (int i = 0; i < nthreads; i++) {
        memcpy(all + off, ws[i].lat_us, ws[i].lat_len * sizeof(uint64_t));
        off += ws[i].lat_len;
        free(ws[i].lat_us);
    }
    qsort(all, total_samples, sizeof(uint64_t), cmp_u64);

    uint64_t p50 = total_samples ? all[(size_t)(total_samples * 0.50)] : 0;
    uint64_t p99 = total_samples ? all[(size_t)(total_samples * 0.99)] : 0;
    uint64_t p999 = total_samples ? all[(size_t)(total_samples * 0.999)] : 0;
    double rps = (double)total_ok / elapsed_s;

    printf("BENCH %s threads=%d duration=%.2fs ok=%llu err=%llu rps=%.0f p50=%lluus p99=%lluus p999=%lluus\n",
           path, nthreads, elapsed_s,
           (unsigned long long)total_ok, (unsigned long long)total_err,
           rps, (unsigned long long)p50, (unsigned long long)p99, (unsigned long long)p999);

    free(all);
    free(tids);
    free(ws);
    return total_err == 0 ? 0 : 2;
}
