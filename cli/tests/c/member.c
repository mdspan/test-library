/* A process of a faked tree for the tool to find. It carries the session path in its environment,
   writes "up" once its code runs, and then sleeps until the case that started it kills it.

   Built by the suite, because macOS withholds the environment of a protected system binary from
   other processes. */
#include <unistd.h>

int main(void) {
    if (write(STDOUT_FILENO, "up\n", 3) != 3) {
        return 1;
    }
    sleep(30);
    return 0;
}
