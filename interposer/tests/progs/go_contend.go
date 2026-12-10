// Contends for one channel from many goroutines on every thread the runtime runs, with no timer
// anywhere, so the runtime's locks are contended and its threads spin, yield, and steal work from
// one another. Prints `go.total=<n>`, the values received, once every sender is done.
package main

import (
	"fmt"
	"runtime"
	"sync"
)

// The senders, and the values each sends.
const (
	senders = 64
	each    = 20000
)

func main() {
	if runtime.NumCPU() < 4 {
		runtime.GOMAXPROCS(4)
	}
	values := make(chan int, 16)
	var sending sync.WaitGroup
	for s := 0; s < senders; s++ {
		sending.Add(1)
		go func() {
			defer sending.Done()
			for i := 0; i < each; i++ {
				values <- i
			}
		}()
	}
	go func() {
		sending.Wait()
		close(values)
	}()
	total := 0
	for range values {
		total++
	}
	fmt.Printf("go.total=%d\n", total)
}
