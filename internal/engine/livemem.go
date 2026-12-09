//go:build unix

package engine

import (
	"path/filepath"

	"github.com/core-slot/coreslot/internal/config"
	"github.com/core-slot/coreslot/internal/memsample"
	"github.com/core-slot/coreslot/internal/spec"
	"github.com/core-slot/coreslot/internal/state"
	"github.com/core-slot/coreslot/internal/store"
	"github.com/core-slot/coreslot/internal/watch"
	"github.com/core-slot/coreslot/internal/wire"
)

// liveHold is one live hold as admission and the watch tick read it.
type liveHold struct {
	name     string
	body     wire.Hold
	unparsed bool // the body did not parse: body is the cold start stand-in
}

// holdListing lists holds/ for admission, the watch tick and Snapshot alike: the live holds, a
// lock probe each, the dead ones awaiting reconciliation, and how many entries were stray or did
// not match the grammar. A live hold whose body does not parse (its run rewrites it in place, so
// a read can be torn) reserves coldStartMiB, with the pid and start its name carries: unknown is
// not zero (PROTOCOL.md section 7.2). It fails when holds/ or a body cannot be read.
func holdListing(st *store.Store, coldStartMiB int64) (live []liveHold, dead []string, ignored int, err error) {
	entries, ignored, err := st.List(store.HoldsDir)
	if err != nil {
		return nil, nil, 0, err
	}
	for _, en := range entries {
		body, err := st.ReadSmall(filepath.Join(store.HoldsDir, en.Name), wire.MaxBodyBytes)
		if gone(err) {
			continue
		}
		if err == nil {
			var isDead bool
			if isDead, err = probe(st, store.HoldsDir, en.Name); err == nil && isDead {
				dead = append(dead, en.Name)
				continue
			}
		}
		switch {
		case gone(err):
			continue
		case stray(err):
			ignored++
			continue
		case err != nil:
			return nil, nil, 0, err
		}
		h, err := wire.DecodeHold(body)
		unparsed := err != nil || uint64(h.StartNS) != en.ID.OrderKey || h.PID != en.ID.PID
		if unparsed {
			h = wire.Hold{PID: en.ID.PID, StartNS: int64(en.ID.OrderKey), NeedMiB: coldStartMiB}
		}
		live = append(live, liveHold{name: en.Name, body: h, unparsed: unparsed})
	}
	return live, dead, ignored, nil
}

// info is the hold as a waiter or a snapshot shows it at nowNS, its need what it reserves then.
func (h liveHold) info(nowNS int64) HolderInfo {
	b := h.body
	id, _ := wire.ParseName(h.name)
	return HolderInfo{Name: h.name, ID: id.String(), AskedMiB: b.AskedMiB, Trimmed: b.Trimmed, TargetMiB: b.TargetMiB, Forced: b.Forced, Label: b.Label, PID: b.PID, StartNS: b.StartNS, ArrivalNS: b.ArrivalNS,
		NeedMiB: reserved(b, nowNS), FootprintMiB: b.FootprintMiB, Stops: b.Stops, Container: b.Container, NoCPUS: b.NoCPUS, TypicalS: b.TypicalS,
		DockerFootprintMiB: b.DockerFootprintMiB, DockerNote: b.DockerNote, DockerNeedMiB: b.DockerNeedMiB, DockerGrowthMiB: b.DockerGrowthMiB}
}

// holdLeftS is what remains of the hold's typical run time at nowNS, never below 0 and not capped
// above: the value the passing rule orders live holds by (PROTOCOL.md section 10.3).
func holdLeftS(h wire.Hold, nowNS int64) int64 {
	return max(0, h.TypicalS-(nowNS-h.StartNS)/1e9)
}

// reserved is what a live hold reserves at nowNS (PROTOCOL.md section 12.1): its need_mib while
// its run measures it, its command alive and its sample fresh as runningJobs has it, and the larger
// of need_mib and asked_mib otherwise. A correctness rule with no adversary: its anchor is the
// holder's own sampled_ns and child_exited, which only the holder or a writer of the state
// directory can move, and either can already write any need_mib.
func reserved(b wire.Hold, nowNS int64) int64 {
	if !b.ChildExited && fresh(b.SampledNS, nowNS) {
		return b.NeedMiB
	}
	return max(b.NeedMiB, b.AskedMiB)
}

// reservations are the room's input at nowNS: each live hold that reserves memory or growth of
// Docker's VM, with what it reserves, the footprint and the growth its run last wrote. A hold
// whose body did not parse carries its cold-start need and no growth (holdListing).
func reservations(holds []liveHold, nowNS int64) []state.MemHold {
	out := make([]state.MemHold, 0, len(holds))
	for _, h := range holds {
		if b := h.body; reserved(b, nowNS) > 0 || b.DockerGrowthMiB > 0 {
			out = append(out, state.MemHold{NeedMiB: reserved(b, nowNS), FootprintMiB: b.FootprintMiB, GrowthMiB: b.DockerGrowthMiB})
		}
	}
	return out
}

// sampler reads one machine sample: the host, the running jobs and the room.
func (e *Engine) sampler(cfg config.Config, m config.Machine) func() (watch.Sample, error) {
	return func() (watch.Sample, error) {
		host, err := memsample.ReadHost()
		if err != nil {
			return watch.Sample{}, err
		}
		holds, _, _, err := holdListing(e.st, spec.ColdStartMiB(m.MemMiB))
		if err != nil {
			return watch.Sample{}, err
		}
		now := e.clock.Realtime()
		s := watch.Sample{Host: host, Jobs: runningJobs(holds, now), Oldest: oldestLive(holds),
			HeadroomMiB: m.HeadroomMiB, ReserveMiB: cfg.ReserveMiB, HeadroomOK: m.HeadroomOK}
		for _, h := range holds {
			s.Live = append(s.Live, h.name)
		}
		if m.HeadroomOK {
			s.RoomMiB = state.Room(m.HeadroomMiB, cfg.ReserveMiB, reservations(holds, now))
			s.ShortMiB = max(config.StopFloorMiB-m.HeadroomMiB, 0)
		}
		return s, nil
	}
}

// oldestLive is the hold a stop round never stops (PROTOCOL.md section 23.5): of the holds whose
// command has not ended, running or not, the oldest by arrival, of equal arrivals the smallest name.
// A run outside the budget (need 0) never counts, so the oldest budgeted job stays exempt.
func oldestLive(holds []liveHold) (oldest string) {
	var at int64
	for _, h := range holds {
		if !h.unparsed && !h.body.ChildExited && h.body.NeedMiB != 0 && (oldest == "" || h.body.ArrivalNS < at || (h.body.ArrivalNS == at && h.name < oldest)) {
			oldest, at = h.name, h.body.ArrivalNS
		}
	}
	return oldest
}

// runningJobs are the watch jobs of holds at nowNS, each with the normal share its own run wrote:
// the holds whose command is alive and whose run ticked within memsample.StaleNS. Any other hold
// has no time to report.
func runningJobs(holds []liveHold, nowNS int64) []watch.Job {
	var jobs []watch.Job
	for _, h := range holds {
		b := h.body
		if b.ChildExited || !fresh(b.SampledNS, nowNS) {
			continue
		}
		jobs = append(jobs, watch.Job{Hold: h.name, Label: b.Label, ArrivalNS: b.ArrivalNS,
			NeedMiB: b.NeedMiB, FootprintMiB: b.FootprintMiB, DUserNS: b.DUserNS, DSysNS: b.DSysNS,
			DPageWaitNS: b.DPageWaitNS, NormalShare: b.NormalShare, Learned: b.Learned, Victim: b.Victim,
			CPUNS: b.CPUNS, TypicalCPUS: b.TypicalCPUS, TypicalS: b.TypicalS, StallEWMA: b.StallEWMA})
	}
	return jobs
}
