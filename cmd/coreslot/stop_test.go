//go:build unix

package main

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/core-slot/coreslot/internal/store"
	"github.com/core-slot/coreslot/internal/wire"
	"golang.org/x/sys/unix"
)

// stopIn runs stopCommand in this process against dir.
func stopIn(t *testing.T, dir string, args ...string) (code int, stdout, stderr string) {
	t.Helper()
	t.Setenv("CORESLOT_STATE_DIR", dir)
	stdout, stderr = capture(t, func(io IO) { code = stopCommand(args, io) })
	return code, stdout, stderr
}

// sleeper starts `sleep 60` in a process group of its own, killed with it when the test ends: the
// only process a stop test signals.
func sleeper(t *testing.T) *exec.Cmd {
	t.Helper()
	cmd := exec.Command("sleep", "60")
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = unix.Kill(-cmd.Process.Pid, unix.SIGKILL)
		_ = cmd.Wait()
	})
	return cmd
}

// lockedHold writes h into dir's holds/ and holds its lock until the test ends, so that it is live
// whatever its pid; it returns the hold's id.
func lockedHold(t *testing.T, dir string, h wire.Hold) string {
	t.Helper()
	body, err := wire.Encode(h)
	if err != nil {
		t.Fatal(err)
	}
	name := wire.HoldName(h.StartNS, h.PID, 1, h.Label)
	p := filepath.Join(dir, store.HoldsDir, name)
	if err := os.MkdirAll(filepath.Dir(p), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(p, body, 0o600); err != nil {
		t.Fatal(err)
	}
	f, err := os.Open(p)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { f.Close() })
	if err := unix.Flock(int(f.Fd()), unix.LOCK_EX|unix.LOCK_NB); err != nil {
		t.Fatal(err)
	}
	id, _ := wire.ParseName(name)
	return id.String()
}

// The one real signal: a stoppable hold whose pid is the test's own sleep, which started before
// the hold's start_ns, gets SIGTERM through the kernel, exit 0. Mutation: sending SIGKILL instead
// of SIGTERM reaps the sleep killed by SIGKILL.
func TestStopSignalsTheRunsProcess(t *testing.T) {
	dir := budgetDir(t, 512)
	cmd := sleeper(t)
	pid := cmd.Process.Pid
	id := lockedHold(t, dir, wire.Hold{Label: "job", PID: pid, StartNS: time.Now().UnixNano(), NeedMiB: 128, Victim: true})
	code, stdout, stderr := stopIn(t, dir, id)
	if want := fmt.Sprintf("coreslot: sent SIGTERM to pid %d, the run of hold %s\n", pid, id); code != 0 || stdout != want {
		t.Fatalf("exit %d, stdout %q, stderr %q; want 0 and %q", code, stdout, stderr, want)
	}
	done := make(chan struct{})
	go func() { _ = cmd.Wait(); close(done) }()
	select {
	case <-done:
	case <-time.After(10 * time.Second):
		t.Fatal("the sleep was not ended within 10 s")
	}
	if ws := cmd.ProcessState.Sys().(syscall.WaitStatus); !ws.Signaled() || ws.Signal() != syscall.SIGTERM {
		t.Errorf("the sleep ended with %v; want SIGTERM", cmd.ProcessState)
	}
}

// Each refusal exits 75 with its own line and signals nothing: the test's sleep, the pid of every
// hold here, still runs. Mutations: handing the engine's refusals to commandFailed exits 70 for
// the first four; dropping the start-time check (StopContext) signals the sleep in "reused pid";
// dropping the format check signals it in "another format"; dropping the Exists check refuses "no
// state directory" with no such live hold; giving openEngine's error exitInternal exits 70 for
// "state error".
func TestStopCommandRefusals(t *testing.T) {
	cmd := sleeper(t)
	pid := cmd.Process.Pid
	stoppable := wire.Hold{Label: "job", PID: pid, StartNS: time.Now().UnixNano(), NeedMiB: 128, Victim: true}
	nobody := wire.ID{OrderKey: 1, PID: 2, Seq: 3}.String()
	for _, c := range []struct {
		name string
		hold func(h *wire.Hold) bool // false: no hold
		dir  func(t *testing.T, dir string)
		want string
	}{
		{"no such hold", nil, nil, "coreslot: stop refused: hold %s: no such live hold; nothing was sent\n"},
		{"child exited", func(h *wire.Hold) bool { h.ChildExited = true; return true }, nil,
			"coreslot: stop refused: hold %s: not stoppable (no victim, or its command has exited); nothing was sent\n"},
		{"not a victim", func(h *wire.Hold) bool { h.Victim = false; return true }, nil,
			"coreslot: stop refused: hold %s: not stoppable (no victim, or its command has exited); nothing was sent\n"},
		{"reused pid", func(h *wire.Hold) bool { h.StartNS -= int64(time.Hour); return true }, nil,
			"coreslot: stop refused: hold %s: not known to be the run's process: pid " + fmt.Sprint(pid) + " is gone or started after the hold; nothing was sent\n"},
		{"another format", func(h *wire.Hold) bool { return true }, func(t *testing.T, dir string) {
			if err := os.WriteFile(filepath.Join(dir, store.FormatFile), []byte(foreignFormat), 0o600); err != nil {
				t.Fatal(err)
			}
		}, fmt.Sprintf("coreslot: stop refused: state format %d is not supported; run coreslot doctor --reset\n", store.Format+1)},
	} {
		t.Run(c.name, func(t *testing.T) {
			dir := budgetDir(t, 512)
			id := nobody
			if h := stoppable; c.hold != nil && c.hold(&h) {
				id = lockedHold(t, dir, h)
			}
			if c.dir != nil {
				c.dir(t, dir)
			}
			code, stdout, stderr := stopIn(t, dir, id)
			want := c.want
			if strings.Contains(want, "%s") {
				want = fmt.Sprintf(want, id)
			}
			if code != 75 || stdout != "" || stderr != want {
				t.Errorf("exit %d, stdout %q, stderr %q; want 75 and %q", code, stdout, stderr, want)
			}
		})
	}
	if gone(t, pid)() {
		t.Fatal("a refused stop ended the sleep")
	}

	t.Run("no state directory", func(t *testing.T) {
		dir := filepath.Join(t.TempDir(), "never ran")
		code, _, stderr := stopIn(t, dir, nobody)
		if code != 75 || stderr != "coreslot: stop: no state directory yet (nothing has run), so no hold is live\n" {
			t.Errorf("exit %d, stderr %q; want 75 and no state directory", code, stderr)
		}
		if _, err := os.Lstat(dir); err == nil {
			t.Error("stop created the state directory")
		}
	})
	t.Run("state error", func(t *testing.T) {
		dir := stateDir(t, "")
		if err := os.Chmod(dir, 0o770); err != nil {
			t.Fatal(err)
		}
		if code, _, stderr := stopIn(t, dir, nobody); code != 75 || !strings.HasPrefix(stderr, "coreslot: stop refused: state error: ") {
			t.Errorf("exit %d, stderr %q; want 75 and a state error", code, stderr)
		}
	})
}

// A signal that fails is a refusal with the kernel's reason: ESRCH (the run exited meanwhile) and
// EPERM (not this user's process). killProc stands in for the kernel here and signals nothing.
// Mutation: leaving either errno out of stopCommand's refusals prints it through commandFailed,
// without "hold <id>:".
func TestStopSignalErrors(t *testing.T) {
	dir := budgetDir(t, 512)
	pid := sleeper(t).Process.Pid
	id := lockedHold(t, dir, wire.Hold{Label: "job", PID: pid, StartNS: time.Now().UnixNano(), NeedMiB: 128, Victim: true})
	saved := killProc
	t.Cleanup(func() { killProc = saved })
	for errno, why := range map[syscall.Errno]string{syscall.ESRCH: "no such process", syscall.EPERM: "operation not permitted"} {
		killProc = func(int, syscall.Signal) error { return errno }
		want := "coreslot: stop refused: hold " + id + ": " + why + "; nothing was sent\n"
		if code, _, stderr := stopIn(t, dir, id); code != 75 || stderr != want {
			t.Errorf("%v: exit %d, stderr %q; want 75 and %q", errno, code, stderr, want)
		}
	}
}

// stop takes exactly one hold id; anything else is a usage error that prints the usage, and
// --help prints it on stdout. Mutation: accepting a second argument → exit 75 for that case.
func TestStopUsage(t *testing.T) {
	dir := budgetDir(t, 512)
	id := wire.ID{OrderKey: 1, PID: 2, Seq: 3}.String()
	for _, args := range [][]string{nil, {id, id}, {"not-an-id"}, {"--bogus", id}} {
		if code, _, stderr := stopIn(t, dir, args...); code != 64 || !strings.Contains(stderr, stopUsage) {
			t.Errorf("%q: exit %d, stderr %q; want 64 and the usage", args, code, stderr)
		}
	}
	if code, stdout, _ := stopIn(t, dir, "--help"); code != 0 || stdout != stopUsage+"\n" {
		t.Errorf("--help: exit %d, stdout %q; want 0 and the usage", code, stdout)
	}
	if !strings.Contains(usage, "\n  stop ") {
		t.Errorf("the usage does not list stop:\n%s", usage)
	}
}
