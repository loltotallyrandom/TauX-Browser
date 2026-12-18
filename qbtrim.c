// libqbtrim.so - LD_PRELOAD helper for Quark's CEF renderer.
// glibc keeps freed memory in the renderer's [heap]; this periodically
// returns it to the OS with malloc_trim(0). Only active in --type=renderer.
// Build: gcc -shared -fPIC -O2 -o libqbtrim.so qbtrim.c -lpthread
#define _GNU_SOURCE
#include <malloc.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define CHECK_SECS 5
#define MIN_RSS_KB (300 * 1024)

static long rss_kb(void) {
    FILE *f = fopen("/proc/self/statm", "r");
    if (!f) return -1;
    long size, res;
    int n = fscanf(f, "%ld %ld", &size, &res);
    fclose(f);
    if (n != 2) return -1;
    return res * (sysconf(_SC_PAGESIZE) / 1024);
}

static void *trim_loop(void *arg) {
    (void)arg;
    long last = 0;
    for (;;) {
        sleep(CHECK_SECS);
        long r = rss_kb();
        if (r > MIN_RSS_KB && (r > last + 50 * 1024 || r > MIN_RSS_KB)) {
            malloc_trim(0);
            last = rss_kb();
        }
    }
    return NULL;
}

__attribute__((constructor)) static void qbtrim_init(void) {
    char buf[8192];
    FILE *f = fopen("/proc/self/cmdline", "r");
    if (!f) return;
    size_t n = fread(buf, 1, sizeof(buf) - 1, f);
    fclose(f);
    for (size_t i = 0; i < n; i++) if (buf[i] == 0) buf[i] = ' ';
    buf[n] = 0;
    if (!strstr(buf, "--type=renderer")) return;
    pthread_t t;
    if (pthread_create(&t, NULL, trim_loop, NULL) == 0) pthread_detach(t);
}
