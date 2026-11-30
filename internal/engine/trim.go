//go:build unix

package engine

import (
	"cmp"
	"context"

	"github.com/core-slot/coreslot/internal/wire"
)

// TrimContext asks the run of the live hold id to lower its reservation to what the run uses and
// to follow it, or with toMiB above 0 to keep at least toMiB: inside the section it writes a
// request for id into trim.json, which the run reads at its tick. It refuses, writing nothing, a
// request that could do nothing: ErrNoHold when no live hold has that id, ErrNothingReserved for a
// hold that reserves nothing (a run outside the budget) and ErrCommandExited for one whose command
// has exited; then ErrAboveAsked for a toMiB above the need the hold asked. A live hold whose body
// reads torn is found by its name and not refused, nor bounded. In a state directory whose format
// this client does not implement nothing is written and it returns an error matching ErrRefused.
// Its wait for the section ends with ctx, as CancelContext's does.
func (e *Engine) TrimContext(ctx context.Context, id wire.ID, toMiB int64) error {
	sec, err := e.enterUntil(ctx)
	if err != nil {
		return err
	}
	defer sec.Leave()
	n, understood, err := sec.Prepare(e.clock.Realtime())
	if err != nil {
		return err
	}
	if !understood {
		return refuseFormat(n, "")
	}
	// A torn body reads as reserving 1 MiB: what it reserves is unknown, which is not nothing.
	live, dead, _, err := holdListing(e.st, 1)
	if err != nil {
		return err
	}
	listed := map[string]bool{}
	var target *liveHold
	for _, h := range live {
		hid, _ := wire.ParseName(h.name)
		listed[hid.String()] = true
		if hid == id {
			target = &h
		}
	}
	for _, name := range dead {
		hid, _ := wire.ParseName(name)
		listed[hid.String()] = true
	}
	switch {
	case target == nil:
		return ErrNoHold
	case target.body.NeedMiB == 0:
		return ErrNothingReserved
	case target.body.ChildExited:
		return ErrCommandExited
	// A convenience in front of the run's own clamp, which is the bound; a body that does not
	// parse gives no need asked, and its request is written unbounded.
	case toMiB > cmp.Or(target.body.AskedMiB, target.body.NeedMiB) && !target.unparsed:
		return ErrAboveAsked
	}
	// Writing trim.json does not bump gen: no admission reads it.
	return sec.RequestTrim(id, listed, toMiB)
}

// TrimRequest reports whether trim.json asks to trim this grant's own hold, read outside the
// section, and the request's target, 0 for none. A grant without a hold, a missing or unreadable
// file and a file without an entry for the hold all report no request.
func (g *Grant) TrimRequest() (found bool, target int64) {
	id, ok := wire.ParseName(g.holdName)
	if !ok {
		return false, 0
	}
	reqs, err := g.e.st.ReadTrim()
	req, found := reqs[id.String()]
	return err == nil && found, req.Target
}
