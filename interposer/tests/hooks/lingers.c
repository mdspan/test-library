/*
 * A hook that is slow to answer: it answers every wall clock read with one fixed instant, after
 * staying inside the call for a couple of milliseconds.
 *
 * A hook that steps its callers with a simulator holds each of them inside the call the same way,
 * so a program with many threads has many of them inside the hook at once. The sleep is a call of
 * the hook's own, so it skips this hook and reaches the timekeeper.
 */
#include <stdint.h>
#include <time.h>

#include "libtimewarp_hook.h"

/* 2020-01-01T00:00:00Z, which no clock of the machine running the suite shows. */
#define ANSWER_NS 1577836800000000000LL

int32_t libtimewarp_hook(const struct libtimewarp_call *call, int64_t *out) {
    struct timespec inside = {0, 2000000};

    if (call->kind != LIBTIMEWARP_INSTANT_TO_FAKE || call->clock != CLOCK_REALTIME) {
        return LIBTIMEWARP_DECLINED;
    }
    nanosleep(&inside, NULL);
    *out = ANSWER_NS;
    return LIBTIMEWARP_HANDLED;
}
