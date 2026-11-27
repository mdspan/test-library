/* What `select` leaves in the timeout it was handed.

   glibc writes the time not waited back into the caller's struct, and musl, FreeBSD and macOS
   leave the struct as they found it. Each case reports `<key>.rc`, what the call answered, and
   `<key>.left`, the nanoseconds the struct holds afterwards:

   - `ready`: a second, with a descriptor ready before the call, so the call returns at once;
   - `ran_out`: argv[1] milliseconds, with nothing to wake it;
   - `kept`, made only when argv[2] is `kept`: a zero timeout in memory nothing can write, which
     is where a program on a platform that leaves the struct alone may keep one. glibc's own
     `select` writes even that one, so a run without the library leaves the case out.

   Preloaded rather than linked against the library, so the same program runs without it. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <sys/time.h>
#include <unistd.h>

#define NS_PER_S 1000000000LL

static const struct timeval kept = {0, 0};

static void report(const char *key, int rc, const struct timeval *left) {
    printf("%s.rc=%d\n", key, rc);
    printf("%s.left=%lld\n", key, (long long)left->tv_sec * NS_PER_S + left->tv_usec * 1000LL);
}

int main(int argc, char **argv) {
    long long base_us = (argc > 1 ? atoll(argv[1]) : 30) * 1000LL;
    struct timeval timeout;
    fd_set readable;
    int ends[2];

    if (argc > 2 && strcmp(argv[2], "kept") == 0) {
        report("kept", select(0, NULL, NULL, NULL, (struct timeval *)&kept), &kept);
    }

    if (pipe(ends) != 0 || write(ends[1], "x", 1) != 1) {
        return 3;
    }
    FD_ZERO(&readable);
    FD_SET(ends[0], &readable);
    timeout.tv_sec = 1;
    timeout.tv_usec = 0;
    report("ready", select(ends[0] + 1, &readable, NULL, NULL, &timeout), &timeout);

    timeout.tv_sec = (time_t)(base_us / 1000000);
    timeout.tv_usec = (suseconds_t)(base_us % 1000000);
    report("ran_out", select(0, NULL, NULL, NULL, &timeout), &timeout);

    fflush(stdout);
    return 0;
}
