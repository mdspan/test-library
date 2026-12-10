/* A caller built against the FreeBSD 11 ABI. A Rust program built with an older `libc` crate is
   such a caller on every later release too.

   FreeBSD 12 widened `struct stat` and `struct kevent`, and libc keeps the functions of the
   narrower structs under the versions programs built before it name: `stat@FBSD_1.0` and
   `kevent@FBSD_1.0`. This calls both under those versions, each into a buffer the size of the
   narrower struct, followed by guard bytes that any write past that struct changes.

   `older.stat.rc` and `older.kevent.rc` are what the calls answered: 0, and the one timer event
   the queue was armed with. `older.stat.intact` and `older.kevent.intact` are 1 when nothing past
   the narrower struct was written. */
#include <sys/types.h>
#include <sys/event.h>
#include <sys/time.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

/* The two functions of the narrower structs, each under the version libc exports it by. */
__asm__(".symver stat_of_11, stat@FBSD_1.0");
__asm__(".symver kevent_of_11, kevent@FBSD_1.0");
int stat_of_11(const char *path, void *buf);
int kevent_of_11(int kq, const void *changes, int nchanges, void *events, int nevents,
                 const struct timespec *timeout);

/* An event as FreeBSD 11 laid it out, 32 bytes where the current one is 64. */
struct kevent_of_11 {
    uintptr_t ident;
    short filter;
    unsigned short flags;
    unsigned int fflags;
    intptr_t data;
    void *udata;
};

/* The narrower `struct stat` is 120 bytes and the current one 224, so a byte from here on is one
   only the current one reaches. */
#define PAST_THE_NARROWER_STAT 160

#define GUARD 0xA5

/* Whether every byte of `area` from `from` on is still the guard it was filled with. */
static int intact(const unsigned char *area, size_t from, size_t length) {
    size_t index;

    for (index = from; index < length; index++) {
        if (area[index] != GUARD) {
            return 0;
        }
    }
    return 1;
}

int main(void) {
    unsigned char area[512];
    struct kevent_of_11 change;
    struct timespec patience = {5, 0};
    int queue;

    memset(area, GUARD, sizeof area);
    printf("older.stat.rc=%d\n", stat_of_11("/", area));
    printf("older.stat.intact=%d\n", intact(area, PAST_THE_NARROWER_STAT, sizeof area));

    queue = kqueue();
    if (queue < 0) {
        return 3;
    }
    /* A timer ten milliseconds off, so the wait comes back with one event. */
    memset(&change, 0, sizeof change);
    change.ident = 1;
    change.filter = EVFILT_TIMER;
    change.flags = EV_ADD | EV_ONESHOT;
    change.data = 10;
    memset(area, GUARD, sizeof area);
    printf("older.kevent.rc=%d\n", kevent_of_11(queue, &change, 1, area, 1, &patience));
    printf("older.kevent.intact=%d\n", intact(area, sizeof change, sizeof area));
    close(queue);
    return 0;
}
