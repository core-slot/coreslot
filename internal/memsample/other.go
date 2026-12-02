//go:build !darwin && !linux

package memsample

import (
	"fmt"
	"runtime"
)

// readHost is implemented on macOS and Linux only; elsewhere it is an error.
func readHost() (HostReading, error) {
	return HostReading{}, fmt.Errorf("the machine's readings are not implemented on %s", runtime.GOOS)
}

// footprint is implemented on macOS and Linux only; elsewhere it reads nothing.
func footprint(int) (kib, shmKiB int64, ok bool) { return 0, 0, false }

// Headroom is implemented on macOS and Linux only; elsewhere it reads nothing.
func Headroom() (mib int64, ok bool) { return 0, false }

// Listing is implemented on macOS and Linux only; elsewhere it reads nothing.
func Listing() (map[int]Proc, bool) { return nil, false }

// Parts is implemented on macOS and Linux only; elsewhere it reads nothing.
func Parts() (parts map[string]int64, pressure int, ok bool) { return nil, 0, false }
