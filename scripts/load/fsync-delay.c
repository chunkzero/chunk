// Delays the SQLite WAL syncs of a process, to rehearse slow or stalling storage on tmpfs. Load tests only: build it
// with `cc -shared -fPIC -O2 -o fsync-delay.so scripts/load/fsync-delay.c -ldl` and preload it into `chunk dev`:
//
//   LD_PRELOAD=$PWD/fsync-delay.so CHUNK_FSYNC_DELAY_US=90000 chunk dev examples/local --state /dev/shm/state ...
//
// CHUNK_FSYNC_DELAY_US delays every fsync or fdatasync of a file whose path ends in `-wal`. Once the file named by
// CHUNK_FSYNC_STALL_FILE exists, the next such sync also waits CHUNK_FSYNC_STALL_US, once.

#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static long delay_us, stall_us;
static const char *stall_file;
static int stalled;
static int (*real_fsync)(int);
static int (*real_fdatasync)(int);

__attribute__((constructor)) static void init(void) {
    real_fsync = dlsym(RTLD_NEXT, "fsync");
    real_fdatasync = dlsym(RTLD_NEXT, "fdatasync");
    const char *value = getenv("CHUNK_FSYNC_DELAY_US");
    delay_us = value ? atol(value) : 0;
    value = getenv("CHUNK_FSYNC_STALL_US");
    stall_us = value ? atol(value) : 0;
    stall_file = getenv("CHUNK_FSYNC_STALL_FILE");
}

static int is_wal(int fd) {
    char link[64], path[4096];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t length = readlink(link, path, sizeof path - 1);
    return length >= 4 && !memcmp(path + length - 4, "-wal", 4);
}

static void delay(int fd) {
    if ((!delay_us && !stall_us) || !is_wal(fd)) return;
    long wait = delay_us;
    if (stall_us && stall_file && !__atomic_load_n(&stalled, __ATOMIC_ACQUIRE) && access(stall_file, F_OK) == 0
        && !__atomic_exchange_n(&stalled, 1, __ATOMIC_ACQ_REL))
        wait += stall_us;
    struct timespec pause = {wait / 1000000, wait % 1000000 * 1000};
    while (wait > 0 && nanosleep(&pause, &pause) != 0) {}
}

int fsync(int fd) {
    delay(fd);
    return real_fsync(fd);
}

int fdatasync(int fd) {
    delay(fd);
    return real_fdatasync(fd);
}
