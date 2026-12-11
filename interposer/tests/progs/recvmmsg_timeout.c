/* What `recvmmsg` leaves in its timeout when it receives nothing: refused for a descriptor that is
   no socket, and with nothing waiting on a socket it may not block on. The kernel writes the time
   not waited back only once a message has come, so in each the program's struct stays as it was
   written, which a case holds against the run without the library. `far` is a timeout longer than
   the library can count, whose `left` overflows and whose seconds stand on their own. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>

static void report(const char *name, int answer, const struct timespec *left) {
    printf("%s.rc=%d\n", name, answer);
    printf("%s.errno=%d\n", name, answer < 0 ? errno : 0);
    printf("%s.left=%lld\n", name, (long long)left->tv_sec * 1000000000LL + left->tv_nsec);
}

int main(void) {
    int pair[2];
    char byte;
    struct iovec iov = {&byte, 1};
    struct mmsghdr message;
    struct timespec timeout;
    memset(&message, 0, sizeof message);
    message.msg_hdr.msg_iov = &iov;
    message.msg_hdr.msg_iovlen = 1;
    if (socketpair(AF_UNIX, SOCK_DGRAM, 0, pair) != 0) {
        perror("socketpair");
        return 1;
    }

    timeout.tv_sec = 5;
    timeout.tv_nsec = 7;
    errno = 0;
    report("nothing_waiting", recvmmsg(pair[0], &message, 1, MSG_DONTWAIT, &timeout), &timeout);

    timeout.tv_sec = 5;
    timeout.tv_nsec = 7;
    errno = 0;
    report("no_socket", recvmmsg(-1, &message, 1, 0, &timeout), &timeout);

    /* Longer than a count of nanoseconds spans, which no conversion carries there and back. */
    timeout.tv_sec = 20000000000;
    timeout.tv_nsec = 7;
    errno = 0;
    report("far", recvmmsg(-1, &message, 1, 0, &timeout), &timeout);
    printf("far.seconds=%lld\n", (long long)timeout.tv_sec);
    return 0;
}
