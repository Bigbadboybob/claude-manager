/* Scratch-only test preload. Split one idle OSC at the PTY reader boundary;
 * leave its suffix in the kernel across holder/brain restart. Never preload
 * this in a production daemon. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

ssize_t read(int fd, void *buf, size_t count) {
    static ssize_t (*real_read)(int, void *, size_t);
    static __thread size_t prefix_index;
    static const char prefix[] = "\033]7501;state=id";
    if (!real_read) real_read = dlsym(RTLD_NEXT, "read");
    const char *dir = getenv("CM_AGY_OSC_GATE");
    char exe[PATH_MAX], arm[PATH_MAX], held[PATH_MAX], release[PATH_MAX];
    unsigned int pty;
    if (!dir || !count || ioctl(fd, TIOCGPTN, &pty) != 0) return real_read(fd, buf, count);
    ssize_t n = readlink("/proc/self/exe", exe, sizeof(exe) - 1);
    if (n <= 0) return real_read(fd, buf, count);
    exe[n] = 0;
    size_t len = strlen(exe), suffix = strlen("/cm-daemon");
    if (len < suffix || strcmp(exe + len - suffix, "/cm-daemon")) return real_read(fd, buf, count);
    snprintf(arm, sizeof(arm), "%s/osc-arm", dir);
    snprintf(held, sizeof(held), "%s/osc-held", dir);
    snprintf(release, sizeof(release), "%s/osc-release", dir);
    if (access(arm, F_OK) != 0) return real_read(fd, buf, count);
    int in = (int)syscall(SYS_openat, AT_FDCWD, held, O_RDONLY, 0);
    if (in >= 0) {
        char value[64] = {0};
        ssize_t got = syscall(SYS_read, in, value, sizeof(value) - 1);
        syscall(SYS_close, in);
        if (got > 0 && strtoul(value, NULL, 10) == pty && access(release, F_OK) != 0) {
            struct timespec delay = { .tv_sec = 0, .tv_nsec = 2000000 };
            syscall(SYS_nanosleep, &delay, NULL);
            errno = EINTR;
            return -1;
        }
        return real_read(fd, buf, count);
    }
    n = real_read(fd, buf, 1);
    if (n == 1) {
        unsigned char ch = *(unsigned char *)buf;
        prefix_index = ch == (unsigned char)prefix[prefix_index] ? prefix_index + 1 : (ch == 27 ? 1 : 0);
        if (prefix_index == sizeof(prefix) - 1) {
            char value[64];
            int out = (int)syscall(SYS_openat, AT_FDCWD, held, O_WRONLY | O_CREAT | O_EXCL, 0600);
            if (out >= 0) {
                int written = snprintf(value, sizeof(value), "%u\n", pty);
                syscall(SYS_write, out, value, (size_t)written);
                syscall(SYS_close, out);
            }
            prefix_index = 0;
        }
    }
    return n;
}
