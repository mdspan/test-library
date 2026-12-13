/* Arms `alarm(UINT_MAX)`: more seconds than the interval timer under `alarm` accepts on a platform
   whose kernel caps them. Preloaded, so the same program runs without the library.

   `alarm` is the arm's return value, and `left` the return value of the `alarm(0)` that cancels. */
#include <limits.h>
#include <stdio.h>
#include <unistd.h>

int main(void) {
    printf("alarm=%u\n", alarm(UINT_MAX));
    printf("left=%u\n", alarm(0));
    return 0;
}
