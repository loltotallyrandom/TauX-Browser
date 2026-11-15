// qbtrim.c - makes every process that loads it hand freed memory back to the OS
// every 15 seconds by calling malloc_trim(0).
//
// Build:  gcc -shared -fPIC -O2 -o libqbtrim.so qbtrim.c -lpthread
// Use:    LD_PRELOAD=$PWD/libqbtrim.so ./quark

#include <malloc.h>
#include <pthread.h>
#include <unistd.h>

#define TRIM_INTERVAL_SECONDS 15

static void *trim_loop(void *arg) {
    (void)arg;
    for (;;) {
        sleep(TRIM_INTERVAL_SECONDS);
        malloc_trim(0);
    }
    return 0;
}

__attribute__((constructor)) static void qbtrim_init(void) {
    pthread_t t;
    if (pthread_create(&t, 0, trim_loop, 0) == 0) {
        pthread_detach(t);
    }
}
