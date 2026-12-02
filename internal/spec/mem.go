package spec

import (
	"fmt"
	"regexp"
	"strconv"
	"strings"
)

var bytesRE = regexp.MustCompile(`^[0-9]{1,6}(\.[0-9]{1,3})?[GM]?$`)

// ParseBytes parses a memory size: a number of at most six digits and three decimals, then G
// (GiB, also meant when no suffix follows) or M (MiB). The result is in MiB, rounded up to a
// whole MiB.
func ParseBytes(s string) (int64, error) {
	if !bytesRE.MatchString(s) {
		return 0, fmt.Errorf("%q is not a size: want a number of GiB, such as 3 or 2.5G, or of MiB, such as 768M", s)
	}
	unit := int64(1024)
	switch s[len(s)-1] {
	case 'G':
		s = s[:len(s)-1]
	case 'M':
		unit, s = 1, s[:len(s)-1]
	}
	whole, frac, _ := strings.Cut(s, ".")
	frac += strings.Repeat("0", 3-len(frac))
	w, _ := strconv.ParseInt(whole, 10, 64)
	f, _ := strconv.ParseInt(frac, 10, 64)
	milli := (w*1000 + f) * unit
	return (milli + 999) / 1000, nil
}
