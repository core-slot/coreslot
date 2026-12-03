//go:build unix

package engine

import (
	"context"

	"github.com/core-slot/coreslot/internal/store"
)

// enterPrepared enters the section within ctx for a request or a mark and reconciles at now, the
// clock the request then reads; a format this client does not implement is refused.
func (e *Engine) enterPrepared(ctx context.Context) (*store.Section, int64, error) {
	sec, err := e.enterUntil(ctx)
	if err != nil {
		return nil, 0, err
	}
	now := e.clock.Realtime()
	n, understood, err := sec.Prepare(now)
	if err == nil && !understood {
		err = refuseFormat(n, "")
	}
	if err != nil {
		sec.Leave()
		return nil, 0, err
	}
	return sec, now, nil
}
