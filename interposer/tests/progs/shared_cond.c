/* A condition variable one process builds on CLOCK_MONOTONIC in a shared file, and another waits
   on with a deadline, so a case can see the wait read that deadline on the variable's own clock
   though the process waiting never built it.

   `init PATH` builds a process-shared mutex and variable at the start of PATH, says so, and keeps
   PATH mapped until its standard input ends: by default FreeBSD drops a process-shared object
   once no process maps the file it lives in. `wait PATH MILLIS` waits on them until
   CLOCK_MONOTONIC, as the program reads it, has advanced MILLIS past its reading, and reports what
   the wait answered and how far that clock advanced meanwhile, in nanoseconds. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define NS_PER_S 1000000000LL

struct shared {
    pthread_mutex_t mutex;
    pthread_cond_t cond;
};

static long long monotonic_now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * NS_PER_S + ts.tv_nsec;
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: shared_cond init|wait PATH [MILLIS]\n");
        return 2;
    }
    int fd = open(argv[2], O_RDWR | O_CREAT, 0600);
    if (fd < 0 || ftruncate(fd, sizeof(struct shared)) != 0) {
        perror(argv[2]);
        return 1;
    }
    struct shared *shared =
        mmap(NULL, sizeof(struct shared), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (shared == MAP_FAILED) {
        perror("mmap");
        return 1;
    }

    if (strcmp(argv[1], "init") == 0) {
        pthread_mutexattr_t mutex_attr;
        pthread_condattr_t cond_attr;
        pthread_mutexattr_init(&mutex_attr);
        pthread_mutexattr_setpshared(&mutex_attr, PTHREAD_PROCESS_SHARED);
        pthread_condattr_init(&cond_attr);
        pthread_condattr_setpshared(&cond_attr, PTHREAD_PROCESS_SHARED);
        if (pthread_condattr_setclock(&cond_attr, CLOCK_MONOTONIC) != 0 ||
            pthread_mutex_init(&shared->mutex, &mutex_attr) != 0 ||
            pthread_cond_init(&shared->cond, &cond_attr) != 0) {
            fprintf(stderr, "building the shared variable failed\n");
            return 1;
        }
        printf("init=1\n");
        fflush(stdout);
        char byte;
        while (read(STDIN_FILENO, &byte, 1) > 0) {
        }
        return 0;
    }

    long long asked = (argc > 3 ? atoll(argv[3]) : 0) * 1000000LL;
    long long start = monotonic_now();
    struct timespec deadline;
    deadline.tv_sec = (time_t)((start + asked) / NS_PER_S);
    deadline.tv_nsec = (long)((start + asked) % NS_PER_S);
    pthread_mutex_lock(&shared->mutex);
    int answer = pthread_cond_timedwait(&shared->cond, &shared->mutex, &deadline);
    pthread_mutex_unlock(&shared->mutex);
    printf("wait.answer=%d\n", answer);
    printf("wait.timed_out=%d\n", answer == ETIMEDOUT);
    printf("wait.elapsed=%lld\n", monotonic_now() - start);
    return 0;
}
