//go:build unix

package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"runtime"
	"strings"
	"time"

	"golang.org/x/sys/unix"

	"github.com/core-slot/coreslot/internal/engine"
	"github.com/core-slot/coreslot/internal/memsample"
	"github.com/core-slot/coreslot/internal/spec"
	"github.com/core-slot/coreslot/internal/state"
	"github.com/core-slot/coreslot/internal/store"
	"github.com/core-slot/coreslot/internal/watch"
	"github.com/core-slot/coreslot/internal/wire"
)

// statusSchema is the version of the --json document, carried as its "schema" member.
const statusSchema = 1

// observeEvery is how often `status --observe` reads the queue again.
const observeEvery = time.Second

// statusCommand is `coreslot status`: the budget, its holders and its queue, read without
// writing. It exits 3 while runs fail open (PROTOCOL.md sections 14 and 19): degraded mode is
// recorded, or the state directory, FORMAT or the configuration cannot be used.
func statusCommand(args []string, io IO) int {
	fs, asJSON, withDocker, observe := statusFlags()
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			fmt.Fprintln(io.Stdout, statusUsage)
			return 0
		}
		fmt.Fprintf(io.Stderr, "coreslot: %s\n%s\n", text(err.Error()), statusUsage)
		return exitUsage
	}
	if fs.NArg() > 0 {
		fmt.Fprintf(io.Stderr, "coreslot: status: unexpected arguments\n%s\n", statusUsage)
		return exitUsage
	}
	if *observe < 0 {
		fmt.Fprintf(io.Stderr, "coreslot: status: --observe %s: want a duration of 0 or more\n%s\n", *observe, statusUsage)
		return exitUsage
	}
	if *observe > 0 && *observe < state.StallAfter {
		fmt.Fprintf(io.Stderr, "coreslot: status: --observe %s is shorter than %s, so no ticket can be found STALLED; use %s or more\n",
			*observe, state.StallAfter, state.StallAfter)
	}
	loc := locate()
	e, err := openEngine(loc, true)
	if err != nil {
		return statusFailed(err, io)
	}
	rep, w, err := observeQueue(e.Snapshot, *observe, newRealClock())
	if err != nil {
		return statusFailed(err, io)
	}
	v := buildStatus(rep, store.NowNS(), w, *observe)
	if *withDocker { // the snapshot's configuration is zero when it could not be read: Docker is off
		v.docker = readDocker(rep.Config.DockerEnabled, loc)
	}
	if *asJSON {
		if err := v.writeJSON(io.Stdout); err != nil {
			fmt.Fprintf(io.Stderr, "coreslot: status: %s\n", text(err.Error()))
			return exitInternal
		}
	} else {
		fmt.Fprint(io.Stdout, v.human())
	}
	if rep.Degraded != nil || rep.FormatError != "" || !rep.FormatUnderstood || rep.ConfigError != "" {
		return exitDegraded
	}
	return 0
}

// statusFailed reports an error that kept status from reading the state. A state error
// (PROTOCOL.md section 14) exits 3, like a recorded degraded mode: runs fail open while it lasts.
// Anything else is an internal error, exit 70.
func statusFailed(err error, io IO) int {
	if _, stateErr := classify(err); stateErr {
		fmt.Fprintf(io.Stderr, "coreslot: status: %s; runs fail open until it is fixed (`coreslot doctor` checks it)\n", text(err.Error()))
		return exitDegraded
	}
	fmt.Fprintf(io.Stderr, "coreslot: status: %s\n", text(err.Error()))
	return exitInternal
}

// stallWatcher judges freshness the way a waiter does (PROTOCOL.md section 10.2): it remembers
// the last mtime it saw of each ticket and when, on its own monotonic clock, that value last
// changed. It never compares an mtime with a clock.
type stallWatcher struct {
	obs state.Observer
	now time.Duration // the observer's time at the last sighting
}

func ticketKey(t engine.TicketInfo) (state.Key, bool) {
	id, ok := wire.ParseID(t.ID)
	return state.Key(id), ok
}

func (w *stallWatcher) see(rep engine.Report, now time.Duration) {
	w.now = now
	for _, t := range rep.Tickets {
		if k, ok := ticketKey(t); ok {
			w.obs.Observe(k, t.MtimeNS, now)
		}
	}
}

func (w *stallWatcher) stalled(t engine.TicketInfo) bool {
	k, ok := ticketKey(t)
	return ok && w.obs.Stalled(k, w.now)
}

// observeQueue takes the snapshot and, when window is positive, takes it again every second for
// window, feeding each sighting to a stallWatcher. A ticket whose mtime stayed the same for
// state.StallAfter of that observation is STALLED for this observer; a single reading cannot
// tell, since a first sighting never is. It returns the last snapshot. The observation runs on
// the wait loop's clock; nothing ends its sleeps early.
func observeQueue(snap func() (engine.Report, error), window time.Duration, clk waitClock) (engine.Report, *stallWatcher, error) {
	w := &stallWatcher{}
	rep, err := snap()
	if err != nil {
		return rep, w, err
	}
	start := clk.Now()
	w.see(rep, start) // the window runs from the first sighting, so a ticket seen then can reach StallAfter in it
	for clk.Now()-start < window {
		_ = clk.Sleep(context.Background(), min(observeEvery, window-(clk.Now()-start)))
		if rep, err = snap(); err != nil {
			return rep, w, err
		}
		w.see(rep, clk.Now())
	}
	return rep, w, nil
}

// ---------------------------------------------------------------- the view

type ticketView struct {
	info     engine.TicketInfo
	state    string // waiting, stalled or dead
	position int    // 1 is the head; 0 for a dead ticket
	waited   time.Duration
}

// statusView is a snapshot with what status derives from it: ticket positions, states and ages.
type statusView struct {
	rep      engine.Report
	nowNS    int64
	observed time.Duration
	tickets  []ticketView
	docker   *dockerView // nil without --docker
}

func buildStatus(rep engine.Report, nowNS int64, w *stallWatcher, observed time.Duration) statusView {
	v := statusView{rep: rep, nowNS: nowNS, observed: observed}
	ahead := 0 // live, non-stalled tickets in front, the way a waiter counts its position
	for _, t := range rep.Tickets {
		tv := ticketView{info: t, state: "waiting", waited: time.Duration(max(nowNS-t.CreatedNS, 0))}
		switch {
		case t.Dead:
			tv.state = "dead"
		default:
			tv.position = ahead + 1
			if w != nil && w.stalled(t) {
				tv.state = "stalled"
			} else {
				ahead++
			}
		}
		v.tickets = append(v.tickets, tv)
	}
	return v
}

// holderAlive reports whether the process admit.lock names still exists (kill with signal 0:
// a process of another user exists too, which EPERM reports).
func holderAlive(pid int) bool {
	err := unix.Kill(pid, 0)
	return err == nil || errors.Is(err, unix.EPERM)
}

// holdNoCPUS is the mark of a running hold (PROTOCOL.md section 23.3); any other's body is stale.
func holdNoCPUS(h engine.HolderInfo) int64 {
	if h.ChildExited || h.SampleAgeMS < 0 || h.SampleAgeMS > memsample.StaleNS/int64(time.Millisecond) {
		return 0
	}
	return h.NoCPUS
}

func sectionHeldFor(s engine.SectionInfo, nowNS int64) time.Duration {
	if !s.Held || s.EnteredNS == 0 {
		return 0
	}
	return time.Duration(max(nowNS-s.EnteredNS, 0))
}

// sectionHolder describes the admission section from admit.lock's informational body, which
// may be stale: `free`, or `held by pid 4711 for 3s (as recorded in admit.lock)`.
func sectionHolder(s engine.SectionInfo, nowNS int64) string {
	switch {
	case !s.Held:
		return "free"
	case s.PID != 0 && !holderAlive(s.PID):
		return fmt.Sprintf("held; holder unknown (last recorded pid %d has exited)", s.PID)
	case s.PID != 0:
		return fmt.Sprintf("held by pid %d for %s (as recorded in admit.lock)", s.PID, duration(sectionHeldFor(s, nowNS)))
	}
	return "held (the holder is not recorded)"
}

// ---------------------------------------------------------------- human output

func labelText(label string) string {
	if label == "" {
		return "(no label)"
	}
	return text(label)
}

func (v statusView) human() string {
	var b strings.Builder
	p := func(format string, args ...any) { fmt.Fprintf(&b, format+"\n", args...) }
	r := v.rep
	p("state directory: %s", text(r.StateDir))
	if !r.StateDirExists {
		p("no state directory yet (nothing has run)")
	}
	switch {
	case r.FormatError != "":
		p("format: MALFORMED (%s)", text(r.FormatError))
	case !r.FormatUnderstood: // before absence: a FORMAT naming format 0 is present, not absent
		p("format: %d, which this client does not implement", r.Format)
	case !r.FormatPresent:
		p("format: not written yet (the first client writes %d)", store.Format)
	default:
		p("format: %d", r.Format)
	}
	p("admission section: %s", sectionHolder(r.Section, v.nowNS))
	if d := r.Degraded; d != nil {
		if d.Malformed {
			p("DEGRADED: the record is unreadable; `coreslot doctor --clear` removes it")
		} else {
			p("DEGRADED: %s (%d fail-open %s since %s); `coreslot doctor --clear` removes the record",
				text(d.Reason), d.Count, plural(d.Count, "run", "runs"), time.Unix(0, d.FirstNS).UTC().Format(time.RFC3339))
		}
	} else {
		p("degraded: no")
	}
	if r.ConfigError != "" {
		// The file's own error already begins with "configuration <path>:", so under the label
		// it goes on from the path; any other reason (the machine's memory, say) is printed whole.
		p("CONFIGURATION ERROR: %s", text(strings.TrimPrefix(r.ConfigError, "configuration ")))
	}

	for _, w := range v.rep.Config.Warnings {
		p("configuration warning: %s", text(w))
	}

	switch {
	case r.ConfigError != "":
		p("mem: not known, the configuration cannot be read (runs fail open until it is fixed)")
	case !r.Mem.Known:
		p("mem: not known, the machine's free memory cannot be read")
	default:
		p("mem: reserved %s  free %s", spec.FormatMiB(r.Mem.ReservedMiB), spec.FormatMiB(r.Mem.FreeMiB))
	}

	p("%s", v.watchLine())
	if n := int64(r.Watch.Learning); n > 0 {
		p("learning: %d running %s no normal share yet; the watchdog does not count such a command, and only the floor can stop it, until a run of its label has measured one",
			n, plural(n, "command has", "commands have"))
	}
	if len(r.Holds) == 0 {
		p("holds: none")
	} else {
		p("holds:")
	}
	for _, h := range r.Holds {
		need := holdNeed(h)
		if a := askedMiB(h); a > h.NeedMiB {
			need += " (asked " + spec.FormatMiB(a) + ")"
		}
		if h.Container && h.DockerFootprintMiB == nil {
			need += "  container: its containers' memory is not measured"
		}
		if h.DockerNeedMiB > 0 {
			need += "  docker_mem " + spec.FormatMiB(h.DockerNeedMiB)
		}
		line := fmt.Sprintf("  %s  pid %d  %s  held %s  footprint %s", labelText(h.Label), h.PID, need,
			duration(time.Duration(max(v.nowNS-h.StartNS, 0))), spec.FormatMiB(h.FootprintMiB))
		if f := h.DockerFootprintMiB; f != nil {
			line += "  docker footprint " + spec.FormatMiB(*f)
		}
		if h.DockerNeedMiB > 0 {
			line += "  reserved on the Mac for Docker's VM " + spec.FormatMiB(h.DockerGrowthMiB)
		}
		if h.DockerNote != "" {
			line += "  docker: " + text(h.DockerNote)
		}
		if h.ArrivalNS > 0 {
			line += "  arrived " + duration(time.Duration(max(v.nowNS-h.ArrivalNS, 0))) + " ago"
		}
		if s := holdNoCPUS(h); s > 0 {
			line += "  no CPU for " + strings.TrimSuffix(duration(time.Duration(s)*time.Second), "00s") // whole windows
		}
		if h.Stops > 0 {
			line += fmt.Sprintf("  stops %d", h.Stops)
		}
		if h.Name == r.Watch.NextVictim {
			line += "  next victim"
		}
		if h.OwnerExited {
			line += "  owner exited, held by a descendant"
		}
		if h.Trimmed {
			line += "  trimmed"
		}
		if h.Forced {
			line += "  started now, out of turn"
		}
		p("%s%s  id %s", line, marksText(h.Quiet, h.NoStop), h.ID)
	}
	if quiet := quietLabels(r.Holds); quiet != "" {
		p("quiet window: no other job starts until %s", quiet)
	}

	if len(v.tickets) == 0 {
		p("queue: empty")
	} else {
		p("queue:")
	}
	for _, t := range v.tickets {
		pos := "-"
		if t.position > 0 {
			pos = fmt.Sprint(t.position)
		}
		need := "mem " + spec.FormatMiB(t.info.NeedMiB)
		if t.info.DockerNeedMiB > 0 {
			need += " and docker_mem " + spec.FormatMiB(t.info.DockerNeedMiB)
		}
		line := fmt.Sprintf("  %s. %s  pid %d  need %s  waiting %s", pos, labelText(t.info.Label),
			t.info.PID, need, duration(t.waited))
		if t.info.Noted {
			line += "  waits for Docker's VM"
		}
		if y := v.rep.Yield; y != nil && y.Head == t.info.ID {
			line += "  " + yieldText(y.UntilNS)
		} else if r := v.rep; t.info.ID == r.Head && len(r.Holds) == 0 && r.Mem.Known && t.info.NeedMiB > r.Mem.RoomMiB && !t.info.Noted {
			// Nothing runs and it does not fit: it would start by the idle rule unless it waits
			// while memory outside coreslot grows, which only its own run knows.
			line += "  nothing runs but it does not fit: waits while memory outside coreslot grows, " + idleWaitText()
		}
		switch t.state {
		case "stalled":
			line += "  STALLED"
		case "dead":
			line += "  dead (withdrawn, or its owner exited)"
		}
		p("%s%s  id %s", line, marksText(t.info.Quiet, t.info.NoStop), t.info.ID)
	}
	switch {
	case v.observed > 0:
		p("queue observed for %s", duration(v.observed))
	case len(v.tickets) > 0:
		p("STALLED: not observed (use --observe %s or more)", state.StallAfter)
	}

	switch {
	case v.docker != nil:
		v.docker.human(p)
	case runtime.GOOS == "darwin": // Docker is off everywhere else
		p("docker: not read; `coreslot status --docker` reads Docker Desktop's VM and its containers")
	}

	if n := len(r.DeadHolds); n > 0 {
		p("dead holds awaiting reconciliation: %d", n)
	}
	if n := len(r.Cancels); n > 0 {
		p("pending cancel requests: %d", n)
	}
	if starts := startRequests(r, v.nowNS); len(starts) > 0 {
		unanswered := 0
		for _, s := range starts {
			if s.Unanswered {
				unanswered++
			}
		}
		line := fmt.Sprintf("pending start requests: %d", len(starts))
		if unanswered > 0 {
			line += fmt.Sprintf(", %d unanswered (a stopped run, or one an older coreslot started, never answers)", unanswered)
		}
		p("%s", line)
	}
	if ignored := ignoredText(r.Ignored); ignored != "" {
		p("ignored entries (malformed or stray): %s", ignored)
	}
	return b.String()
}

// marksText is what a hold's or a ticket's line says of its marks.
func marksText(quiet, noStop bool) string {
	s := ""
	if quiet {
		s += "  quiet window"
	}
	if noStop {
		s += "  do not stop"
	}
	return s
}

// quietLabels names the live quiet holds, `check ends` or `check and e2e end`; "" when none is.
func quietLabels(holds []engine.HolderInfo) string {
	var labels []string
	for _, h := range holds {
		if h.Quiet {
			labels = append(labels, labelText(h.Label))
		}
	}
	switch len(labels) {
	case 0:
		return ""
	case 1:
		return labels[0] + " ends"
	}
	return strings.Join(labels[:len(labels)-1], ", ") + " and " + labels[len(labels)-1] + " end"
}

// protection says whether the watchdog is protecting now and, if not, why.
func (v statusView) protection() (on bool, reason string) {
	w := v.rep.Watch
	switch {
	case len(v.rep.Holds) == 0:
		return false, "no coreslot job is running"
	case w.Observe:
		return false, "observe mode logs what it would stop and stops nothing"
	case !w.Fresh:
		return false, "no run has sampled the machine in the last 6 s"
	case w.Level == watch.Unknown:
		return false, "the last sample is a gap (the machine slept, or a reading is missing)"
	case w.Level >= watch.Red && w.NextVictim == "":
		return false, "a round can stop no running command: each is the oldest, still learning, never stopped or marked do-not-stop"
	}
	return true, ""
}

// watchLine is the memory level and E, and whether the watchdog is protecting.
func (v statusView) watchLine() string {
	state := "protecting"
	if on, why := v.protection(); !on {
		state = "not protecting: " + why
	}
	if w := v.rep.Watch; w.ModeSource == "override" {
		state += fmt.Sprintf("; %s mode %s, the configuration says %s (`coreslot watch config` returns to it)",
			modeName(w.Observe), switchedText(w.ModeUntilNS, v.nowNS), modeName(w.ConfiguredObserve))
	}
	if w := v.rep.Watch; w.Observe && w.EnforceRoundLive {
		state += "; a stop round written before the switch still stops the jobs it listed"
	}
	if w := v.rep.Watch; w.Fresh {
		return fmt.Sprintf("watch: %s, E %.1f points; %s", w.Level, w.Excess, state)
	}
	return "watch: no fresh sample; " + state
}

// plural is one when n is 1, else many.
func plural(n int64, one, many string) string {
	if n == 1 {
		return one
	}
	return many
}

// ignoredText lists the entries ignored per directory of the layout, `queue 1, holds 2`, leaving
// out a directory with none; "" when nothing was ignored.
func ignoredText(ignored map[string]int) string {
	var parts []string
	for _, dir := range []string{store.QueueDir, store.HoldsDir, store.CancelDir, store.StartDir, store.OrderDir} {
		if n := ignored[dir]; n > 0 {
			parts = append(parts, fmt.Sprintf("%s %d", dir, n))
		}
	}
	return strings.Join(parts, ", ")
}

// ---------------------------------------------------------------- JSON output

type jsonStatus struct {
	Schema           int            `json:"schema"`
	StateDir         string         `json:"state_dir"`
	StateDirExists   bool           `json:"state_dir_exists"`
	Format           int            `json:"format"`
	FormatPresent    bool           `json:"format_present"`
	FormatUnderstood bool           `json:"format_understood"`
	FormatError      string         `json:"format_error"`
	Gen              int64          `json:"gen"`
	ReconciledNS     int64          `json:"reconciled_ns"`
	ConfigError      string         `json:"config_error"`
	ConfigWarnings   []string       `json:"config_warnings"`
	Degraded         *jsonDegraded  `json:"degraded"`
	Section          jsonSection    `json:"section"`
	Mem              *jsonMem       `json:"mem"`
	Watch            jsonWatch      `json:"watch"`
	Holds            []jsonHold     `json:"holds"`
	Tickets          []jsonTicket   `json:"tickets"`
	DeadHolds        []string       `json:"dead_holds"`
	CancelRequests   []string       `json:"cancel_requests"`
	StartRequests    []jsonStart    `json:"start_requests"`
	Head             *string        `json:"head"`  // the ticket a waiter's re-election would pick; null with none
	Yield            *jsonYield     `json:"yield"` // the head's valid yield record; null with none
	Ignored          map[string]int `json:"ignored"`
	ObservedS        float64        `json:"observed_s"`
	Docker           *jsonDocker    `json:"docker,omitempty"` // only with --docker
}

type jsonYield struct {
	Head       string `json:"head"`
	UntilNS    int64  `json:"until_ns"`
	LastPassNS int64  `json:"last_pass_ns"`
}

// yieldText says that a head lets short jobs go first, until when.
func yieldText(untilNS int64) string {
	return "letting short jobs go first until " + time.Unix(0, untilNS).Format("15:04")
}

// jsonStart is a pending start request: unanswered once older than startAnswerAge while its ticket
// still waits.
type jsonStart struct {
	Ticket     string  `json:"ticket"`
	AgeS       float64 `json:"age_s"`
	Unanswered bool    `json:"unanswered"`
}

// startAnswerAge is the age at which a start request whose ticket still waits is unanswered: a
// live run of this coreslot acts on it at its next poll.
const startAnswerAge = 10 * time.Second

// waitingTickets is the set of the ids of the live tickets r lists.
func waitingTickets(r engine.Report) map[string]bool {
	waiting := map[string]bool{}
	for _, t := range r.Tickets {
		waiting[t.ID] = waiting[t.ID] || !t.Dead
	}
	return waiting
}

// startRequests are r's pending start requests at nowNS.
func startRequests(r engine.Report, nowNS int64) []jsonStart {
	waiting := waitingTickets(r)
	out := []jsonStart{} // never null in the document
	for _, s := range r.Starts {
		var age time.Duration // 0 for a malformed body, whose time is unknown and which its run ignores
		if s.RequestedNS > 0 {
			age = time.Duration(max(nowNS-s.RequestedNS, 0))
		}
		out = append(out, jsonStart{Ticket: s.Ticket, AgeS: age.Seconds(), Unanswered: age > startAnswerAge && waiting[s.Ticket]})
	}
	return out
}

type jsonDegraded struct {
	Reason    string `json:"reason"`
	FirstNS   int64  `json:"first_ns"`
	Count     int64  `json:"count"`
	Malformed bool   `json:"malformed"`
}

// jsonSection is the admission section. Holder is null while the section is free. Its fields
// come from admit.lock's informational body: PID and EnteredNS are 0 when it is unreadable,
// and Alive (kill with signal 0) is null then; a holder that is not alive is a stale record.
type jsonSection struct {
	Held   bool        `json:"held"`
	Holder *jsonHolder `json:"holder"`
}

type jsonHolder struct {
	PID       int     `json:"pid"`
	EnteredNS int64   `json:"entered_ns"`
	HeldForS  float64 `json:"held_for_s"`
	Alive     *bool   `json:"alive"`
}

// jsonWatch is the watchdog: the level and E of the newest sample (no level without a fresh one),
// whether it protects and, if not, why, the hold of the next victim and how many jobs are learning.
type jsonWatch struct {
	Level        string  `json:"level"`
	ExcessPoints float64 `json:"excess_points"`
	Protecting   bool    `json:"protecting"`
	Reason       string  `json:"reason"`
	NextVictim   string  `json:"next_victim"`
	Learning     int     `json:"learning"`
	Mode         string  `json:"mode"`          // enforce or observe, holds or none
	ModeSource   string  `json:"mode_source"`   // config, or override (coreslot watch, this machine)
	ModeUntilNS  int64   `json:"mode_until_ns"` // when an override ends; 0 for until switched back or none
}

// jsonMem is the memory in MiB; null when the configuration or the machine's free memory cannot be read.
type jsonMem struct {
	ReservedMiB int64 `json:"reserved_mib"`
	FreeMiB     int64 `json:"free_mib"`
	MachineMiB  int64 `json:"machine_mib"`
	ReserveMiB  int64 `json:"reserve_mib"`
	HeadroomMiB int64 `json:"headroom_mib"`
	RoomMiB     int64 `json:"room_mib"` // free_mib before it is clamped at 0
}

type jsonHold struct {
	Name         string  `json:"name"`
	ID           string  `json:"id"`
	Label        string  `json:"label"`
	PID          int     `json:"pid"`
	StartNS      int64   `json:"start_ns"`
	HeldForS     float64 `json:"held_for_s"`
	ArrivalNS    int64   `json:"arrival_ns"`
	NeedMiB      int64   `json:"need_mib"`  // 0 for a run outside the budget
	AskedMiB     int64   `json:"asked_mib"` // the need asked: need_mib unless the hold was trimmed
	Trimmed      bool    `json:"trimmed"`
	TargetMiB    int64   `json:"target_mib,omitempty"`
	Forced       bool    `json:"forced"`  // admitted at once on a start request, whatever the room
	Quiet        bool    `json:"quiet"`   // marked quiet: no other job is admitted while it is live
	NoStop       bool    `json:"no_stop"` // marked do-not-stop: no stop round lists it
	FootprintMiB int64   `json:"footprint_mib"`
	Stops        int     `json:"stops"`
	OwnerExited  bool    `json:"owner_exited"` // the owner exited; a descendant holds the reservation
	Container    bool    `json:"container,omitempty"`
	NoCPUS       int64   `json:"no_cpu_s,omitempty"` // absent until its tree has used next to no CPU for 30 min
	TypicalS     int64   `json:"typical_s"`          // 0 when unknown
	LeftS        *int64  `json:"left_s"`             // null when typical_s is 0
	Stoppable    bool    `json:"stoppable"`
	// DockerFootprintMiB is present, 0 included, while its run counts its own containers.
	DockerFootprintMiB *int64 `json:"docker_footprint_mib,omitempty"`
	DockerNote         string `json:"docker_note,omitempty"`
	// DockerNeedMiB and DockerGrowthMiB are present while the hold is gated on Docker's VM: its
	// Docker need and the VM growth it reserves on the Mac.
	DockerNeedMiB   int64 `json:"docker_need_mib,omitempty"`
	DockerGrowthMiB int64 `json:"docker_growth_mib,omitempty"`
}

type jsonTicket struct {
	Name      string  `json:"name"`
	ID        string  `json:"id"`
	Label     string  `json:"label"`
	PID       int     `json:"pid"`
	NeedMiB   int64   `json:"need_mib"`
	CreatedNS int64   `json:"created_ns"`
	WaitedS   float64 `json:"waited_s"`
	Position  int     `json:"position"` // 1 is the head; 0 for a dead ticket
	State     string  `json:"state"`    // waiting, stalled or dead
	Stalled   *bool   `json:"stalled"`  // null unless --observe ran
	// ExpectedWaitS is the passing rule's expected wait for the first live ticket, null for every
	// other ticket and where the rule leaves it unknown.
	ExpectedWaitS *int64 `json:"expected_wait_s"`
	DockerNeedMiB int64  `json:"docker_need_mib,omitempty"` // a gated ticket's Docker need
	VMWait        bool   `json:"vm_wait,omitempty"`         // it fits on the Mac and waits for Docker's VM
	Quiet         bool   `json:"quiet"`                     // its marks, which act once it is admitted
	NoStop        bool   `json:"no_stop"`
}

func (v statusView) document() jsonStatus {
	r := v.rep
	d := jsonStatus{
		Schema: statusSchema, StateDir: r.StateDir, StateDirExists: r.StateDirExists, Format: r.Format, FormatPresent: r.FormatPresent,
		FormatUnderstood: r.FormatUnderstood, FormatError: r.FormatError, Gen: r.Gen, ReconciledNS: r.ReconciledNS, ConfigError: r.ConfigError, ConfigWarnings: nonNil(r.Config.Warnings),
		Section: jsonSection{Held: r.Section.Held}, Holds: []jsonHold{}, Tickets: []jsonTicket{},
		DeadHolds: nonNil(r.DeadHolds), CancelRequests: nonNil(r.Cancels), StartRequests: startRequests(r, v.nowNS),
		Ignored: map[string]int{}, ObservedS: v.observed.Seconds(),
	}
	if v.docker != nil {
		d.Docker = v.docker.document()
	}
	if r.Head != "" {
		d.Head = &r.Head
	}
	if y := r.Yield; y != nil {
		d.Yield = &jsonYield{Head: y.Head, UntilNS: y.UntilNS, LastPassNS: y.LastPassNS}
	}
	if r.Mem.Known {
		d.Mem = &jsonMem{ReservedMiB: r.Mem.ReservedMiB, FreeMiB: r.Mem.FreeMiB, MachineMiB: r.Mem.MachineMiB,
			ReserveMiB: r.Mem.ReserveMiB, HeadroomMiB: r.Mem.HeadroomMiB, RoomMiB: r.Mem.RoomMiB}
	}
	d.Watch = jsonWatch{ExcessPoints: r.Watch.Excess, NextVictim: r.Watch.NextVictim, Learning: r.Watch.Learning,
		Mode: modeName(r.Watch.Observe), ModeSource: r.Watch.ModeSource, ModeUntilNS: r.Watch.ModeUntilNS}
	d.Watch.Protecting, d.Watch.Reason = v.protection()
	if r.Watch.Fresh {
		d.Watch.Level = r.Watch.Level.String()
	}
	if r.Section.Held {
		h := &jsonHolder{PID: r.Section.PID, EnteredNS: r.Section.EnteredNS, HeldForS: sectionHeldFor(r.Section, v.nowNS).Seconds()}
		if r.Section.PID != 0 {
			alive := holderAlive(r.Section.PID)
			h.Alive = &alive
		}
		d.Section.Holder = h
	}
	if x := r.Degraded; x != nil {
		d.Degraded = &jsonDegraded{Reason: x.Reason, FirstNS: x.FirstNS, Count: x.Count, Malformed: x.Malformed}
	}
	for _, dir := range []string{store.QueueDir, store.HoldsDir, store.CancelDir, store.StartDir, store.OrderDir} {
		d.Ignored[dir] = r.Ignored[dir]
	}
	for _, h := range r.Holds {
		jh := jsonHold{Name: h.Name, ID: h.ID, AskedMiB: askedMiB(h), Trimmed: h.Trimmed, TargetMiB: h.TargetMiB, Forced: h.Forced, Quiet: h.Quiet, NoStop: h.NoStop, Label: h.Label, PID: h.PID, StartNS: h.StartNS,
			HeldForS: time.Duration(max(v.nowNS-h.StartNS, 0)).Seconds(), ArrivalNS: h.ArrivalNS,
			NeedMiB: h.NeedMiB, FootprintMiB: h.FootprintMiB, Stops: h.Stops, OwnerExited: h.OwnerExited,
			Container: h.Container, NoCPUS: holdNoCPUS(h), TypicalS: h.TypicalS, Stoppable: h.Stoppable,
			DockerFootprintMiB: h.DockerFootprintMiB, DockerNote: h.DockerNote, DockerNeedMiB: h.DockerNeedMiB, DockerGrowthMiB: h.DockerGrowthMiB}
		if h.TypicalS > 0 {
			jh.LeftS = &h.LeftS
		}
		d.Holds = append(d.Holds, jh)
	}
	for _, t := range v.tickets {
		jt := jsonTicket{Name: t.info.Name, ID: t.info.ID, Label: t.info.Label, PID: t.info.PID,
			NeedMiB: t.info.NeedMiB, CreatedNS: t.info.CreatedNS, WaitedS: t.waited.Seconds(),
			Position: t.position, State: t.state, DockerNeedMiB: t.info.DockerNeedMiB, VMWait: t.info.Noted,
			Quiet: t.info.Quiet, NoStop: t.info.NoStop}
		if t.info.WaitKnown {
			jt.ExpectedWaitS = &t.info.WaitS
		}
		if v.observed > 0 {
			stalled := t.state == "stalled"
			jt.Stalled = &stalled
		}
		d.Tickets = append(d.Tickets, jt)
	}
	return d
}

func nonNil(s []string) []string {
	if s == nil {
		return []string{}
	}
	return s
}

// writeJSON writes the document with labels exactly as stored: encoding/json escapes the C0
// controls, wire.EscapeJSON the other characters that act on a terminal (C1 controls, bidi
// controls), and every valid UTF-8 label decodes to the same string.
func (v statusView) writeJSON(w interface{ Write([]byte) (int, error) }) error {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", "  ")
	if err := enc.Encode(v.document()); err != nil {
		return err
	}
	_, err := w.Write(wire.EscapeJSON(buf.Bytes()))
	return err
}
