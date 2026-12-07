/* Lease-only smoke fixture: hold the scratch brain after the uniquely marked
 * PTY body write, before the delivery function writes Enter. Never preload
 * this into a real daemon. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <sys/prctl.h>
#include <unistd.h>

/* Hold a queued delivery during its operator-quiet sleep, before it owns
 * the PTY writer. This exercises the drain timeout and explicit force path. */
int nanosleep(const struct timespec *request, struct timespec *remaining) {
    static __thread int held;
    const char *dir = getenv("CM_AGY_TEST_PTY_GATE");
    const char *force = getenv("CM_PLAIN_FORCE_TEST");
    char name[16] = {0};
    if (!held && dir && force && !strcmp(force,"1") && prctl(PR_GET_NAME, name)==0 && !strncmp(name,"cm-daemon-agent",15)) {
        char ready[PATH_MAX], release[PATH_MAX]; held = 1;
        snprintf(ready,sizeof(ready),"%s/worker-held",dir);
        snprintf(release,sizeof(release),"%s/release",dir);
        int out=(int)syscall(SYS_openat,AT_FDCWD,ready,O_WRONLY|O_CREAT|O_EXCL,0600);
        if(out>=0){syscall(SYS_write,out,"held",4);syscall(SYS_close,out);}
        struct timespec delay={.tv_sec=0,.tv_nsec=10000000};
        for(int i=0;i<6000&&access(release,F_OK)!=0;i++) syscall(SYS_nanosleep,&delay,NULL);
    }
    return (int)syscall(SYS_nanosleep, request, remaining);
}

ssize_t write(int fd, const void *buf, size_t len) {
    static ssize_t (*real_write)(int, const void *, size_t);
    static __thread int fail_remainder_fd = -1;
    static __thread int fail_enter_fd = -1;
    if (!real_write) real_write = dlsym(RTLD_NEXT, "write");
    const char *dir = getenv("CM_AGY_TEST_PTY_GATE");
    const char *fault = getenv("CM_PLAIN_FAULT");
    const char *marker = "SPLIT-MID-SUBMISSION-NOTE";
    if (fd == fail_remainder_fd) { fail_remainder_fd = -1; errno = EIO; return -1; }
    if (fd == fail_enter_fd && len == 5 && !memcmp(buf, "\033[13u", 5)) {
        fail_enter_fd = -1; errno = EIO; return -1;
    }
    int marked = dir && isatty(fd) && memmem(buf, len, marker, strlen(marker));
    ssize_t n;
    if (marked && fault && !strcmp(fault, "partial")) {
        n = real_write(fd, buf, len / 2);
        if (n > 0) fail_remainder_fd = fd;
    } else {
        n = real_write(fd, buf, len);
        if (marked && n > 0 && fault && !strcmp(fault, "enter")) fail_enter_fd = fd;
    }
    if (!marked || n <= 0) return n;
    char exe[PATH_MAX], ready[PATH_MAX], release[PATH_MAX];
    ssize_t sz = readlink("/proc/self/exe", exe, sizeof(exe)-1);
    if (sz <= 0) return n;
    exe[sz] = 0;
    size_t l = strlen(exe), suffix = strlen("/cm-daemon");
    if (l < suffix || strcmp(exe+l-suffix, "/cm-daemon")) return n;
    snprintf(ready, sizeof(ready), "%s/body-written", dir);
    snprintf(release, sizeof(release), "%s/release", dir);
    int out = (int)syscall(SYS_openat, AT_FDCWD, ready, O_WRONLY|O_CREAT|O_EXCL, 0600);
    if (out < 0) return n;
    syscall(SYS_write, out, "body-written", 12);
    syscall(SYS_close, out);
    struct timespec pause = {.tv_sec=0, .tv_nsec=10000000};
    for (int i=0; i<12000 && access(release, F_OK)!=0; ++i) nanosleep(&pause, NULL);
    return n;
}
