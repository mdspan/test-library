/* Many threads reading the wall clock at once, under a hook that answers every such read with one
   instant and keeps each caller inside it for a while.

   argv[1] is how many threads read, and argv[2] the whole second the hook answers with. Each
   thread reads ten times. `crowd.reads` is how many reads were made and `crowd.missed` how many of
   them came back as anything but the hook's answer.

   With a third argument the main thread also forks while the others are inside the hook, forty
   times over. Each child reads the wall clock a few times and leaves, and `crowd.children_missed`
   is how many children had a read come back as anything but the hook's answer. */
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define READS 10
#define CHILDREN 40

/* The whole second the hook answers with. */
static time_t answer;

static pthread_mutex_t tally = PTHREAD_MUTEX_INITIALIZER;
static long reads;
static long missed;

/* How many of `count` reads of the wall clock came back as anything but the hook's answer. */
static long misses(int count) {
    struct timespec now;
    long seen = 0;
    int index;

    for (index = 0; index < count; index++) {
        if (clock_gettime(CLOCK_REALTIME, &now) != 0 || now.tv_sec != answer) {
            seen++;
        }
    }
    return seen;
}

static void *reader(void *arg) {
    long seen = misses(READS);

    (void)arg;
    pthread_mutex_lock(&tally);
    reads += READS;
    missed += seen;
    pthread_mutex_unlock(&tally);
    return NULL;
}

/* Forks while the readers are inside the hook, and counts the children in which a read came back
   as anything but the hook's answer. */
static int children_missed(void) {
    int missed_in = 0;
    int index;

    for (index = 0; index < CHILDREN; index++) {
        int status = 0;
        pid_t child = fork();

        if (child == 0) {
            _exit(misses(3) != 0);
        }
        if (child < 0 || waitpid(child, &status, 0) != child || !WIFEXITED(status)
            || WEXITSTATUS(status) != 0) {
            missed_in++;
        }
    }
    return missed_in;
}

int main(int argc, char **argv) {
    pthread_attr_t attributes;
    pthread_t *threads;
    int count;
    int started = 0;
    int index;

    if (argc < 3) {
        return 2;
    }
    count = atoi(argv[1]);
    answer = (time_t)atoll(argv[2]);
    threads = calloc((size_t)count, sizeof *threads);
    if (threads == NULL) {
        return 3;
    }
    /* Small stacks, so a crowd of them fits wherever the suite runs. */
    pthread_attr_init(&attributes);
    pthread_attr_setstacksize(&attributes, 256 * 1024);
    for (index = 0; index < count; index++) {
        if (pthread_create(&threads[started], &attributes, reader, NULL) == 0) {
            started++;
        }
    }
    printf("crowd.threads=%d\n", started);
    if (argc > 3) {
        printf("crowd.children_missed=%d\n", children_missed());
    }
    for (index = 0; index < started; index++) {
        pthread_join(threads[index], NULL);
    }
    printf("crowd.reads=%ld\n", reads);
    printf("crowd.missed=%ld\n", missed);
    return 0;
}
