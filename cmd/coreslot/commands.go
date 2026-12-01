package main

import (
	"bytes"
	"errors"
	"flag"
	"fmt"
	"time"

	"github.com/core-slot/coreslot/internal/spec"
	"github.com/core-slot/coreslot/internal/wire"
)

// text escapes text the program does not control so that a message stays on one line and
// cannot drive the terminal: labels, paths (CORESLOT_STATE_DIR is the environment's), values of
// the environment, command names, and the errors that embed any of them. Human output escapes
// their control characters and newlines; JSON output encodes them.
func text(s string) string { return wire.EscapeHuman(s) }

// The usage and the flags of status, cancel, trim, doctor, stats and report are the same on every
// platform: on Windows, where there is no budget (PROTOCOL.md section 16), they still decide
// whether an invocation asks for help, which prints on stdout and exits 0 for every command
// (section 19).

const statusUsage = `usage: coreslot status [--json] [--docker] [--observe DURATION]

--docker reads Docker Desktop's VM and its running containers from the Docker socket.
--observe watches the queue for DURATION to find STALLED tickets; a ticket is
STALLED after 10s without a refresh, so use 10s or more.`

const cancelUsage = `usage: coreslot cancel <ticket-id>
       coreslot cancel --label LABEL`

const startUsage = `usage: coreslot start <ticket-id> [--no-wait]
       coreslot start --label LABEL [--no-wait]

Starts a waiting job now, ahead of the queue, whatever memory is free. Its full
need still counts, so other jobs wait until memory frees up; if memory runs out,
the watchdog may stop it as it would any job that queued when it did.`

func startFlags() (fs *flag.FlagSet, label *string, noWait *bool) {
	fs = newFlagSet("coreslot start")
	return fs, fs.String("label", "", "start the one waiting ticket with this label"),
		fs.Bool("no-wait", false, "return once the request is written, without waiting for the run to start")
}

const moveUsage = `usage: coreslot move <ticket-id> --first | --last | --before <ticket-id> | --after <ticket-id>
       coreslot move --label LABEL --first | --last | --before <ticket-id> | --after <ticket-id>

Changes a waiting ticket's place in the queue without ending its run: --first and --last put it
ahead of or behind every ticket waiting now, --before and --after next to another one. Tickets
that arrive later queue behind it as usual.`

const quietUsage = `usage: coreslot quiet <id> [--off]

Marks a waiting or running job, by the id coreslot status shows: while it runs,
no other job starts; jobs already running go on. A waiting job keeps its place
and acts once it starts. The window ends when the job ends, however it ends, or
with --off.`

func quietFlags() (fs *flag.FlagSet, off *bool) {
	fs = newFlagSet("coreslot quiet")
	return fs, fs.Bool("off", false, "remove the mark")
}

const noStopUsage = `usage: coreslot no-stop <id> [--off]

Marks a waiting or running job, by the id coreslot status shows, so that the
watchdog never stops it; a round stops another job instead, or none.`

func noStopFlags() (fs *flag.FlagSet, off *bool) {
	fs = newFlagSet("coreslot no-stop")
	return fs, fs.Bool("off", false, "remove the mark")
}

const watchUsage = `usage: coreslot watch observe | enforce [--for DURATION]
       coreslot watch config`

func watchFlags() (fs *flag.FlagSet, forD *time.Duration) {
	fs = newFlagSet("coreslot watch")
	return fs, fs.Duration("for", 0, "end the switch after this long, then the configuration's mode applies")
}

const trimUsage = `usage: coreslot trim <hold-id> [--to SIZE]
       coreslot trim --label LABEL

Asks a running job's coreslot run to lower the job's reservation to what its
command uses, and to follow it from then on, up to what it asked for; with --to
(such as 6G or 6144M, at most what it asked for), to keep at least SIZE. The id
is the one coreslot status shows on the hold's line.`

func trimFlags() (fs *flag.FlagSet, label *string, toMiB *int64) {
	fs, toMiB = newFlagSet("coreslot trim"), new(int64)
	fs.Func("to", "keep at least this size, up to what the job asked for", func(v string) (err error) {
		if *toMiB, err = spec.ParseBytes(v); err == nil && *toMiB == 0 {
			err = errors.New("want more than 0")
		}
		return err
	})
	return fs, fs.String("label", "", "trim the one live hold with this label"), toMiB
}

const stopUsage = `usage: coreslot stop <hold-id>`

const doctorUsage = `usage: coreslot doctor [--clear] [--reset]`

const statsUsage = `usage: coreslot stats [--label LABEL] [--json]

Shows, per label, the window of its last 20 counted runs in the run log, the
need run learns from it, and the label's entry in needs.toml.`

func statsFlags() (fs *flag.FlagSet, label *string, asJSON *bool) {
	fs = newFlagSet("coreslot stats")
	return fs, fs.String("label", "", "only this label"), fs.Bool("json", false, "print the JSON document (schema 1)")
}

const reportUsage = `usage: coreslot report [--days N] [--json]

Summarizes the run log's last N days (default 7): runs, waits, memory stops and
the heaviest labels. It does not measure what the runs would have done without
coreslot.`

// maxReportDays bounds --days, so that the window's start stays a valid time.
const maxReportDays = 36500

func reportFlags() (fs *flag.FlagSet, days *int, asJSON *bool) {
	fs = newFlagSet("coreslot report")
	return fs, fs.Int("days", 7, "the window: the last N days"), fs.Bool("json", false, "print the JSON document (schema 1)")
}

func statusFlags() (fs *flag.FlagSet, asJSON, docker *bool, observe *time.Duration) {
	fs = newFlagSet("coreslot status")
	return fs, fs.Bool("json", false, "print the JSON document (schema 1)"),
		fs.Bool("docker", false, "read Docker Desktop's VM and its running containers"),
		fs.Duration("observe", 0, "watch the queue this long, to find STALLED tickets")
}

func cancelFlags() (fs *flag.FlagSet, label *string) {
	fs = newFlagSet("coreslot cancel")
	return fs, fs.String("label", "", "cancel the one waiting ticket with this label")
}

func moveFlags() (fs *flag.FlagSet, label *string, first, last *bool, before, after *string) {
	fs = newFlagSet("coreslot move")
	return fs, fs.String("label", "", "move the one waiting ticket with this label"),
		fs.Bool("first", false, "put it ahead of every waiting ticket"),
		fs.Bool("last", false, "put it behind every waiting ticket"),
		fs.String("before", "", "put it just ahead of this waiting ticket"),
		fs.String("after", "", "put it just behind this waiting ticket")
}

func doctorFlags() (fs *flag.FlagSet, doClear, doReset *bool) {
	fs = newFlagSet("coreslot doctor")
	return fs, fs.Bool("clear", false, "remove the degraded-mode record"),
		fs.Bool("reset", false, "empty the state directory, if nothing is live; a run log of format 7, 6, 5, 4 or 3 is kept")
}

// parseInterleaved parses args with fs, its flags before or after the positional arguments, and
// returns those in order.
func parseInterleaved(fs *flag.FlagSet, args []string) ([]string, error) {
	var positional []string
	for {
		if err := fs.Parse(args); err != nil {
			return nil, err
		}
		if fs.NArg() == 0 {
			return positional, nil
		}
		positional, args = append(positional, fs.Arg(0)), fs.Args()[1:]
	}
}

// newFlagSet returns a flag set that returns its errors to the caller and prints nothing itself.
func newFlagSet(name string) *flag.FlagSet {
	fs := flag.NewFlagSet(name, flag.ContinueOnError)
	fs.SetOutput(&bytes.Buffer{})
	return fs
}

// noBudget is status, cancel, trim, stop, doctor, stats or report where there is no budget to inspect,
// cancel or repair, and no run log to learn from (Windows). A request for help, recognized by the command's own flag set exactly as on unix,
// prints the usage on stdout and exits 0; anything else says why the command cannot work and
// exits 70.
func noBudget(name, usage string, fs *flag.FlagSet, args []string, io IO) int {
	if errors.Is(fs.Parse(args), flag.ErrHelp) {
		fmt.Fprintln(io.Stdout, usage)
		return 0
	}
	fmt.Fprintf(io.Stderr, "coreslot: %s: Windows has no coreslot budget\n", name)
	return exitInternal
}
