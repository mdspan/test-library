/* What `gettimeofday` writes to the obsolete timezone argument, and what `ftime`, where it exists,
   writes to its two zone fields. The fields start with values no zone has, so a call that leaves
   them unwritten is visible. Preloaded, so the same program runs without the library.

   Reports `rc`, `minuteswest`, and `dsttime` for the libc call. On Linux the call is repeated
   under `sys.` through `syscall()`, which the kernel answers whatever libc's own function does
   with the argument. `ftime` is reported under `ftime.`. `sys.available` and `ftime.available`
   say whether each call was made. */
#define _GNU_SOURCE
#include <stdio.h>
#include <sys/time.h>
#ifdef __linux__
#include <sys/syscall.h>
#include <unistd.h>

/* glibc dropped <sys/timeb.h> at 2.33 and kept the symbol, so the shape is declared here. */
struct timeb {
    time_t time;
    unsigned short millitm;
    short timezone;
    short dstflag;
};

extern int ftime(struct timeb *tp);
#endif
#ifdef __APPLE__
/* macOS keeps both the header and the function, obsolete as they are. */
#include <sys/timeb.h>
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
#if defined(__linux__) || defined(__APPLE__)
    {
        struct timeb tb;
        tb.timezone = 12345;
        tb.dstflag = 678;
        printf("ftime.available=1\n");
        printf("ftime.rc=%d\n", ftime(&tb));
        printf("ftime.timezone=%d\n", tb.timezone);
        printf("ftime.dstflag=%d\n", tb.dstflag);
    }
#else
    printf("ftime.available=0\n");
#endif
    return 0;
}
