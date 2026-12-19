#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

/* Pause only the exchange syscalls in the disposable trace daemon. The Python
 * driver snapshots real inode identities and releases one syscall at a time. */
static void write_all(int fd, const char *data, size_t size) {
    while (size) {
        ssize_t n = write(fd, data, size);
        if (n <= 0) _exit(96);
        data += n;
        size -= (size_t)n;
    }
}

static int resolve_path(int dirfd, const char *path, char *out, size_t cap) {
    if (path[0] == '/') {
        int n = snprintf(out, cap, "%s", path);
        return n > 0 && (size_t)n < cap;
    }
    char base[PATH_MAX];
    if (dirfd == AT_FDCWD) {
        if (!getcwd(base, sizeof(base))) return 0;
    } else {
        char proc[64];
        snprintf(proc, sizeof(proc), "/proc/self/fd/%d", dirfd);
        ssize_t n = readlink(proc, base, sizeof(base) - 1);
        if (n <= 0) return 0;
        base[n] = 0;
    }
    int n = snprintf(out, cap, "%s/%s", base, path);
    return n > 0 && (size_t)n < cap;
}

static int traced_path(const char *kind, const char *path) {
    const char *root = getenv("GIV_TLA_TRACE_ROOT");
    if (!root || !*root) return 0;
    char expected[PATH_MAX];
    if (!strcmp(kind, "rename")) {
        const char *suffixes[] = {"/exchange-data", "/upper/a", "/upper/b"};
        for (size_t i = 0; i < sizeof(suffixes) / sizeof(suffixes[0]); i++) {
            snprintf(expected, sizeof(expected), "%s%s", root, suffixes[i]);
            if (!strcmp(path, expected)) return 1;
        }
    } else if (!strcmp(kind, "unlink")) {
        snprintf(expected, sizeof(expected), "%s/exchange.json", root);
        if (!strcmp(path, expected)) return 1;
    }
    return 0;
}

static void append_record(int fd, const char *format, ...) {
    char buffer[PATH_MAX + 128];
    va_list args;
    va_start(args, format);
    int n = vsnprintf(buffer, sizeof(buffer), format, args);
    va_end(args);
    if (n <= 0 || (size_t)n >= sizeof(buffer)) _exit(96);
    write_all(fd, buffer, (size_t)n);
}

static int trace_barrier(const char *kind, int dirfd, const char *path) {
    const char *dir = getenv("GIV_TLA_TRACE_DIR");
    char full[PATH_MAX];
    if (!dir || !resolve_path(dirfd, path, full, sizeof(full)) ||
        !traced_path(kind, full)) {
        return 0;
    }

    static _Atomic long sequence;
    long seq = atomic_fetch_add(&sequence, 1) + 1;
    char blocked_tmp[PATH_MAX], blocked[PATH_MAX], release[PATH_MAX];
    snprintf(blocked_tmp, sizeof(blocked_tmp), "%s/blocked.tmp", dir);
    snprintf(blocked, sizeof(blocked), "%s/blocked", dir);
    snprintf(release, sizeof(release), "%s/release", dir);

    int fd = open(blocked_tmp, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) _exit(94);
    append_record(fd, "%ld\n%s\n%s\n", seq, kind, full);
    close(fd);
    if (rename(blocked_tmp, blocked) != 0) _exit(94);

    const char *crash_at = getenv("GIV_TLA_TRACE_CRASH_AT");
    if (crash_at && strtol(crash_at, NULL, 10) == seq) _exit(93);

    struct timespec pause = {.tv_sec = 0, .tv_nsec = 1000000};
    for (int attempt = 0; attempt < 30000; attempt++) {
        FILE *file = fopen(release, "r");
        if (file) {
            long released = -1;
            int parsed = fscanf(file, "%ld", &released);
            fclose(file);
            if (parsed == 1 && released == seq) return 0;
        }
        nanosleep(&pause, NULL);
    }
    _exit(95);
}

int rename(const char *src, const char *dst) {
    (void)src;
    if (trace_barrier("rename", AT_FDCWD, dst)) return -1;
    int (*real)(const char *, const char *) = dlsym(RTLD_NEXT, "rename");
    return real(src, dst);
}

int renameat(int srcfd, const char *src, int dstfd, const char *dst) {
    (void)srcfd;
    (void)src;
    if (trace_barrier("rename", dstfd, dst)) return -1;
    int (*real)(int, const char *, int, const char *) = dlsym(RTLD_NEXT, "renameat");
    return real(srcfd, src, dstfd, dst);
}

int renameat2(int srcfd, const char *src, int dstfd, const char *dst, unsigned flags) {
    if ((flags & 2) && getenv("GIV_BARRIER_NO_EXCHANGE")) {
        errno = EOPNOTSUPP;
        return -1;
    }
    (void)srcfd;
    (void)src;
    if (trace_barrier("rename", dstfd, dst)) return -1;
    int (*real)(int, const char *, int, const char *, unsigned) =
        dlsym(RTLD_NEXT, "renameat2");
    return real(srcfd, src, dstfd, dst, flags);
}

int unlink(const char *path) {
    if (trace_barrier("unlink", AT_FDCWD, path)) return -1;
    int (*real)(const char *) = dlsym(RTLD_NEXT, "unlink");
    return real(path);
}

int unlinkat(int dirfd, const char *path, int flags) {
    if (trace_barrier("unlink", dirfd, path)) return -1;
    int (*real)(int, const char *, int) = dlsym(RTLD_NEXT, "unlinkat");
    return real(dirfd, path, flags);
}
