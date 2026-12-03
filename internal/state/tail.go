package state

// TrimWindowS is the seconds of readings a trimmed hold's reservation looks back over: it follows
// its run's footprint, the largest of its last readings plus a margin, never above the need it
// asked for.
const TrimWindowS = 60
