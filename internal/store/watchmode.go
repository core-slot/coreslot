//go:build unix

package store

import (
	"encoding/json"
	"errors"
	"io/fs"
)

const maxWatchModeBytes = 4 << 10

type watchModeFile struct {
	Mode    string `json:"watch_mode"`
	SetNS   int64  `json:"set_ns"`
	UntilNS int64  `json:"until_ns"`
}

// ReadWatchMode reads this machine's override of the watchdog's mode from its settings
// (PROTOCOL.md section 7.15); this client reads no other key of them.
// A file that is not a valid override is none (ok false); only a file that cannot be read, such as
// one that breaks the filesystem policy (a *StateError), is an error.
func (s *Store) ReadWatchMode() (mode string, untilNS int64, ok bool, err error) {
	body, err := s.ReadSmall(SettingsFile, maxWatchModeBytes)
	switch {
	case errors.Is(err, fs.ErrNotExist):
		return "", 0, false, nil
	case err != nil:
		return "", 0, false, err
	case len(body) > maxWatchModeBytes:
		return "", 0, false, nil
	}
	var f watchModeFile
	if json.Unmarshal(body, &f) != nil || (f.Mode != "observe" && f.Mode != "enforce") || f.UntilNS < 0 {
		return "", 0, false, nil
	}
	return f.Mode, f.UntilNS, true, nil
}
