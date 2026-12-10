/* What a `timerfd_settime` and a `timerfd_gettime` do beside arming and querying: whether a thread
   with a cancellation pending is cancelled in either, and what either leaves in `errno` when it
   succeeds. Neither call is a cancellation point, and a call that succeeds writes no `errno`.

   `cancel.reached=1` says the thread ran past both calls and was cancelled at the
   `pthread_testcancel` after them. The `errno` facts are taken with the process at its limit of
   open descriptors, so a call that opens a file on its way to the answer finds no room for one. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <sys/resource.h>
#include <sys/timerfd.h>
#include <time.h>
#include <unistd.h>

static pthread_barrier_t ready, pending;
static int reached;

static const struct itimerspec TEN_SECONDS = {{0, 0}, {10, 0}};

static void *armed_with_a_cancellation_pending(void *timer) {
    int fd = *(int *)timer, unused;
    struct itimerspec left;

    pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &unused);
    pthread_barrier_wait(&ready);
    pthread_barrier_wait(&pending);
    pthread_setcancelstate(PTHREAD_CANCEL_ENABLE, &unused);

    timerfd_settime(fd, 0, &TEN_SECONDS, NULL);
    timerfd_gettime(fd, &left);
    reached = 1;
    pthread_testcancel();
    return NULL;
}

int main(void) {
    int fd = timerfd_create(CLOCK_MONOTONIC, 0);
    struct itimerspec left;
    struct rlimit room;
    pthread_t thread;
    void *ended;
    int rc;

    if (fd < 0) {
        perror("timerfd_create");
        return 1;
    }

    pthread_barrier_init(&ready, NULL, 2);
    pthread_barrier_init(&pending, NULL, 2);
    pthread_create(&thread, NULL, armed_with_a_cancellation_pending, &fd);
    pthread_barrier_wait(&ready);
    pthread_cancel(thread);
    pthread_barrier_wait(&pending);
    pthread_join(thread, &ended);
    printf("cancel.reached=%d\n", reached);
    printf("cancel.canceled=%d\n", ended == PTHREAD_CANCELED);

    /* The timerfd is the highest descriptor open, so this leaves no number for another. */
    getrlimit(RLIMIT_NOFILE, &room);
    room.rlim_cur = (rlim_t)fd + 1;
    if (setrlimit(RLIMIT_NOFILE, &room) != 0) {
        perror("setrlimit");
        return 1;
    }

    errno = 0;
    rc = timerfd_settime(fd, 0, &TEN_SECONDS, NULL);
    printf("full.settime.rc=%d\nfull.settime.errno=%d\n", rc, errno);
    errno = 0;
    rc = timerfd_gettime(fd, &left);
    printf("full.gettime.rc=%d\nfull.gettime.errno=%d\n", rc, errno);
    printf("full.gettime.armed=%d\n", left.it_value.tv_sec > 0);
    return 0;
}
