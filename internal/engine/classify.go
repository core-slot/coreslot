//go:build unix

package engine

import (
	"errors"

	"github.com/core-slot/coreslot/internal/store"
)

// reasonOf is err's text without the state error's prefix: a *store.StateError's reason, or
// err's own text.
func reasonOf(err error) string {
	var se *store.StateError
	if errors.As(err, &se) {
		return se.Reason
	}
	return err.Error()
}
