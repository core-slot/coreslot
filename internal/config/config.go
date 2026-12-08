// Package config reads coreslot's configuration and the machine's memory (PROTOCOL.md section 5).
package config

import (
	"errors"
	"fmt"
	"io/fs"
	"math"
	"strconv"

	"github.com/BurntSushi/toml"

	"github.com/core-slot/coreslot/internal/memsample"
	"github.com/core-slot/coreslot/internal/spec"
	"github.com/core-slot/coreslot/internal/state"
	"github.com/core-slot/coreslot/internal/testhooks"
	"github.com/core-slot/coreslot/internal/watch"
)

// MarginMiB is the memory admission always keeps free beyond every job's need. Not calibrated: a
// round value (calibration/README.md has what the records show).
const MarginMiB = 1024

// DefaultReserveMiB is [memory] reserve when absent: the extra kept free on top of the margin.
const DefaultReserveMiB = 0

// Config is a parsed configuration file.
type Config struct {
	// ReserveMiB is what admission keeps free: MarginMiB plus [memory] reserve. This client keeps
	// no level share: it reads [memory] level as max.
	ReserveMiB     int64
	WindowsWarning bool         // [platform] windows_warning, default true
	Watch          watch.Config // [watch]
	// TelemetryEnabled is [telemetry] enabled. It also turns Watch.SampleLog on, which then means
	// "sample", not only the key of that name.
	TelemetryEnabled bool
	// DockerEnabled is [docker] enabled, default true: the read-only Docker display and its
	// readings. A value that is no boolean reads as off, with a warning.
	DockerEnabled bool
	// TrimWindowS is [watch] trim_window_s: the seconds of readings a trimmed hold's reservation
	// looks back over, from 2 to 3600, state.TrimWindowS by default. A value out of range or no
	// number reads as the default, with a warning.
	TrimWindowS int64
	// Warnings are what a lenient key made of a value it could not use; Load never fails for them.
	Warnings []string
	// Mode says where Watch.Observe came from, as the engine sets it (PROTOCOL.md section 7.15):
	// Source is "config" or "override", UntilNS an override's end (0 for until removed, or none),
	// and ConfiguredObserve the configuration's own mode. Load leaves it zero.
	Mode struct {
		Source            string
		UntilNS           int64
		ConfiguredObserve bool
	}
}

// Error reports a configuration that cannot be read or is invalid: a state error. Err is the
// error that made it unreadable, nil for an invalid one; errors.Is and errors.As see through it.
type Error struct {
	Path string
	Msg  string
	Err  error
}

func (e *Error) Error() string { return fmt.Sprintf("configuration %s: %s", e.Path, e.Msg) }

// Unwrap returns the error that made the configuration unreadable, or nil.
func (e *Error) Unwrap() error { return e.Err }

// Machine is what admission reads of the machine: its physical memory and the memory the kernel
// can hand out without paging anything anonymous out, both in MiB. HeadroomOK is false when the
// headroom cannot be read.
type Machine struct {
	MemMiB      int64
	HeadroomMiB int64
	HeadroomOK  bool
}

// ReadMachine reads the machine's memory. The test hook's headroom replaces the kernel's.
func ReadMachine() (Machine, error) {
	total, err := memsample.Total()
	if err != nil {
		return Machine{}, err
	}
	m := Machine{MemMiB: total}
	if mib, set := testhooks.Headroom(); set {
		m.HeadroomMiB, m.HeadroomOK = mib, true
	} else {
		m.HeadroomMiB, m.HeadroomOK = memsample.Headroom()
	}
	return m, nil
}

// parseSize parses the size of key: a size spec.ParseBytes reads ("768M", "1.5G"), or an
// integer of GiB. 0 is allowed.
func parseSize(key string, v any) (int64, error) {
	var s string
	switch x := v.(type) {
	case string:
		s = x
	case int64:
		s = strconv.FormatInt(x, 10)
	default:
		return 0, fmt.Errorf(`%s %v (%T): want an integer of GiB or a size such as "768M"`, key, v, v)
	}
	mib, err := spec.ParseBytes(s)
	if err != nil {
		return 0, fmt.Errorf("%s: %v", key, err)
	}
	return mib, nil
}

func defaults() Config {
	return Config{ReserveMiB: MarginMiB + DefaultReserveMiB, WindowsWarning: true, Watch: watch.Defaults(), DockerEnabled: true,
		TrimWindowS: state.TrimWindowS}
}

// notRegularError is the reason of a configuration path that resolves to something but a regular
// file.
type notRegularError struct{ msg string }

func (e notRegularError) Error() string { return e.msg }

// Load reads the configuration at path, through symbolic links. A missing file, a dangling
// symlink included, is the defaults, with no error; an unreadable file, one that
// is not a regular file (a directory, a FIFO, a device; Load never blocks on it), or a malformed
// or invalid one is a *Error. Unknown tables and keys are ignored.
func Load(path string) (Config, error) {
	data, err := readRegular(path)
	if errors.Is(err, fs.ErrNotExist) {
		return defaults(), nil
	}
	if err != nil {
		return Config{}, &Error{Path: path, Msg: err.Error(), Err: err}
	}
	c, msg := parse(string(data))
	if msg != "" {
		return Config{}, &Error{Path: path, Msg: msg}
	}
	return c, nil
}

func parse(data string) (Config, string) {
	var raw map[string]any
	if _, err := toml.Decode(data, &raw); err != nil {
		return Config{}, err.Error()
	}
	c := defaults()
	if v, ok := raw["platform"]; ok {
		tbl, ok := v.(map[string]any)
		if !ok {
			return Config{}, "[platform] is not a table"
		}
		if w, ok := tbl["windows_warning"]; ok {
			b, ok := w.(bool)
			if !ok {
				return Config{}, "[platform] windows_warning: want a boolean"
			}
			c.WindowsWarning = b
		}
	}
	if v, ok := raw["memory"]; ok {
		tbl, ok := v.(map[string]any)
		if !ok {
			return Config{}, "[memory] is not a table"
		}
		if r, ok := tbl["reserve"]; ok {
			mib, err := parseSize("reserve", r)
			if err != nil {
				return Config{}, "[memory] " + err.Error()
			}
			c.ReserveMiB = MarginMiB + mib
		}
	}
	if v, ok := raw["watch"]; ok {
		tbl, ok := v.(map[string]any)
		if !ok {
			return Config{}, "[watch] is not a table"
		}
		if msg := parseWatch(tbl, &c.Watch); msg != "" {
			return Config{}, "[watch] " + msg
		}
		// A window a run cannot use falls back to the default and says so: it must not make an
		// admission fail.
		if v, ok := tbl["trim_window_s"]; ok {
			if s, ok := trimWindow(v); ok {
				c.TrimWindowS = s
			} else {
				c.Warnings = append(c.Warnings, fmt.Sprintf("[watch] trim_window_s %v: want a number of seconds from 2 to 3600: the window is %d s",
					v, state.TrimWindowS))
			}
		}
	}
	// A telemetry that is no table, or an enabled that is no boolean, reads as off: the switch
	// of an opt-in recorder must not make an admission fail.
	if tbl, ok := raw["telemetry"].(map[string]any); ok {
		c.TelemetryEnabled, _ = tbl["enabled"].(bool)
	}
	c.Watch.SampleLog = c.Watch.SampleLog || c.TelemetryEnabled
	// Likewise for [docker]: a wrong value switches the display off and says so, and admission goes on.
	if v, ok := raw["docker"]; ok {
		tbl, isTbl := v.(map[string]any)
		e, has := tbl["enabled"]
		b, isBool := e.(bool)
		switch {
		case !isTbl:
			c.DockerEnabled = false
			c.Warnings = append(c.Warnings, "[docker] is not a table: the Docker features are off")
		case isBool:
			c.DockerEnabled = b
		case has:
			c.DockerEnabled = false
			c.Warnings = append(c.Warnings, "[docker] enabled: want a boolean: the Docker features are off")
		}
	}
	return c, ""
}

// trimWindow is v as a trim window: a number from 2 to 3600, rounded up to a whole second.
func trimWindow(v any) (int64, bool) {
	var s float64
	switch n := v.(type) {
	case int64:
		s = float64(n)
	case float64:
		s = n
	default:
		return 0, false
	}
	if !(s >= 2 && s <= 3600) { // NaN too
		return 0, false
	}
	return int64(math.Ceil(s)), true
}

// parseWatch reads the keys of [watch] into w: mode, sample_log, floor (a size above 0), the
// thresholds, numbers above 0, and the waits, numbers not below 0 (0 waits not at all).
func parseWatch(tbl map[string]any, w *watch.Config) string {
	if v, ok := tbl["mode"]; ok {
		if v != "enforce" && v != "observe" {
			return fmt.Sprintf(`mode %v: want "enforce" or "observe"`, v)
		}
		w.Observe = v == "observe"
	}
	if v, ok := tbl["sample_log"]; ok {
		if w.SampleLog, ok = v.(bool); !ok {
			return "sample_log: want a boolean"
		}
	}
	if v, ok := tbl["floor"]; ok {
		mib, err := parseSize("floor", v)
		if err != nil {
			return err.Error()
		}
		if mib == 0 {
			return "floor: want a size above 0"
		}
		w.FloorMiB = mib
	}
	for key, p := range map[string]*float64{"yellow_points": &w.YellowPoints, "red_points": &w.RedPoints,
		"red_samples": &w.RedSamples, "gate_pages_s": &w.GatePagesPerS, "calm_s": &w.CalmS,
		"post_kill_s": &w.PostKillS, "spacing_s": &w.SpacingS} {
		switch n := tbl[key].(type) {
		case nil:
		case int64:
			*p = float64(n)
		case float64:
			*p = n
		default:
			return key + ": want a number"
		}
		switch wait := p == &w.CalmS || p == &w.PostKillS || p == &w.SpacingS; {
		case wait && !(*p >= 0):
			return key + ": want a number not below 0"
		case !wait && !(*p > 0):
			return key + ": want a number above 0"
		}
	}
	return ""
}
