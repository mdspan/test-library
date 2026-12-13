/*
 * A slow hook: answers every wall clock read with one fixed instant after sleeping 2 ms inside the
 * call, so a program with many threads has many of them inside the hook at once.
 *
 * The sleep is the hook's own call, so it skips this hook and reaches the timekeeper.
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
