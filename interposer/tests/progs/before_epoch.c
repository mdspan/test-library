/* Deadlines either side of the epoch: what an absolute sleep, a timed condition wait and an
   absolute timer arm make of a deadline a little ahead of the wall clock, and of one a second
   before 1970.

   Preloaded rather than linked against the library, so the same program runs without it. What a
   wait blocked is measured on the monotonic clock, which every case that runs this leaves at the
   genuine clock's pace.

   argv[1] is how far ahead of the wall clock the first deadlines lie, in milliseconds.

   `wall` is what the wall clock shows. Each call reports `<key>.rc`, what it answered, and where
   the call reports through `errno`, `<key>.errno` beside it. A wait also reports `<key>.blocked`,
   the nanoseconds it took, and an armed timer `<key>.left`, the nanoseconds a query says it has
   left. The sleep to a deadline before the epoch is made only under a clock that has passed it:
   a clock set before 1970 has that deadline ahead of it. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#ifdef __linux__
#include <sys/timerfd.h>
#endif

#define NS_PER_S 1000000000LL

static long long nanos(const struct timespec *ts) {
    return (long long)ts->tv_sec * NS_PER_S + ts->tv_nsec;
}

static long long reading(clockid_t id) {
    struct timespec ts;
    if (clock_gettime(id, &ts) != 0) {
        return 0;
    }
    return nanos(&ts);
}

/* A count of nanoseconds as a timespec whose fraction lies inside its second, on either side of
   the epoch. */
static struct timespec spec_of(long long ns) {
    struct timespec ts;
    ts.tv_sec = (time_t)(ns / NS_PER_S);
    ts.tv_nsec = (long)(ns % NS_PER_S);
    if (ts.tv_nsec < 0) {
        ts.tv_sec -= 1;
        ts.tv_nsec += NS_PER_S;
    }
    return ts;
}

/* What a call that reports through `errno` answered. */
static void answered(const char *key, int rc) {
    printf("%s.rc=%d\n", key, rc);
    printf("%s.errno=%d\n", key, rc == 0 ? 0 : errno);
}

/* One absolute arm of a POSIX timer on the wall clock, and what a query then says is left. */
static void arm_timer(const char *key, timer_t timer, long long at) {
    struct itimerspec arm, left;
    char name[64];

    memset(&arm, 0, sizeof arm);
    memset(&left, 0, sizeof left);
    arm.it_value = spec_of(at);
    errno = 0;
    answered(key, timer_settime(timer, TIMER_ABSTIME, &arm, NULL));
    timer_gettime(timer, &left);
    snprintf(name, sizeof name, "%s.left", key);
    printf("%s=%lld\n", name, nanos(&left.it_value));
}

#ifdef __linux__
/* The same on a timerfd. */
static void arm_timerfd(const char *key, int fd, long long at) {
    struct itimerspec arm, left;
    char name[64];

    memset(&arm, 0, sizeof arm);
    memset(&left, 0, sizeof left);
    arm.it_value = spec_of(at);
    errno = 0;
    answered(key, timerfd_settime(fd, TFD_TIMER_ABSTIME, &arm, NULL));
    timerfd_gettime(fd, &left);
    snprintf(name, sizeof name, "%s.left", key);
    printf("%s=%lld\n", name, nanos(&left.it_value));
}
#endif

int main(int argc, char **argv) {
    long long ahead = (argc > 1 ? atoll(argv[1]) : 100) * 1000000LL;
    long long before_epoch = -NS_PER_S;
    pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
    pthread_cond_t cond = PTHREAD_COND_INITIALIZER;
    struct sigevent quiet;
    struct timespec deadline;
    long long began;
    timer_t timer;
    int rc;
#ifdef __linux__
    int fd = timerfd_create(CLOCK_REALTIME, 0);
#endif

    memset(&quiet, 0, sizeof quiet);
    quiet.sigev_notify = SIGEV_NONE;
    if (timer_create(CLOCK_REALTIME, &quiet, &timer) != 0) {
        return 3;
    }

    printf("wall=%lld\n", reading(CLOCK_REALTIME));

    deadline = spec_of(reading(CLOCK_REALTIME) + ahead);
    began = reading(CLOCK_MONOTONIC);
    rc = clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &deadline, NULL);
    printf("ahead.sleep.blocked=%lld\n", reading(CLOCK_MONOTONIC) - began);
    printf("ahead.sleep.rc=%d\n", rc);

    pthread_mutex_lock(&mutex);
    deadline = spec_of(reading(CLOCK_REALTIME) + ahead);
    began = reading(CLOCK_MONOTONIC);
    rc = pthread_cond_timedwait(&cond, &mutex, &deadline);
    printf("ahead.cond.blocked=%lld\n", reading(CLOCK_MONOTONIC) - began);
    printf("ahead.cond.timed_out=%d\n", rc == ETIMEDOUT);
    pthread_mutex_unlock(&mutex);

    arm_timer("ahead.timer", timer, reading(CLOCK_REALTIME) + ahead);
#ifdef __linux__
    arm_timerfd("ahead.timerfd", fd, reading(CLOCK_REALTIME) + ahead);
#endif

    if (reading(CLOCK_REALTIME) >= 0) {
        deadline = spec_of(before_epoch);
        printf("past.sleep.rc=%d\n",
               clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &deadline, NULL));
    }
    arm_timer("past.timer", timer, before_epoch);
#ifdef __linux__
    arm_timerfd("past.timerfd", fd, before_epoch);
#endif

    fflush(stdout);
    return 0;
}
