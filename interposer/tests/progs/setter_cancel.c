/* A thread with a cancellation pending sets the clock three times, through `clock_settime`,
   `adjtime` and `settimeofday`. None of the three is a cancellation point, so the thread runs past
   all of them, and is cancelled at the `pthread_testcancel` after them.

   argv[1] is the instant the first set asks for, in nanoseconds; the last asks for `LAST_S`
   seconds past it, which is where a clock that followed all three reads afterwards.
   `set.reached=1` says the thread ran past the sets, and `set.canceled=1` that the cancellation
   then landed. A set the thread never returned from reports a result of -2. Two pipes order the
   steps: the thread holds cancellation off, the main thread cancels it, and only then does the
   thread let cancellation in and set the clock. */
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

#define NS_PER_S 1000000000LL
#define LAST_S 7200

static long long target;
static int holding[2], pending[2];
static int reached;
/* What each set answered, or `NOT_MADE` for one the thread never returned from. */
#define NOT_MADE (-2)
static int results[3] = {NOT_MADE, NOT_MADE, NOT_MADE}, errnos[3];

static void say(const char *key, long long value) { printf("%s=%lld\n", key, value); }

static long long wall_clock(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return (long long)ts.tv_sec * NS_PER_S + ts.tv_nsec;
}

/* One byte down a pipe, and one byte off one: the whole of the ordering between the two. */
static void nudge(int fd) { (void)!write(fd, "x", 1); }
static void await(int fd) {
    char byte;
    (void)!read(fd, &byte, 1);
}

static void record(int which, int result) {
    results[which] = result;
    errnos[which] = result == 0 ? 0 : errno;
}

static void *sets_with_a_cancellation_pending(void *unused) {
    struct timespec ts;
    struct timeval tv, delta = {0, 0};
    int before;

    (void)unused;
    pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &before);
    nudge(holding[1]);
    await(pending[0]);
    pthread_setcancelstate(PTHREAD_CANCEL_ENABLE, &before);

    ts.tv_sec = (time_t)(target / NS_PER_S);
    ts.tv_nsec = (long)(target % NS_PER_S);
    record(0, clock_settime(CLOCK_REALTIME, &ts));
    record(1, adjtime(&delta, NULL));
    tv.tv_sec = ts.tv_sec + LAST_S;
    tv.tv_usec = 0;
    record(2, settimeofday(&tv, NULL));

    reached = 1;
    pthread_testcancel();
    return NULL;
}

int main(int argc, char **argv) {
    static const char *const names[3] = {"clock_settime", "adjtime", "settimeofday"};
    pthread_t thread;
    void *ended;
    char key[64];
    int which;

    target = argc > 1 ? atoll(argv[1]) : 0;
    if (pipe(holding) != 0 || pipe(pending) != 0) {
        return 1;
    }
    if (pthread_create(&thread, NULL, sets_with_a_cancellation_pending, NULL) != 0) {
        return 1;
    }
    await(holding[0]);
    pthread_cancel(thread);
    nudge(pending[1]);
    pthread_join(thread, &ended);

    say("set.reached", reached);
    say("set.canceled", ended == PTHREAD_CANCELED);
    for (which = 0; which < 3; which++) {
        snprintf(key, sizeof key, "%s.result", names[which]);
        say(key, results[which]);
        snprintf(key, sizeof key, "%s.errno", names[which]);
        say(key, errnos[which]);
    }
    say("after", wall_clock());
    say("last_s", LAST_S);
    say("target", target);
    return 0;
}
