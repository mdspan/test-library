/* What `gettimeofday` leaves in the obsolete timezone a program hands it. The two fields start out
   holding values no zone has, so a call that leaves them alone shows as one.

   Preloaded rather than linked against the library, so the same program runs without it.

   `rc` is what the call answered, and `minuteswest` and `dsttime` the two fields after it. */
#include <stdio.h>
#include <sys/time.h>

int main(void) {
    struct timeval tv;
    struct timezone tz;

    tz.tz_minuteswest = 12345;
    tz.tz_dsttime = 678;
    printf("rc=%d\n", gettimeofday(&tv, &tz));
    printf("minuteswest=%d\n", tz.tz_minuteswest);
    printf("dsttime=%d\n", tz.tz_dsttime);
    return 0;
}
