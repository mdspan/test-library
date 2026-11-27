/* Answers every sleep and timeout with a genuine duration below zero, which no call can be asked
   to wait, and declines everything else. */
#include <stdint.h>

#include "libtimewarp_hook.h"

int32_t libtimewarp_hook(const struct libtimewarp_call *call, int64_t *out) {
    if (call->kind != LIBTIMEWARP_DURATION_TO_GENUINE) {
        return LIBTIMEWARP_DECLINED;
    }
    if (call->func < LIBTIMEWARP_FUNC_NANOSLEEP || call->func >= LIBTIMEWARP_FUNC_SETITIMER) {
        return LIBTIMEWARP_DECLINED;
    }
    *out = -5000000;
    return LIBTIMEWARP_HANDLED;
}
