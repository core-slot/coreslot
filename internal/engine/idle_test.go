//go:build unix

package engine

import (
	"testing"
	"time"
)

// growingIdle is a head of needMiB that waited behind a hold while the headroom fell from 8000 to
// 6000 within 30 s, the room (headroom less the 1024 reserve) never fitting it, and the hold has
// just ended: the head's next attempt is by the idle rule.
func growingIdle(t *testing.T, needMiB int64) (*Engine, *Ticket, *fakeClock) {
	t.Helper()
	clk := newFakeClock()
	e := newEngine(t, newStateDir(t, ""), clk)
	setLiveMem(t, 8000)
	g := hold(t, e, need(3000))
	h := enqueue(t, e, need(needMiB))
	for _, mib := range []int64{8000, 7000, 6000} {
		setLiveMem(t, mib)
		if isAdmitted(step(t, h)) {
			t.Fatal("the head started beside the hold")
		}
		clk.advance(15 * time.Second)
	}
	g.Close()
	return e, h, clk
}

// On a calm machine a head over the room starts at once, as the idle rule says.
// Mutation: waiting on need > room alone → it waits.
func TestIdleOverRoomCalmStartsAtOnce(t *testing.T) {
	e := newEngine(t, newStateDir(t, ""), newFakeClock())
	setLiveMem(t, 2000)
	if g := admitted(t, step(t, enqueue(t, e, need(6000)))); g.Admission().IdleWaitedS != 0 {
		t.Errorf("idle_waited_s %v; want none", g.Admission().IdleWaitedS)
	}
}

// A head that fits the room starts at once whatever the trend. Mutation: dropping need > room →
// it waits.
func TestIdleHeadThatFitsIgnoresTheTrend(t *testing.T) {
	_, h, _ := growingIdle(t, 5000)
	setLiveMem(t, 6500) // a room of 5476 fits the 5000; the fall within 60 s is 1500
	admitted(t, step(t, h))
}

// The idle wait is off: a head over the room with no hold live starts at once, even while the
// headroom it read fell by more than 1 GiB within 60 s. Mutation: IdleWaitMax back at 300 s → it
// waits with reason idle_growing.
func TestNoIdleWait(t *testing.T) {
	_, h, _ := growingIdle(t, 6000)
	if g := admitted(t, step(t, h)); g.Admission().IdleWaitedS != 0 {
		t.Errorf("idle_waited_s %v; want none", g.Admission().IdleWaitedS)
	}
}
