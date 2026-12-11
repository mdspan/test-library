/* What a repeating timer reports back, for a case to hold the run under the library against the
   run without it.

   `missed` arms a repeating timer on CLOCK_MONOTONIC whose absolute start lies ten and a half
   periods in the past, and reports how many expirations the first wait for it finds: the count the
   first read of a timerfd answers, and the overrun of a POSIX timer's first signal. A period is a
   second, so the wait is over half a period before the next expiry at any rate a case sets.

   `disarm` disarms each kind of timer with an interval set, and reports the interval a query reads
   back: the two interval timers that count consumption, a timerfd, and a POSIX timer.

   macOS has neither a timerfd nor a POSIX timer, so there `missed` reports nothing and `disarm`
   the interval timers alone. */
#define _GNU_SOURCE
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>
#ifdef __linux__
#include <sys/timerfd.h>
#endif

#define NS_PER_S 1000000000LL

#if defined(__linux__) || defined(__FreeBSD__)
static long long nanos(const struct timespec *ts) {
    return (long long)ts->tv_sec * NS_PER_S + ts->tv_nsec;
}

static struct timespec spec_of(long long ns) {
    struct timespec ts;
    ts.tv_sec = (time_t)(ns / NS_PER_S);
    ts.tv_nsec = (long)(ns % NS_PER_S);
    return ts;
}

/* A repeating arm on a period of a second whose first expiry lies ten and a half periods before
   now on CLOCK_MONOTONIC, as the program reads that clock. */
static struct itimerspec started_in_the_past(void) {
    struct timespec now;
    struct itimerspec its;
    clock_gettime(CLOCK_MONOTONIC, &now);
    its.it_value = spec_of(nanos(&now) - 21 * NS_PER_S / 2);
    its.it_interval = spec_of(NS_PER_S);
    return its;
}
#endif

static void missed(void) {
#ifdef __linux__
    {
        int fd = timerfd_create(CLOCK_MONOTONIC, 0);
        struct itimerspec its = started_in_the_past();
        uint64_t count = 0;
        if (fd < 0 || timerfd_settime(fd, TFD_TIMER_ABSTIME, &its, NULL) != 0 ||
            read(fd, &count, sizeof count) != (ssize_t)sizeof count) {
            perror("timerfd");
            return;
        }
        printf("timerfd.count=%llu\n", (unsigned long long)count);
        close(fd);
    }
#endif
#if defined(__linux__) || defined(__FreeBSD__)
    {
        timer_t timer;
        struct sigevent event;
        struct itimerspec its;
        sigset_t usr1;
        int received = 0;
        memset(&event, 0, sizeof event);
        event.sigev_notify = SIGEV_SIGNAL;
        event.sigev_signo = SIGUSR1;
        sigemptyset(&usr1);
        sigaddset(&usr1, SIGUSR1);
        sigprocmask(SIG_BLOCK, &usr1, NULL);
        if (timer_create(CLOCK_MONOTONIC, &event, &timer) != 0) {
            perror("timer_create");
            return;
        }
        its = started_in_the_past();
        if (timer_settime(timer, TIMER_ABSTIME, &its, NULL) != 0 || sigwait(&usr1, &received) != 0) {
            perror("timer_settime");
            return;
        }
        printf("posix.overrun=%d\n", timer_getoverrun(timer));
        timer_delete(timer);
    }
#endif
}

/* Disarms the interval timer `which` with an interval of a second and reports the interval it
   reads back, in microseconds. */
static void disarm_itimer(const char *name, int which) {
    struct itimerval set;
    struct itimerval got;
    memset(&set, 0, sizeof set);
    memset(&got, 0, sizeof got);
    set.it_interval.tv_sec = 1;
    if (setitimer(which, &set, NULL) != 0 || getitimer(which, &got) != 0) {
        perror(name);
        return;
    }
    printf("%s.interval=%lld\n", name,
           (long long)got.it_interval.tv_sec * 1000000 + (long long)got.it_interval.tv_usec);
}

static void disarm(void) {
    disarm_itimer("virtual", ITIMER_VIRTUAL);
    disarm_itimer("prof", ITIMER_PROF);
#if defined(__linux__) || defined(__FreeBSD__)
    {
        struct itimerspec set;
        struct itimerspec got;
        memset(&set, 0, sizeof set);
        memset(&got, 0, sizeof got);
        set.it_interval = spec_of(NS_PER_S);
#ifdef __linux__
        int fd = timerfd_create(CLOCK_MONOTONIC, 0);
        if (fd < 0 || timerfd_settime(fd, 0, &set, NULL) != 0 || timerfd_gettime(fd, &got) != 0) {
            perror("timerfd");
            return;
        }
        printf("timerfd.interval=%lld\n", nanos(&got.it_interval));
        close(fd);
        memset(&got, 0, sizeof got);
#endif
        timer_t timer;
        struct sigevent event;
        memset(&event, 0, sizeof event);
        event.sigev_notify = SIGEV_NONE;
        if (timer_create(CLOCK_MONOTONIC, &event, &timer) != 0 ||
            timer_settime(timer, 0, &set, NULL) != 0 || timer_gettime(timer, &got) != 0) {
            perror("timer");
            return;
        }
        printf("posix.interval=%lld\n", nanos(&got.it_interval));
        timer_delete(timer);
    }
#endif
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "missed") == 0) {
        missed();
    } else if (argc > 1 && strcmp(argv[1], "disarm") == 0) {
        disarm();
    } else {
        fprintf(stderr, "usage: repeating missed|disarm\n");
        return 2;
    }
    return 0;
}
