package engine

import (
	"errors"
	"fmt"
)

// The engine's sentinel errors. They live in a file without a build constraint so that the root
// package can re-export them on every platform.
var (
	// ErrCanceled is returned when the ticket was canceled (a cancel request was found) or
	// withdrawn by its owner before admission.
	ErrCanceled = errors.New("coreslot: canceled")
	// ErrRefused is returned when the operation cannot be done here, such as publishing into a
	// state directory whose format this client does not implement.
	ErrRefused = errors.New("coreslot: refused")
	// ErrAlreadyAdmitted is returned when a withdrawal or cancellation came after the admission;
	// it has no effect, because cancellation never revokes a grant.
	ErrAlreadyAdmitted = errors.New("coreslot: already admitted")
	// ErrNoTicket is returned when no ticket with the given id is in the queue (it was admitted,
	// withdrawn or never existed); a cancel request is not published.
	ErrNoTicket = errors.New("coreslot: no such ticket in the queue")
	// ErrNoHold is returned when no live hold has the given id: a trim writes no request and a
	// stop sends nothing.
	ErrNoHold = errors.New("coreslot: no such live hold")
	// ErrNothingReserved is returned for a trim of a hold that reserves nothing (a run outside the
	// budget).
	ErrNothingReserved = errors.New("coreslot: the hold reserves nothing")
	// ErrCommandExited is returned for a trim of a hold whose command has exited: its run is
	// releasing it.
	ErrCommandExited = errors.New("coreslot: the hold's command has exited")
	// ErrAboveAsked is returned for a trim to a size above the need the hold asked.
	ErrAboveAsked = errors.New("coreslot: above the need the hold asked")
	// ErrNotStoppable is returned for a stop of a hold that is not a victim or whose command exited.
	ErrNotStoppable = errors.New("coreslot: not stoppable (no victim, or its command has exited)")
	// ErrNotOwner is returned for a stop when the hold's pid is not known to be its run's process.
	ErrNotOwner = errors.New("coreslot: not known to be the run's process")
)

// SectionBusyError is the end of a caller's context while another client held the admission
// section. PID is the pid admit.lock's informational body records (PROTOCOL.md section 7.7), 0
// when it records none: a process stopped inside the section blocks every client until it is
// continued or killed. It matches the context's error (errors.Is with context.DeadlineExceeded
// or context.Canceled).
type SectionBusyError struct {
	PID int
	Err error
}

func (e *SectionBusyError) Error() string {
	if e.PID > 0 {
		return fmt.Sprintf("the admission section is held by pid %d: %v", e.PID, e.Err)
	}
	return fmt.Sprintf("the admission section is held: %v", e.Err)
}

func (e *SectionBusyError) Unwrap() error { return e.Err }

// IdentityError is Grant.Close's report of a release identity mismatch (I1, PROTOCOL.md section
// 12.3): the hold's path no longer names the file the grant holds. Err is the mismatch, a
// state error; the holder has written nothing into the state directory, and a caller that writes
// at release (such as the CLI's run log) must not either. Every other error of Close is a failure
// to close a descriptor.
type IdentityError struct {
	Err error
}

func (e *IdentityError) Error() string { return e.Err.Error() }

func (e *IdentityError) Unwrap() error { return e.Err }
