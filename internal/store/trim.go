//go:build unix

package store

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"

	"github.com/core-slot/coreslot/internal/wire"
)

// maxTrimBytes bounds trim.json: a file above it reads as no request, and a rewrite that would
// pass it is refused.
const maxTrimBytes = 64 << 10

// ErrTrimFull is a request to trim that would make trim.json larger than 64 KiB.
var ErrTrimFull = errors.New("store: trim.json would pass 64 KiB")

type trimFile struct {
	Holds map[string]json.RawMessage `json:"holds"`
}

// TrimEntry is one hold's request: Target is to_mib when it is an integer of at least 1, else 0 (a
// plain trim). A to_mib too large for an int64 does not decode and so reads as 0, a plain trim, not
// as the need asked: no client writes one.
type TrimEntry struct{ Target int64 }

// ReadTrim reads trim.json's requests by hold id. It needs no section: the file is replaced whole,
// never rewritten. A missing file, one above 64 KiB or one that is not a JSON object with an object
// under "holds" is no request; an entry under a key that is not a hold id, or whose value is not an
// object, is skipped alone, and the keys inside an entry other than to_mib are ignored. Only a file
// that cannot be read, such as one that breaks the filesystem policy (a *StateError), is an error.
func (s *Store) ReadTrim() (map[string]TrimEntry, error) {
	raw, err := s.trimEntries()
	if err != nil {
		return nil, err
	}
	out := map[string]TrimEntry{}
	for id, r := range raw {
		var keys map[string]json.RawMessage
		var n int64
		if json.Unmarshal(r, &keys) != nil || json.Unmarshal(keys["to_mib"], &n) != nil || n < 1 {
			n = 0
		}
		out[id] = TrimEntry{Target: n}
	}
	return out, nil
}

// trimEntries is trim.json's entries as ReadTrim takes them, each as it was read.
func (s *Store) trimEntries() (map[string]json.RawMessage, error) {
	out := map[string]json.RawMessage{}
	body, err := s.ReadSmall(TrimFile, maxTrimBytes)
	switch {
	case errors.Is(err, fs.ErrNotExist):
		return out, nil
	case err != nil:
		return nil, err
	case len(body) > maxTrimBytes:
		return out, nil
	}
	var f trimFile
	if json.Unmarshal(body, &f) != nil {
		return out, nil
	}
	for id, raw := range f.Holds { // raw is valid JSON: an object starts with {
		if _, ok := wire.ParseID(id); ok && bytes.HasPrefix(bytes.TrimSpace(raw), []byte("{")) {
			out[id] = raw
		}
	}
	return out, nil
}

// RequestTrim rewrites trim.json inside the section with a request for the hold id, {} or, with
// toMiB above 0, {"to_mib":toMiB}, and keeps the entries of the ids in listed, which the caller read
// from holds/, as it read them; the others' holds are gone. It bumps no gen. A file that would pass
// 64 KiB is not written and is ErrTrimFull: as entries are kept whole, one oversized entry written
// by hand for a listed hold refuses every later request until that hold ends.
func (sec *Section) RequestTrim(id wire.ID, listed map[string]bool, toMiB int64) error {
	cur, err := sec.s.trimEntries()
	if err != nil {
		return err
	}
	holds := map[string]json.RawMessage{}
	for k, raw := range cur {
		if listed[k] {
			holds[k] = raw
		}
	}
	holds[id.String()] = json.RawMessage(`{}`)
	if toMiB > 0 {
		holds[id.String()] = fmt.Appendf(nil, `{"to_mib":%d}`, toMiB)
	}
	body, err := json.Marshal(trimFile{holds})
	if err != nil {
		return err
	}
	if len(body) > maxTrimBytes {
		return ErrTrimFull
	}
	return sec.replaceFile(TrimFile, body)
}
