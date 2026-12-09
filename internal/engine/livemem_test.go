//go:build unix

package engine

import (
	"testing"
	"time"

	"github.com/core-slot/coreslot/internal/wire"
)

// TestOldestLive: the hold a round spares is the oldest parsed, budgeted hold whose command has
// not ended, running or not, of equal arrivals the smallest name. Mutations: take it from the
// running jobs only, and the starved a loses to b; count need-0 holds, and the run outside wins.
func TestOldestLive(t *testing.T) {
	hold := func(name string, arrival int64, f func(*liveHold)) liveHold {
		h := liveHold{name: name, body: wire.Hold{ArrivalNS: arrival, NeedMiB: 512}}
		f(&h)
		return h
	}
	starved := func(*liveHold) {}
	b := hold("b", 2, func(h *liveHold) { h.body.SampledNS = time.Now().UnixNano() }) // running
	for _, c := range []struct {
		row   string
		holds []liveHold
		want  string
	}{
		{"oldest open", []liveHold{b, hold("a", 1, starved)}, "a"},
		{"ended", []liveHold{hold("a", 1, func(h *liveHold) { h.body.ChildExited = true }), b}, "b"},
		{"need 0", []liveHold{hold("a", 1, func(h *liveHold) { h.body.NeedMiB = 0 }), b}, "b"},
		{"unparsed", []liveHold{hold("a", 1, func(h *liveHold) { h.unparsed = true }), b}, "b"},
		{"tie", []liveHold{hold("c", 1, starved), hold("a", 1, starved), b}, "a"},
	} {
		if got := oldestLive(c.holds); got != c.want {
			t.Errorf("%s: got %q, want %q", c.row, got, c.want)
		}
	}
}
