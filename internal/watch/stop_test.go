package watch

import (
	"slices"
	"testing"
)

// TestStopListSparesTheOldestLiveHold: a floor round spares the oldest live hold, and when that
// hold is not among the running jobs, it spares none of them. Mutation: take the oldest from the
// running jobs again, and the round whose oldest live hold is not running lists nothing.
func TestStopListSparesTheOldestLiveHold(t *testing.T) {
	a := Job{Hold: "a", ArrivalNS: 1, FootprintMiB: 512, Victim: true, Learned: true}
	b := Job{Hold: "b", ArrivalNS: 2, FootprintMiB: 512, Victim: true, Learned: true}
	for _, c := range []struct {
		jobs   []Job
		oldest string
		want   []string
	}{
		{[]Job{a, b}, "a", []string{"b"}},
		{[]Job{b}, "a", []string{"b"}},
	} {
		if got, _ := StopList(c.jobs, c.oldest, true, 1<<20, nil, 0); !slices.Equal(got, c.want) {
			t.Errorf("jobs %v, oldest %q: got %v, want %v", c.jobs, c.oldest, got, c.want)
		}
	}
}
