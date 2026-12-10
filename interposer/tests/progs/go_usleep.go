// Sleeps through C's usleep, the call the Go runtime pauses its own threads with on macOS, and
// reports how long the sleep took on the program's monotonic clock. argv[1] is the sleep in
// microseconds.
package main

/*
#include <unistd.h>
*/
import "C"

import (
	"fmt"
	"os"
	"strconv"
	"time"
)

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: go_usleep <microseconds>")
		os.Exit(2)
	}
	micros, err := strconv.Atoi(os.Args[1])
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(2)
	}
	start := time.Now()
	C.usleep(C.useconds_t(micros))
	fmt.Printf("go.slept=%d\n", time.Since(start).Nanoseconds())
}
