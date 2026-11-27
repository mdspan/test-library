/* The longest alarm an unsigned count of seconds names: more seconds than the interval timer under
   `alarm` takes on a platform whose kernel caps them, which refuses the arm there.

   Preloaded rather than linked against the library, so the same program runs without it.

   `alarm` is what the arm answered, and `left` what cancelling the alarm then said it had left. */
#include <limits.h>
#include <stdio.h>
#include <unistd.h>

int main(void) {
    printf("alarm=%u\n", alarm(UINT_MAX));
    printf("left=%u\n", alarm(0));
    return 0;
}
