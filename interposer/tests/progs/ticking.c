/* Repeatedly prints a clock of each family a session carries a line for, so a case can watch a
   controller change them.

   argv[1] is a wall-clock value in nanoseconds to stop at and argv[2] the most iterations to spend
   reaching it. argv[3] and argv[4] are the ids of the clocks the Monotonic and Boottime families
   track, which differ by platform. Exits 0 once the wall clock passes the value and 1 when the
   iterations run out, so a change that never reached the program shows as a failure. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#define NS_PER_S 1000000000LL

static long long nanos(const struct timespec *ts) {
    return (long long)ts->tv_sec * NS_PER_S + ts->tv_nsec;
}

int main(int argc, char **argv) {
    long long deadline;
    long long budget;
    clockid_t monotonic;
    clockid_t boottime;
    /* A pause between readings, converted like any other sleep, so a fast clock only makes the
       stream denser. */
    struct timespec pause = {0, 200000};
    long long i;

    if (argc < 5) {
        fprintf(stderr, "usage: ticking <deadline> <budget> <monotonic id> <boottime id>\n");
        return 2;
    }
    deadline = atoll(argv[1]);
    budget = atoll(argv[2]);
    monotonic = (clockid_t)atoi(argv[3]);
    boottime = (clockid_t)atoi(argv[4]);

    for (i = 0; i < budget; i++) {
        struct timespec wall, mono, boot;
        clock_gettime(CLOCK_REALTIME, &wall);
        clock_gettime(monotonic, &mono);
        clock_gettime(boottime, &boot);
        printf("tick=%lld %lld %lld\n", nanos(&wall), nanos(&mono), nanos(&boot));
        if (nanos(&wall) >= deadline) {
            fflush(stdout);
            return 0;
        }
        nanosleep(&pause, NULL);
    }
    fflush(stdout);
    return 1;
}
