/* The wait FreeBSD's own locks are built on, asked for by name, as a program that builds locks of
   its own asks for it: Rust's standard library waits here with a deadline on the monotonic clock.

   Linked against the library, whose own symbol gives the genuine clock each wait is measured
   against.

   argv[1] is the fake duration, in milliseconds, each wait is asked for, on a word nothing changes
   and nothing wakes. Each reports `<key>.fake`, the nanoseconds of faketime it asked for,
   `<key>.genuine`, the nanoseconds of genuine time it blocked, and `<key>.rc`, what it answered. */
#include <sys/types.h>
#include <sys/umtx.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

extern int libtimewarp_genuine_clock_gettime(clockid_t clock, struct timespec *ts);

#define NS_PER_S 1000000000LL

static long long nanos(const struct timespec *ts) {
    return (long long)ts->tv_sec * NS_PER_S + ts->tv_nsec;
}

static long long genuine_mono(void) {
    struct timespec ts;
    if (libtimewarp_genuine_clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return nanos(&ts);
}

static struct timespec spec_of(long long ns) {
    struct timespec ts;
    ts.tv_sec = (time_t)(ns / NS_PER_S);
    ts.tv_nsec = (long)(ns % NS_PER_S);
    return ts;
}

/* One wait of `timeout` on a quiet word, measured against the genuine clock. */
static void wait_and_report(const char *key, long long fake, int op, struct _umtx_time *timeout) {
    static unsigned int quiet;
    long long started = genuine_mono();
    int rc = _umtx_op(&quiet, op, 0, (void *)(uintptr_t)sizeof *timeout, timeout);
    long long elapsed = genuine_mono() - started;

    printf("%s.fake=%lld\n", key, fake);
    printf("%s.genuine=%lld\n", key, elapsed);
    printf("%s.rc=%d\n", key, rc);
}

int main(int argc, char **argv) {
    struct _umtx_time timeout;
    struct timespec now;
    long long base_ns;

    if (argc < 2) {
        return 2;
    }
    base_ns = atoll(argv[1]) * 1000000LL;

    /* A deadline one base duration past what the monotonic clock shows the program now. */
    clock_gettime(CLOCK_MONOTONIC, &now);
    timeout._timeout = spec_of(nanos(&now) + base_ns);
    timeout._flags = UMTX_ABSTIME;
    timeout._clockid = CLOCK_MONOTONIC;
    wait_and_report("umtx_deadline", base_ns, UMTX_OP_WAIT_UINT_PRIVATE, &timeout);

    /* The same length as a duration on that clock. */
    timeout._timeout = spec_of(base_ns);
    timeout._flags = 0;
    timeout._clockid = CLOCK_MONOTONIC;
    wait_and_report("umtx_duration", base_ns, UMTX_OP_WAIT_UINT, &timeout);

    fflush(stdout);
    return 0;
}
