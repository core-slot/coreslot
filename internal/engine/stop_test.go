//go:build unix

package engine

import (
	"context"
	"errors"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/core-slot/coreslot/internal/memsample"
	"github.com/core-slot/coreslot/internal/wire"
)

// procsSeam replaces the process table with procs (ok false: unreadable) until the test ends.
func procsSeam(t *testing.T, procs map[int]memsample.Proc, ok bool) {
	t.Helper()
	saved := listProcs
	t.Cleanup(func() { listProcs = saved })
	listProcs = func() (map[int]memsample.Proc, bool) { return procs, ok }
}

// stoppable is a live hold of this process whose body marks it a victim, and its id.
func stoppable(t *testing.T, e *Engine) (*Grant, wire.ID) {
	t.Helper()
	g := hold(t, e, need(256))
	if err := g.UpdateHold(func(h *wire.Hold) { h.Victim = true }); err != nil {
		t.Fatal(err)
	}
	return g, holdID(t, g)
}

// startedAt is a process table that lists pid as started at startNS.
func startedAt(pid int, startNS int64) map[int]memsample.Proc {
	return map[int]memsample.Proc{pid: {StartNS: startNS}}
}

// A pid listed as started 2 s after the hold's start was reused by another process: the stop is
// refused and no pid comes back to signal. Mutation: dropping the memsample.Alive term from the
// owner check returns the reused pid.
func TestStopRefusesReusedPID(t *testing.T) {
	e := newEngine(t, newStateDir(t, ""), nil)
	_, id := stoppable(t, e)
	procsSeam(t, startedAt(id.PID, int64(id.OrderKey)+int64(2*time.Second)), true)
	pid, err := e.StopContext(context.Background(), id)
	if !errors.Is(err, ErrNotOwner) || !strings.Contains(err.Error(), "started after the hold") || pid != 0 {
		t.Fatalf("StopContext = %d, %v; want ErrNotOwner naming a later start, and no pid", pid, err)
	}
}

// A process table that cannot be read fails closed: the stop is refused and no pid comes back.
// Mutation: skipping the owner check when the listing fails, as Snapshot does, returns the pid.
func TestStopFailsClosedWithoutListing(t *testing.T) {
	e := newEngine(t, newStateDir(t, ""), nil)
	_, id := stoppable(t, e)
	procsSeam(t, nil, false)
	pid, err := e.StopContext(context.Background(), id)
	if !errors.Is(err, ErrNotOwner) || !strings.Contains(err.Error(), "the process table cannot be read") || pid != 0 {
		t.Fatalf("StopContext = %d, %v; want ErrNotOwner for the unread table, and no pid", pid, err)
	}
}

// Each other refusal returns no pid, and none is a state error. Mutations: dropping the victim
// term returns the pid in "not a victim"; dropping the child_exited term in "child exited";
// dropping the format check in "another format"; dropping the pid floor returns pid 1 in "pid 1"
// (the table lists it as started before the hold, as init is).
func TestStopRefusals(t *testing.T) {
	for _, c := range []struct {
		name  string
		setup func(t *testing.T, dir string, e *Engine, g *Grant)
		want  error
	}{
		{"not a victim", func(t *testing.T, dir string, e *Engine, g *Grant) {
			if err := g.UpdateHold(func(h *wire.Hold) { h.Victim = false }); err != nil {
				t.Fatal(err)
			}
		}, ErrNotStoppable},
		{"child exited", func(t *testing.T, dir string, e *Engine, g *Grant) {
			if err := g.UpdateHold(func(h *wire.Hold) { h.ChildExited = true }); err != nil {
				t.Fatal(err)
			}
		}, ErrNotStoppable},
		{"another format", func(t *testing.T, dir string, e *Engine, g *Grant) { writeFormat(t, dir, foreignFormat) }, ErrRefused},
	} {
		t.Run(c.name, func(t *testing.T) {
			dir := newStateDir(t, "")
			e := newEngine(t, dir, nil)
			g, id := stoppable(t, e)
			c.setup(t, dir, e, g)
			procsSeam(t, startedAt(id.PID, int64(id.OrderKey)), true)
			pid, err := e.StopContext(context.Background(), id)
			if !errors.Is(err, c.want) || pid != 0 {
				t.Fatalf("StopContext = %d, %v; want %v and no pid", pid, err, c.want)
			}
			if _, isState := StateReason(err); isState {
				t.Errorf("%v is classed as a state error", err)
			}
		})
	}

	t.Run("no such hold", func(t *testing.T) {
		dir := newStateDir(t, "")
		e := newEngine(t, dir, nil)
		stoppable(t, e)
		dead, _ := wire.ParseName(filepath.Base(holdPath(t, dir, 512)))
		procsSeam(t, startedAt(dead.PID, int64(dead.OrderKey)), true)
		for _, id := range []wire.ID{{OrderKey: 1, PID: 4711, Seq: 1}, dead} {
			if pid, err := e.StopContext(context.Background(), id); !errors.Is(err, ErrNoHold) || pid != 0 {
				t.Errorf("%s: StopContext = %d, %v; want ErrNoHold and no pid", id, pid, err)
			}
		}
	})

	t.Run("pid 1", func(t *testing.T) {
		dir := newStateDir(t, "")
		e := newEngine(t, dir, nil)
		h := wire.Hold{Label: "init", PID: 1, StartNS: int64(time.Hour), NeedMiB: 128, Victim: true}
		p := writeHold(t, dir, h)
		startHelper(t, "lock", dir, p)
		id, _ := wire.ParseName(filepath.Base(p))
		procsSeam(t, startedAt(1, 0), true)
		if pid, err := e.StopContext(context.Background(), id); !errors.Is(err, ErrNotOwner) || pid != 0 {
			t.Errorf("StopContext = %d, %v; want ErrNotOwner and no pid", pid, err)
		}
	})
}

// A stoppable hold whose pid the table lists as started within the second's slack after its start
// gives its pid to signal. Mutation: comparing the listed start with start_ns without the slack
// (instead of memsample.Alive) refuses it.
func TestStopReturnsTheRunsPID(t *testing.T) {
	e := newEngine(t, newStateDir(t, ""), nil)
	_, id := stoppable(t, e)
	procsSeam(t, startedAt(id.PID, int64(id.OrderKey)+int64(time.Second)), true)
	if pid, err := e.StopContext(context.Background(), id); pid != id.PID || err != nil {
		t.Errorf("StopContext = %d, %v; want %d", pid, err, id.PID)
	}
}
