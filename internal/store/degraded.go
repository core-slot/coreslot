//go:build unix

package store

import (
	"errors"
	"io/fs"

	"github.com/core-slot/coreslot/internal/wire"
)

// DegradedRecord is the degraded-mode record (PROTOCOL.md section 7.9). Degraded mode is
// recorded while the file exists, whatever its body: Malformed reports a body that could not be
// read, whose other fields are then zero.
type DegradedRecord struct {
	Reason    string
	FirstNS   int64
	Count     int64
	Malformed bool
}

// Degraded reads the degraded record: nil when degraded mode is not recorded.
func (s *Store) Degraded() (*DegradedRecord, error) {
	body, err := s.ReadSmall(DegradedFile, wire.MaxBodyBytes)
	if errors.Is(err, fs.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	d, err := wire.DecodeDegraded(body)
	if err != nil {
		return &DegradedRecord{Malformed: true}, nil
	}
	return &DegradedRecord{Reason: d.Reason, FirstNS: d.FirstNS, Count: d.Count}, nil
}
