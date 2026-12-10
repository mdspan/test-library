/* A thread with a cancellation pending makes each call the library takes over by number, through
   `syscall()`, which is no cancellation point whatever number it is handed. So the thread runs
   past every one of them, and is cancelled at the `pthread_testcancel` after them.

   `cancel.stage` counts the calls the thread came back from, in the order below, so a thread
   cancelled inside one says which. `cancel.reached=1` says it came back from all of them, and
   `cancel.canceled=1` that the cancellation then landed. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <linux/futex.h>
#include <pthread.h>
#include <stdio.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static pthread_barrier_t ready, pending;
static int stage, reached;

static void *calls_with_a_cancellation_pending(void *unused) {
    struct timespec brief = {0, 2000000}, now;
    struct timeval day;
    struct statx found;
    int word = 0, before;

    (void)unused;
    pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &before);
    pthread_barrier_wait(&ready);
    pthread_barrier_wait(&pending);
    pthread_setcancelstate(PTHREAD_CANCEL_ENABLE, &before);

    syscall(SYS_nanosleep, &brief, NULL);
    stage = 1;
    syscall(SYS_clock_nanosleep, CLOCK_MONOTONIC, 0, &brief, NULL);
    stage = 2;
    syscall(SYS_futex, &word, FUTEX_WAIT, 0, &brief, NULL, 0);
    stage = 3;
    syscall(SYS_clock_gettime, CLOCK_REALTIME, &now);
    stage = 4;
    syscall(SYS_gettimeofday, &day, NULL);
    stage = 5;
    syscall(SYS_statx, AT_FDCWD, "/", 0, STATX_BASIC_STATS, &found);
    stage = 6;

    reached = 1;
    pthread_testcancel();
    return NULL;
}

int main(void) {
    pthread_t thread;
    void *ended;

    pthread_barrier_init(&ready, NULL, 2);
    pthread_barrier_init(&pending, NULL, 2);
    if (pthread_create(&thread, NULL, calls_with_a_cancellation_pending, NULL) != 0) {
        return 1;
    }
    pthread_barrier_wait(&ready);
    pthread_cancel(thread);
    pthread_barrier_wait(&pending);
    pthread_join(thread, &ended);

    printf("cancel.stage=%d\n", stage);
    printf("cancel.reached=%d\n", reached);
    printf("cancel.canceled=%d\n", ended == PTHREAD_CANCELED);
    return 0;
}
