// Reads the clock the two ways one process can on FreeBSD, repeatedly: through the Go runtime's
// clock fallback routines, and through libc (by cgo), which the library interposes. With the
// timekeep auxiliary-vector entry withheld, both reach the library's one read path, so the two
// readings move together when a case changes the session.
//
// argv[1] is the most pairs to print, argv[2] the microseconds to pause between them. The pause
// is faketime.
package main

/*
#include <time.h>

static long long libc_realtime(void) {
    struct timespec ts;

    if (clock_gettime(CLOCK_REALTIME, &ts) != 0) {
        return 0;
    }
    return (long long)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}
*/
import "C"

import (
	"bufio"
	"fmt"
	"io"
	"os"
	"runtime/pprof"
	"strconv"
	"time"
)

func main() {
	// A profiling run turns on CPU profiling, so that SIGPROF lands during clock reads and
	// exercises the shim's reentrancy guard. The profile is discarded.
	if os.Getenv("TIMEWARP_TEST_GO_PROFILE") != "" {
		if pprof.StartCPUProfile(io.Discard) == nil {
			defer pprof.StopCPUProfile()
		}
	}

	count := argument(1, 20000)
	pause := time.Duration(argument(2, 200)) * time.Microsecond
	out := bufio.NewWriter(os.Stdout)

	for taken := 0; taken < count; taken++ {
		fallback := time.Now().UnixNano()
		libc := int64(C.libc_realtime())
		fmt.Fprintf(out, "pair=%d %d\n", fallback, libc)
		// Flushed per pair, so a case watching from outside sees the readings as they are taken.
		if out.Flush() != nil {
			return
		}
		time.Sleep(pause)
	}
}

func argument(at int, fallback int) int {
	if len(os.Args) <= at {
		return fallback
	}
	value, err := strconv.Atoi(os.Args[at])
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		os.Exit(2)
	}
	return value
}
