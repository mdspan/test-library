// Reads the clocks a Go program reads. The runtime skips libc for all of them: `time.Now` reads
// the clock the runtime's own way, and `os.Stat` and the kernel side of a sleep are raw system
// calls.
//
// argv[1] picks the mode: `now` reports the wall clock and a monotonic span; `stat <dir>` the
// timestamp read back from a file just written; `sleep <ms>` the span the runtime measured across
// a sleep; `rates <ms>` how far the wall clock and the monotonic clock each move across one faked
// span; `threads <n> <reads>` the range of wall readings on n threads at once and how often a
// thread's monotonic clock stepped back; `signals <reads>` reads the wall clock that many times
// while the process signals itself without pause.
package main

import (
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"runtime/pprof"
	"strconv"
	"sync"
	"syscall"
	"time"
)

// The signals mode reads on the main thread, which receives a signal sent to the process whenever
// it is running and not blocking the signal. A goroutine is certain to run there only when locked
// before main starts.
func init() {
	if len(os.Args) > 1 && os.Args[1] == "signals" {
		runtime.LockOSThread()
	}
}

func main() {
	// A profiling run turns on CPU profiling. SIGPROF then fires about a hundred times a second and
	// the runtime's handler reads the clock, so a sample taken during a read exercises the shim's
	// reentrancy guard. The profile is discarded.
	if os.Getenv("TIMEWARP_TEST_GO_PROFILE") != "" {
		if pprof.StartCPUProfile(io.Discard) == nil {
			defer pprof.StopCPUProfile()
		}
	}

	mode := "now"
	if len(os.Args) > 1 {
		mode = os.Args[1]
	}
	switch mode {
	case "now":
		now()
	case "stat":
		stat(argument(2))
	case "sleep":
		sleep(argument(2))
	case "rates":
		rates(argument(2))
	case "threads":
		threads(argument(2), argument(3))
	case "signals":
		signals(argument(2))
	default:
		fmt.Fprintf(os.Stderr, "unknown mode %q\n", mode)
		os.Exit(2)
	}
}

func argument(at int) string {
	if len(os.Args) <= at {
		fmt.Fprintf(os.Stderr, "this mode wants an argument\n")
		os.Exit(2)
	}
	return os.Args[at]
}

func number(text string) int {
	value, err := strconv.Atoi(text)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		os.Exit(2)
	}
	return value
}

// The wall clock, and a monotonic span the runtime measures for itself.
func now() {
	start := time.Now()
	spin := 0
	for time.Since(start) < time.Millisecond {
		spin++
	}
	fmt.Printf("go.now=%d\n", time.Now().UnixNano())
	fmt.Printf("go.since=%d\n", time.Since(start).Nanoseconds())
}

// A file written just now, and what the runtime says its modification time is.
func stat(dir string) {
	path := filepath.Join(dir, "written-by-go")
	if err := os.WriteFile(path, []byte("written\n"), 0o600); err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		os.Exit(2)
	}
	info, err := os.Stat(path)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		os.Exit(2)
	}
	fmt.Printf("go.now=%d\n", time.Now().UnixNano())
	fmt.Printf("go.stat=%d\n", info.ModTime().UnixNano())
}

// How far the wall clock and the runtime's monotonic clock each move across one faked span. The
// loop runs until the monotonic clock shows the span elapsed, so both cover the same genuine
// interval, and the distances differ by the ratio of the two families' rates.
func rates(milliseconds string) {
	span := time.Duration(number(milliseconds)) * time.Millisecond
	start := time.Now()
	wall := time.Now().UnixNano()
	for time.Since(start) < span {
	}
	fmt.Printf("go.rate.mono=%d\n", time.Since(start).Nanoseconds())
	fmt.Printf("go.rate.wall=%d\n", time.Now().UnixNano()-wall)
}

// A sleep, and the span the runtime measured across it on its own clock.
func sleep(milliseconds string) {
	asked := number(milliseconds)
	start := time.Now()
	time.Sleep(time.Duration(asked) * time.Millisecond)
	fmt.Printf("go.sleep.asked=%d\n", int64(asked)*int64(time.Millisecond))
	fmt.Printf("go.sleep.measured=%d\n", time.Since(start).Nanoseconds())
	fmt.Printf("go.now=%d\n", time.Now().UnixNano())
}

// The clock read on many threads at once, each goroutine locked to its own thread. Reports the
// earliest and latest wall reading, and how many times a thread's monotonic reading came before
// its previous one.
func threads(count, reads string) {
	n, r := number(count), number(reads)
	runtime.GOMAXPROCS(n)
	lows := make([]int64, n)
	highs := make([]int64, n)
	backs := make([]int, n)
	start := make(chan struct{})
	var ready, done sync.WaitGroup
	ready.Add(n)
	done.Add(n)
	for i := 0; i < n; i++ {
		go func(i int) {
			defer done.Done()
			runtime.LockOSThread()
			ready.Done()
			<-start
			last := time.Now()
			low, high := last.UnixNano(), last.UnixNano()
			for j := 0; j < r; j++ {
				now := time.Now()
				if now.Before(last) {
					backs[i]++
				}
				low, high = min(low, now.UnixNano()), max(high, now.UnixNano())
				last = now
			}
			lows[i], highs[i] = low, high
		}(i)
	}
	ready.Wait()
	close(start)
	done.Wait()
	low, high, back := lows[0], highs[0], 0
	for i := 0; i < n; i++ {
		low, high, back = min(low, lows[i]), max(high, highs[i]), back+backs[i]
	}
	fmt.Printf("go.threads.low=%d\n", low)
	fmt.Printf("go.threads.high=%d\n", high)
	fmt.Printf("go.threads.back=%d\n", back)
}

// The wall clock read repeatedly while another goroutine sends the process SIGURG without pause,
// so signals arrive during reads. SIGURG is the runtime's preemption signal, which it handles on
// every thread and otherwise ignores.
func signals(count string) {
	reads := number(count)
	done := make(chan struct{})
	sent := make(chan int)
	go func() {
		pid := os.Getpid()
		total := 0
		for {
			select {
			case <-done:
				sent <- total
				return
			default:
			}
			if syscall.Kill(pid, syscall.SIGURG) == nil {
				total++
			}
		}
	}()
	var last time.Time
	for i := 0; i < reads; i++ {
		last = time.Now()
	}
	close(done)
	fmt.Printf("go.signals.sent=%d\n", <-sent)
	fmt.Printf("go.signals.reads=%d\n", reads)
	fmt.Printf("go.now=%d\n", last.UnixNano())
}
