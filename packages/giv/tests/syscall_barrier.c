#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <sys/stat.h>
#include <unistd.h>

/* Exact paths, only in the explicitly preloaded disposable daemon. A missed
 * release times out; the Python harness must count hits before accepting it. */
static int barrier(const char *kind, int dirfd, const char *path) {
    const char *target = getenv("GIV_BARRIER_TARGET");
    const char *wanted = getenv("GIV_BARRIER_KIND");
    const char *dir = getenv("GIV_BARRIER_DIR");
    if (!target || !wanted || !dir || strcmp(wanted, kind)) return 0;
    char full[PATH_MAX], base[PATH_MAX], proc[64];
    if (dirfd != AT_FDCWD && path[0] != '/') {
        snprintf(proc, sizeof(proc), "/proc/self/fd/%d", dirfd);
        ssize_t n = readlink(proc, base, sizeof(base) - 1);
        if (n <= 0) return 0;
        base[n] = 0;
        int size = snprintf(full, sizeof(full), "%s/%s", base, path);
        if (size < 0 || (size_t)size >= sizeof(full)) return 0;
        path = full;
    }
    const char *suffix = getenv("GIV_BARRIER_SUFFIX");
    if (suffix) {
        size_t n = strlen(path), m = strlen(suffix);
        if (strncmp(target, path, strlen(target)) || n < m || strcmp(path + n - m, suffix)) return 0;
    } else if (strcmp(target, path)) return 0;
    const char *armed = getenv("GIV_BARRIER_ARM");
    if (armed && access(armed, F_OK)) return 0;
    const char *skip = getenv("GIV_BARRIER_SKIP");
    static _Atomic unsigned seen;
    if (skip && atomic_fetch_add(&seen, 1) < strtoul(skip, NULL, 10)) return 0;
    char hit[PATH_MAX], release[PATH_MAX];
    snprintf(hit, sizeof(hit), "%s/hit", dir);
    snprintf(release, sizeof(release), "%s/release", dir);
    int fd = open(hit, O_WRONLY | O_CREAT | O_APPEND, 0600);
    if (fd < 0) _exit(94);
    if (write(fd, "hit\n", 4) != 4) _exit(94);
    close(fd);
    struct timespec pause = {.tv_sec = 0, .tv_nsec = 1000000};
    for (int n = 0; access(release, F_OK); n++) {
        if (n == 30000) _exit(95);
        nanosleep(&pause, NULL);
    }
    const char *action = getenv("GIV_BARRIER_ACTION");
    if (action && !strcmp(action, "crash")) _exit(93);
    if (action && !strcmp(action, "eio")) { errno = EIO; return -1; }
    return 0;
}

int rename(const char *src, const char *dst) {
    if (barrier("rename-lost-source", AT_FDCWD, dst)) {
        if (unlink(src)) _exit(96);
        errno = EIO;
        return -1;
    }
    if (barrier("rename", AT_FDCWD, dst) || barrier("rename-source", AT_FDCWD, src)) return -1;
    int (*real)(const char *, const char *) = dlsym(RTLD_NEXT, "rename");
    int rc = real(src, dst);
    return rc == 0 ? barrier("renamed", AT_FDCWD, dst) : rc;
}
int renameat(int srcfd, const char *src, int dstfd, const char *dst) {
    if (barrier("rename", dstfd, dst) || barrier("rename-source", srcfd, src)) return -1;
    int (*real)(int, const char *, int, const char *) = dlsym(RTLD_NEXT, "renameat");
    int rc = real(srcfd, src, dstfd, dst);
    return rc == 0 ? barrier("renamed", dstfd, dst) : rc;
}
int renameat2(int srcfd, const char *src, int dstfd, const char *dst, unsigned flags) {
    if ((flags & 2) && getenv("GIV_BARRIER_NO_EXCHANGE")) {
        const char *hits = getenv("GIV_NO_EXCHANGE_HITS");
        if (hits) {
            int fd = open(hits, O_WRONLY | O_CREAT | O_APPEND, 0600);
            if (fd < 0 || write(fd, "hit\n", 4) != 4) _exit(94);
            close(fd);
        }
        errno = EOPNOTSUPP;
        return -1;
    }
    if (barrier("rename", dstfd, dst) || barrier("rename-source", srcfd, src)) return -1;
    int (*real)(int, const char *, int, const char *, unsigned) = dlsym(RTLD_NEXT, "renameat2");
    int rc = real(srcfd, src, dstfd, dst, flags);
    return rc == 0 ? barrier("renamed", dstfd, dst) : rc;
}
int unlink(const char *path) {
    if (barrier("unlink", AT_FDCWD, path)) return -1;
    int (*real)(const char *) = dlsym(RTLD_NEXT, "unlink");
    return real(path);
}
int unlinkat(int dirfd, const char *path, int flags) {
    if (barrier("unlink", dirfd, path)) return -1;
    int (*real)(int, const char *, int) = dlsym(RTLD_NEXT, "unlinkat");
    return real(dirfd, path, flags);
}

int fsync(int fd) {
    char proc[64], path[PATH_MAX + 1];
    snprintf(proc, sizeof(proc), "/proc/self/fd/%d", fd);
    ssize_t n = readlink(proc, path, sizeof(path) - 1);
    struct stat st;
    int eligible = !getenv("GIV_BARRIER_REGULAR") || (fstat(fd, &st) == 0 && S_ISREG(st.st_mode));
    const char *bytes = getenv("GIV_BARRIER_BYTES");
    if (bytes && eligible) {
        char data[256];
        size_t size = strlen(bytes);
        ssize_t got = pread(fd, data, sizeof(data), 0);
        if (size <= sizeof(data) && got == (ssize_t)size && !memcmp(data, bytes, size)) {
            if (barrier("fsync", AT_FDCWD, getenv("GIV_BARRIER_TARGET"))) return -1;
        }
    } else if (n > 0 && eligible) {
        path[n] = 0;
        if (barrier("fsync", AT_FDCWD, path)) return -1;
    }
    int (*real)(int) = dlsym(RTLD_NEXT, "fsync");
    return real(fd);
}

static int journal_fault(int fd) {
    char proc[64], path[PATH_MAX + 1];
    snprintf(proc, sizeof(proc), "/proc/self/fd/%d", fd);
    ssize_t n = readlink(proc, path, sizeof(path) - 1);
    if (n <= 0) return 0;
    path[n] = 0;
    return barrier("journal-rollback", AT_FDCWD, path);
}

int fdatasync(int fd) {
    if (journal_fault(fd)) return -1;
    int (*real)(int) = dlsym(RTLD_NEXT, "fdatasync");
    return real(fd);
}

int ftruncate64(int fd, off64_t length) {
    if (journal_fault(fd)) return -1;
    int (*real)(int, off64_t) = dlsym(RTLD_NEXT, "ftruncate64");
    return real(fd, length);
}
