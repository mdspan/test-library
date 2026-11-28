/*
 * Records which functions a wall-clock read arrived as, and declines every call, so the program's
 * own readings stay the keeper's.
 *
 * The first word of the arena is the record: bit N is set once the function the ABI numbers N has
 * carried a reading of CLOCK_REALTIME towards the program.
 */
#include <stdint.h>
#include <time.h>

#include "libtimewarp_hook.h"

int32_t libtimewarp_hook(const struct libtimewarp_call *call, int64_t *out) {
    int64_t *seen = (int64_t *)call->arena;

    (void)out;
    if (seen != NULL && call->size >= sizeof *seen &&
        call->kind == LIBTIMEWARP_INSTANT_TO_FAKE && call->clock == CLOCK_REALTIME &&
        call->func < 63) {
        *seen |= (int64_t)1 << call->func;
    }
    return LIBTIMEWARP_DECLINED;
}
