/* What `gettimeofday` leaves in the obsolete timezone a program hands it. The two fields start out
   holding values no zone has, so a call that leaves them alone shows as one.

   Preloaded rather than linked against the library, so the same program runs without it.

   `rc` is what the call answered, and `minuteswest` and `dsttime` the two fields after it. On
   Linux the same call is made again by number, through `syscall()`, which the kernel answers
   whatever libc's own function does with the argument, and reported under `sys.`;
   `sys.available` says whether it was. */
#define _GNU_SOURCE
#include <stdio.h>
#include <sys/time.h>
#ifdef __linux__
#include <sys/syscall.h>
#include <unistd.h>
#endif

int main(void) {
    struct timeval tv;
    struct timezone tz;

    tz.tz_minuteswest = 12345;
    tz.tz_dsttime = 678;
    printf("rc=%d\n", gettimeofday(&tv, &tz));
    printf("minuteswest=%d\n", tz.tz_minuteswest);
    printf("dsttime=%d\n", tz.tz_dsttime);
#ifdef __linux__
    tz.tz_minuteswest = 12345;
    tz.tz_dsttime = 678;
    printf("sys.available=1\n");
    printf("sys.rc=%ld\n", syscall(SYS_gettimeofday, &tv, &tz));
    printf("sys.minuteswest=%d\n", tz.tz_minuteswest);
    printf("sys.dsttime=%d\n", tz.tz_dsttime);
#else
    printf("sys.available=0\n");
#endif
    return 0;
}
