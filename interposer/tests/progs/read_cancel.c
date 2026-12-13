/* A thread with a cancellation pending reads the clock through `clock_gettime`, `gettimeofday`,
   and `time`. None is a cancellation point, however the read is answered, so the thread runs past
   all three and is cancelled at the `pthread_testcancel` after them.

   `read.reached=1` says the thread ran past the reads, and `read.canceled=1` that the cancellation
   then landed. `read.now` is the `clock_gettime` reading in nanoseconds, or -1 where the thread
   never returned from it. The main thread reads no clock until the thread has read one.

   The thread is cancelled while it spins with cancellation enabled, and reads the clock only once
   the main thread says the request is made. On macOS a request made of a thread that holds
   cancellation off never reaches the kernel, and there the kernel ends a thread inside `open`. */
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdio.h>
#include <sys/time.h>
#include <time.h>

#define NS_PER_S 1000000000LL

static atomic_int spinning, asked;
static int reached;
static long long now = -1;

static void *reads_with_a_cancellation_pending(void *unused) {
    struct timespec ts;
    struct timeval tv;

    (void)unused;
    atomic_store(&spinning, 1);
    while (!atomic_load(&asked)) {
    }

    if (clock_gettime(CLOCK_REALTIME, &ts) == 0) {
        now = (long long)ts.tv_sec * NS_PER_S + ts.tv_nsec;
    }
    gettimeofday(&tv, NULL);
    time(NULL);

    reached = 1;
    pthread_testcancel();
    return NULL;
}

int main(void) {
    pthread_t thread;
    void *ended;

    if (pthread_create(&thread, NULL, reads_with_a_cancellation_pending, NULL) != 0) {
        return 1;
    }
    while (!atomic_load(&spinning)) {
        sched_yield();
    }
    pthread_cancel(thread);
    atomic_store(&asked, 1);
    pthread_join(thread, &ended);

    printf("read.reached=%d\n", reached);
    printf("read.canceled=%d\n", ended == PTHREAD_CANCELED);
    printf("read.now=%lld\n", now);
    return 0;
}
