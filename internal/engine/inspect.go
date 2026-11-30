//go:build unix

package engine

import (
	"cmp"
	"context"
	"fmt"
	"slices"
	"time"

	"github.com/core-slot/coreslot/internal/memsample"
	"github.com/core-slot/coreslot/internal/spec"
	"github.com/core-slot/coreslot/internal/state"
	"github.com/core-slot/coreslot/internal/store"
	"github.com/core-slot/coreslot/internal/watch"
	"github.com/core-slot/coreslot/internal/wire"
)

// listProcs reads the process table for Snapshot's and StopContext's owner checks; tests replace it.
var listProcs = memsample.Listing

// Snapshot reads the state directory outside the section, so that it works while another
// client holds (or is stopped inside) the section, and writes nothing: it creates no file, not
// even admit.lock, and works on a store opened read-only over a directory that does not exist
// (StateDirExists is then false and everything else empty). Only a state error that makes the
// directory unreadable is returned; a malformed FORMAT, an invalid configuration and malformed
// or stray entries are reported in the Report.
func (e *Engine) Snapshot() (Report, error) {
	r := Report{StateDir: e.st.Dir(), StateDirExists: e.st.Exists(), Ignored: map[string]int{}}

	n, present, err := e.st.ReadFormat()
	// Format 0 is well-formed and names a format this document does not define (PROTOCOL.md
	// section 7.6), so Format alone cannot tell it from an absent FORMAT: FormatPresent does.
	r.FormatPresent = present
	switch {
	case err != nil:
		r.FormatError, r.FormatErr = err.Error(), err
	case !present:
		r.FormatUnderstood = true // the first entry writes format 7
	default:
		r.Format, r.FormatUnderstood = n, store.Understood(n)
	}
	g, err := e.st.ReadGen()
	if err != nil {
		return Report{}, err
	}
	r.Gen, r.ReconciledNS = g.N, g.ReconciledNS

	cfg, machine, memErr := e.reading()
	r.Config = cfg
	if memErr != nil {
		r.ConfigError, r.ConfigErr = reasonOf(memErr), memErr
	}

	tickets, ignored, err := e.st.List(store.QueueDir)
	if err != nil {
		return Report{}, err
	}
	r.Ignored[store.QueueDir] = ignored
	orders, ignored, err := e.orders()
	if err != nil {
		return Report{}, err
	}
	r.Ignored[store.OrderDir] = ignored
	notes, err := e.notes()
	if err != nil {
		return Report{}, err
	}
	// Queue order is the effective order (PROTOCOL.md section 9): an override's key, else the name's.
	slices.SortStableFunc(tickets, func(a, b store.Entry) int {
		ka, kb := orderKey(a.ID, orders), orderKey(b.ID, orders)
		switch {
		case ka.Less(kb):
			return -1
		case kb.Less(ka):
			return 1
		}
		return 0
	})
	// The first live ticket in queue order is the head the passing rule judges others by: its index
	// and restart are kept for its expected wait.
	head, headRestart := -1, false
	for _, en := range tickets {
		body, err := e.readBody(store.QueueDir, en.Name)
		if gone(err) {
			continue
		}
		if stray(err) {
			r.Ignored[store.QueueDir]++
			continue
		}
		if err != nil {
			return Report{}, err
		}
		tk, err := wire.DecodeTicket(body)
		if err != nil {
			r.Ignored[store.QueueDir]++
			continue
		}
		dead, err := e.st.Probe(store.QueueDir, en.Name)
		if gone(err) {
			continue
		}
		if stray(err) {
			r.Ignored[store.QueueDir]++
			continue
		}
		if err != nil {
			return Report{}, err
		}
		if !dead && head < 0 {
			head, headRestart = len(r.Tickets), tk.Restart
		}
		r.Tickets = append(r.Tickets, TicketInfo{Name: en.Name, ID: en.ID.String(), Label: tk.Label,
			PID: en.ID.PID, NeedMiB: tk.NeedMiB, CreatedNS: tk.CreatedNS,
			MtimeNS: en.MtimeNS, Dead: dead, DockerNeedMiB: tk.DockerNeedMiB, Noted: notes[en.Name]})
	}

	live, dead, ignored, err := holdListing(e.st, spec.ColdStartMiB(machine.MemMiB))
	if err != nil {
		return Report{}, err
	}
	r.Ignored[store.HoldsDir], r.DeadHolds = ignored, dead
	d, smp, at, watchErr := e.st.ReadWatch() // no readable watch.json is no sample
	now := e.clock.Realtime()                // one clock for the snapshot, after the reads it judges
	for _, h := range live {
		info := h.info(now)
		info.ChildExited, info.SampleAgeMS = h.body.ChildExited, sampleAgeMS(h.body.SampledNS, now)
		info.LeftS = holdLeftS(h.body, now)
		r.Holds = append(r.Holds, info)
		r.Mem.ReservedMiB += info.NeedMiB
	}
	if memErr == nil {
		r.Mem.HeadroomMiB, r.Mem.HeadroomOK, r.Mem.ReserveMiB = machine.HeadroomMiB, machine.HeadroomOK, cfg.ReserveMiB
	}
	var room int64 // 0 while the headroom is unread
	if memErr == nil && machine.HeadroomOK {
		r.Mem.Known = true
		room = state.Room(machine.HeadroomMiB, cfg.ReserveMiB, reservations(live, now))
		r.Mem.RoomMiB, r.Mem.FreeMiB, r.Mem.MachineMiB = room, max(0, room), machine.MemMiB
		r.Mem.RealFreeMiB = max(0, state.Room(machine.HeadroomMiB, cfg.ReserveMiB, nil))
	}
	// A live hold's lock outlives its owner only in a descendant that inherited the hold's
	// descriptor. An unreadable process table reports nothing: unknown is not exited. Pids 0 and 1,
	// the kernel's and init's, are never a run's.
	if procs, ok := listProcs(); ok {
		for i, h := range r.Holds {
			r.Holds[i].OwnerExited = h.PID < 2 || !memsample.Alive(procs, h.PID, h.StartNS)
			r.Holds[i].Stoppable = live[i].body.Victim && !r.Holds[i].OwnerExited && !h.ChildExited
		}
	}

	if head >= 0 && memErr == nil {
		readWatch := func() (watch.Detector, watch.Sample, int64, error) { return d, smp, at, watchErr }
		w, noPass := headWait(r.Tickets[head].NeedMiB, headRestart, live, room, now, machine.HeadroomOK, readWatch, cfg.Watch)
		r.Tickets[head].WaitS, r.Tickets[head].WaitKnown = w, noPass == ""
	}
	r.Watch = WatchInfo{Level: d.Level, Excess: d.Excess, SampledNS: at, Observe: cfg.Watch.Observe,
		Fresh: fresh(at, now), ModeSource: cmp.Or(cfg.Mode.Source, "config"), ModeUntilNS: cfg.Mode.UntilNS,
		ConfiguredObserve: cfg.Mode.ConfiguredObserve}
	for i, h := range r.Holds { // a listed run that found a container client since ignores the stop
		r.Watch.EnforceRoundLive = r.Watch.EnforceRoundLive || !d.Observed && live[i].body.Victim && slices.Contains(d.Stop, h.Name)
	}
	if r.Watch.Fresh { // the newest sample knows which jobs have a learned normal S; this client does not
		if next, _ := watch.StopList(smp.Jobs, d.Level == watch.Floor, 1, d.Kept, smp.Host.WallNS+now-at); len(next) > 0 {
			r.Watch.NextVictim = next[0]
		}
		for _, j := range smp.Jobs {
			if !j.Learned {
				r.Watch.Learning++
			}
		}
	}

	cancels, ignored, err := e.st.List(store.CancelDir)
	if err != nil {
		return Report{}, err
	}
	r.Ignored[store.CancelDir] = ignored
	for _, en := range cancels {
		r.Cancels = append(r.Cancels, en.Name)
	}
	starts, ignored, err := e.st.List(store.StartDir)
	if err != nil {
		return Report{}, err
	}
	r.Ignored[store.StartDir] = ignored
	for _, en := range starts {
		s := StartInfo{Ticket: en.Name}
		if body, err := e.readBody(store.StartDir, en.Name); err == nil {
			if c, err := wire.DecodeCancel(body); err == nil {
				s.RequestedNS = c.RequestedNS
			}
		}
		r.Starts = append(r.Starts, s)
	}

	for _, t := range r.Tickets {
		if !t.Dead && !t.Noted {
			r.Head = t.ID
			break
		}
	}
	if y, ok, err := e.st.ReadYield(); err != nil {
		return Report{}, err
	} else if ok && y.Head == r.Head && store.NowNS() < y.UntilNS {
		r.Yield = &YieldInfo{Head: y.Head, UntilNS: y.UntilNS, LastPassNS: y.LastPassNS}
	}

	quiet, err := e.st.Marks(store.QuietDir)
	if err != nil {
		return Report{}, err
	}
	noStop, err := e.st.Marks(store.NoStopDir)
	if err != nil {
		return Report{}, err
	}
	for i, h := range r.Holds {
		r.Holds[i].Quiet, r.Holds[i].NoStop = quiet[h.ID], noStop[h.ID]
	}
	for i, t := range r.Tickets {
		r.Tickets[i].Quiet, r.Tickets[i].NoStop = quiet[t.ID], noStop[t.ID]
	}

	r.Section, err = e.sectionInfo()
	if err != nil {
		return Report{}, err
	}
	rec, err := e.st.Degraded()
	if err != nil {
		return Report{}, err
	}
	if rec != nil {
		r.Degraded = &DegradedInfo{Reason: rec.Reason, FirstNS: rec.FirstNS, Count: rec.Count, Malformed: rec.Malformed}
	}
	return r, nil
}

// sampleAgeMS is the age at nowNS of a hold's sample taken at sampledNS, -1 when there was none.
func sampleAgeMS(sampledNS, nowNS int64) int64 {
	if sampledNS == 0 {
		return -1
	}
	return max(0, nowNS-sampledNS) / int64(time.Millisecond)
}

// sectionInfo probes admit.lock (one single-attempt flock, released at once, never creating the
// file) and reads its informational body, tolerating an empty, stale or malformed one
// (PROTOCOL.md section 7.7).
func (e *Engine) sectionInfo() (SectionInfo, error) {
	var info SectionInfo
	held, err := e.st.SectionHeld()
	if err != nil {
		return info, err
	}
	info.Held = held
	if a, ok := e.sectionHolder(); ok {
		info.PID, info.EnteredNS = a.PID, a.EnteredNS
	}
	return info, nil
}

// sectionHolder reads admit.lock's informational body (PROTOCOL.md section 7.7); ok is false when
// it is missing, unreadable or malformed. It is for display only.
func (e *Engine) sectionHolder() (wire.AdmitLock, bool) {
	body, err := e.readBody("", store.AdmitLock)
	if err != nil {
		return wire.AdmitLock{}, false
	}
	a, err := wire.DecodeAdmitLock(body)
	return a, err == nil
}

// StopContext returns the pid of the live hold id's run, read as Snapshot reads, for its caller to
// send SIGTERM at once, or the error of the first check below that fails; ctx is not waited on.
func (e *Engine) StopContext(ctx context.Context, id wire.ID) (int, error) {
	if n, present, err := e.st.ReadFormat(); err != nil || present && !store.Understood(n) {
		return 0, cmp.Or(err, refuseFormat(n, ""))
	}
	live, _, _, err := holdListing(e.st, 1)
	if err != nil {
		return 0, err
	}
	i := slices.IndexFunc(live, func(h liveHold) bool { hid, _ := wire.ParseName(h.name); return hid == id })
	if i < 0 {
		return 0, ErrNoHold
	}
	// Conveniences, as status's stoppable (a torn body is no victim).
	h := live[i].body
	if !h.Victim || h.ChildExited {
		return 0, ErrNotStoppable
	}
	// The control, against pid reuse. Its adversary is a process at the hold's pid that is not the
	// run, which took the number after the run ended while a descendant holds the hold's lock. Its
	// anchor is this host's kernel: the start time of the process at pid, read here by the process
	// that signals next, which a process started after the run cannot show at or before start_ns
	// plus 1 s. Its residual: a process that took the pid within that second, while a descendant
	// keeps the lock, passes. The window from the read to the kill is the kernel's. An unreadable
	// table fails closed.
	procs, ok := listProcs()
	if !ok {
		return 0, fmt.Errorf("%w: the process table cannot be read", ErrNotOwner)
	}
	if h.PID < 2 || !memsample.Alive(procs, h.PID, h.StartNS) {
		return 0, fmt.Errorf("%w: pid %d is gone or started after the hold", ErrNotOwner, h.PID)
	}
	return h.PID, nil
}
