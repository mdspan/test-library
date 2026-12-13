/* What `timespec_get` answers for the wall clock's base, for each base C23 adds, and for one no
   libc defines, each beside a reading of the clock the base stands for.

   The bases are spelled by number, because a libc that lacks one has no name for it: 2 is
   `TIME_MONOTONIC`, 3 `TIME_ACTIVE` and 4 `TIME_THREAD_ACTIVE`.

   Preloaded, so the same program runs without the library.

   `<name>.rc` is the return value: the base where libc defines it, 0 otherwise. `<name>.ahead` is
   how many nanoseconds the clock, read straight afterwards, was ahead of the base's reading. */
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <time.h>

#define NS_PER_S 1000000000LL

static long long nanos(const struct timespec *ts) {
    return (long long)ts->tv_sec * NS_PER_S + ts->tv_nsec;
}

static void read_base(const char *name, int base, clockid_t clock) {
    struct timespec through_base, beside;
    int rc;

    memset(&through_base, 0, sizeof through_base);
    memset(&beside, 0, sizeof beside);
    rc = timespec_get(&through_base, base);
    clock_gettime(clock, &beside);
    printf("%s.rc=%d\n", name, rc);
    printf("%s.ahead=%lld\n", name, nanos(&beside) - nanos(&through_base));
}

int main(void) {
    read_base("utc", TIME_UTC, CLOCK_REALTIME);
    read_base("monotonic", 2, CLOCK_MONOTONIC);
    read_base("active", 3, CLOCK_PROCESS_CPUTIME_ID);
    read_base("thread_active", 4, CLOCK_THREAD_CPUTIME_ID);
    read_base("unknown", 99, CLOCK_REALTIME);
    return 0;
}
