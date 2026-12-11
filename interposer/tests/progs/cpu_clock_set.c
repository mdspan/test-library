/* Sets CPU clocks clock_getcpuclockid hands out, which no family holds, to a nanosecond count a
   second long, so a case can hold the answer against the one libc gives without the library: glibc
   refuses the value before the kernel refuses the clock. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <time.h>
#include <unistd.h>

static void set(const char *name, clockid_t clock) {
    struct timespec ts = {0, 1000000000L};
    errno = 0;
    int answer = clock_settime(clock, &ts);
    printf("%s.result=%d\n", name, answer);
    printf("%s.errno=%d\n", name, answer != 0 ? errno : 0);
}

int main(void) {
    clockid_t clock;
    if (clock_getcpuclockid(0, &clock) == 0) {
        set("own", clock);
    }
    if (clock_getcpuclockid(getppid(), &clock) == 0) {
        set("parent", clock);
    }
    return 0;
}
