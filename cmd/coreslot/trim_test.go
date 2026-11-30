//go:build unix

package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/core-slot/coreslot/internal/engine"
	"github.com/core-slot/coreslot/internal/spec"
	"github.com/core-slot/coreslot/internal/store"
	"github.com/core-slot/coreslot/internal/wire"
)

// trimIn runs trimCommand in this process against dir, so that a test can shorten its wait.
func trimIn(t *testing.T, dir string, args ...string) (code int, stdout, stderr string) {
	t.Helper()
	t.Setenv("CORESLOT_STATE_DIR", dir)
	stdout, stderr = capture(t, func(io IO) { code = trimCommand(args, io) })
	return code, stdout, stderr
}

// shortTrimWait makes trimCommand wait d for the run's answer until the test ends.
func shortTrimWait(t *testing.T, d time.Duration) {
	t.Helper()
	saved := trimAnswerWait
	trimAnswerWait = d
	t.Cleanup(func() { trimAnswerWait = saved })
}

// holdIDOf is the id `status` prints for g's hold.
func holdIDOf(t *testing.T, g *engine.Grant) string {
	t.Helper()
	id, ok := wire.ParseName(g.HoldName())
	if !ok {
		t.Fatalf("hold name %q", g.HoldName())
	}
	return id.String()
}

// answerTrim stands in for g's run: once trim.json names g's hold it applies f to the hold's body,
// as a run does at its tick, or with f nil ends the hold. It gives up when the test ends.
func answerTrim(t *testing.T, g *engine.Grant, f func(h *wire.Hold)) {
	t.Helper()
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	t.Cleanup(func() { cancel(); <-done })
	go func() {
		defer close(done)
		for ctx.Err() == nil {
			if trimRequested(g) && f == nil {
				g.Close()
				return
			}
			if trimRequested(g) {
				if err := g.UpdateHold(f); err != nil {
					t.Errorf("answering the trim: %v", err)
				}
				return
			}
			time.Sleep(20 * time.Millisecond)
		}
	}()
}

// trimRequested is whether trim.json asks to trim g's hold.
func trimRequested(g *engine.Grant) bool { found, _ := g.TrimRequest(); return found }

func trimFileExists(dir string) bool {
	_, err := os.Lstat(filepath.Join(dir, store.TrimFile))
	return err == nil
}

// trim takes exactly one hold, by id or by --label, and --to a size of at least 1 MiB with an id
// alone; anything else is a usage error that prints the usage. Mutations: accept both an id and
// --label → exit 75 or 0 for that case, red; accept --to with --label → exit 75, red.
func TestTrimUsage(t *testing.T) {
	dir := budgetDir(t, 512)
	id := wire.ID{OrderKey: 1, PID: 2, Seq: 3}.String()
	for _, args := range [][]string{{"trim"}, {"trim", id, "--label", "x"}, {"trim", "--label", "x", id}, {"trim", id, id}, {"trim", "not-an-id"},
		{"trim", "--label", "x", "--to", "3G"}, {"trim", id, "--to", "0M"}, {"trim", id, "--to", "3T"}} {
		r := cli(t, baseEnv(dir), args...)
		if r.code != 64 {
			t.Errorf("%q: exit %d, want 64 (stderr %q)", args, r.code, r.stderr)
		}
		if args[len(args)-1] != "not-an-id" && !strings.Contains(r.stderr, trimUsage) {
			t.Errorf("%q: stderr %q, want the usage", args, r.stderr)
		}
	}
	if r := cli(t, baseEnv(dir), "trim", "--help"); r.code != 0 || !strings.Contains(r.stdout, trimUsage) {
		t.Errorf("trim --help: exit %d, stdout %q; want 0 and the usage", r.code, r.stdout)
	}
	if r := cli(t, baseEnv(dir), "help"); !strings.Contains(r.stdout, "\n  trim ") {
		t.Errorf("the usage does not list trim:\n%s", r.stdout)
	}
}

// Each request that could do nothing is refused with exit 75 and its own sentence, and none writes
// trim.json; a hold that reserves nothing is not a refusal, and writes none either. Mutations: write
// the request before the engine's checks (TrimContext) → trim.json exists after each case, red;
// handle ErrNothingReserved as a refusal → exit 75 for "nothing reserved", red.
func TestTrimRefusals(t *testing.T) {
	t.Run("no state directory", func(t *testing.T) {
		dir := filepath.Join(t.TempDir(), "never ran")
		r := cli(t, baseEnv(dir), "trim", wire.ID{OrderKey: 1, PID: 2, Seq: 3}.String())
		if r.code != 75 || !strings.Contains(r.stderr, "no state directory yet (nothing has run)") {
			t.Errorf("exit %d, stderr %q; want 75 and no state directory", r.code, r.stderr)
		}
		if _, err := os.Lstat(dir); err == nil {
			t.Error("trim created the state directory")
		}
	})

	dir := budgetDir(t, 4096)
	c := openLib(t, dir)
	live := hold(t, c, "live", 512)
	exited := hold(t, c, "exited", 512)
	if err := exited.UpdateHold(func(h *wire.Hold) { h.ChildExited = true }); err != nil {
		t.Fatal(err)
	}
	open, err := c.FailOpen(spec.Request{Label: "open", NeedMiB: 256}, "test")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { open.Close() })
	ids := map[string]string{} // status exits 3: the hold outside the budget recorded degraded mode
	for _, h := range statusDoc(t, dir, 3)["holds"].([]any) {
		h := h.(map[string]any)
		ids[h["label"].(string)] = h["id"].(string)
	}
	if ids["live"] != holdIDOf(t, live) {
		t.Fatalf("status gives the hold the id %q, want %q", ids["live"], holdIDOf(t, live))
	}
	for _, c := range []struct {
		name, id string
		code     int
		want     string // stderr for a refusal, stdout otherwise
	}{
		{"no such hold", wire.ID{OrderKey: 1, PID: 2, Seq: 3}.String(), 75, "coreslot: trim: no live hold " + wire.ID{OrderKey: 1, PID: 2, Seq: 3}.String() + " (it has ended, or the id is not a hold's)\n"},
		{"nothing reserved", ids["open"], 0, "coreslot: open reserves nothing (it runs outside the budget): nothing to lower\n"},
		{"command exited", ids["exited"], 75, "coreslot: trim: the command of exited has exited; its run is releasing the hold\n"},
	} {
		r := cli(t, baseEnv(dir), "trim", c.id)
		got := r.stdout
		if c.code != 0 {
			got = r.stderr
		}
		if r.code != c.code || got != c.want {
			t.Errorf("%s: exit %d, stdout %q, stderr %q; want %d and %q", c.name, r.code, r.stdout, r.stderr, c.code, c.want)
		}
		if trimFileExists(dir) {
			t.Fatalf("%s: trim.json written", c.name)
		}
	}
	if r := cli(t, baseEnv(dir), "trim", "--label", "nobody"); r.code != 75 || r.stderr != "coreslot: trim: no live hold reserving memory has the label nobody\n" {
		t.Errorf("--label nobody: exit %d, stderr %q; want 75", r.code, r.stderr)
	}

	t.Run("another format", func(t *testing.T) {
		dir := stateDir(t, "")
		if err := os.WriteFile(filepath.Join(dir, "FORMAT"), []byte(foreignFormat), 0o600); err != nil {
			t.Fatal(err)
		}
		r := cli(t, baseEnv(dir), "trim", wire.ID{OrderKey: 1, PID: 2, Seq: 3}.String())
		want := fmt.Sprintf("coreslot: trim refused: state format %d is not supported; run coreslot doctor --reset\n", store.Format+1)
		if r.code != 75 || r.stderr != want {
			t.Errorf("exit %d, stderr %q; want 75 and %q", r.code, r.stderr, want)
		}
		if trimFileExists(dir) {
			t.Error("trim under another format wrote trim.json")
		}
	})

	t.Run("section busy", func(t *testing.T) {
		dir := stateDir(t, "")
		st, err := store.Open(dir)
		if err != nil {
			t.Fatal(err)
		}
		sec, err := st.Enter(context.Background())
		if err != nil {
			t.Fatal(err)
		}
		defer sec.Leave()
		if _, _, err := sec.Format(); err != nil { // writes admit.lock's body: this pid
			t.Fatal(err)
		}
		r := cli(t, baseEnv(dir), "trim", wire.ID{OrderKey: 1, PID: 2, Seq: 3}.String())
		pid := fmt.Sprintf("pid %d", os.Getpid())
		if r.code != 75 || !strings.HasPrefix(r.stderr, "coreslot: trim refused: the admission section stayed held for 1s") ||
			!strings.Contains(r.stderr, pid) || !strings.HasSuffix(r.stderr, "; no request was written\n") {
			t.Errorf("exit %d, stderr %q; want 75, the section held by %s", r.code, r.stderr, pid)
		}
		if trimFileExists(dir) {
			t.Error("trim with the section held wrote trim.json")
		}
	})
}

// A label names one live hold that reserves memory; several are a refusal that lists their ids,
// and a hold outside the budget with that label is not one of them. Mutation: count the holds
// that reserve nothing → "2 live holds" for solo, red.
func TestTrimByLabelAmbiguous(t *testing.T) {
	shortTrimWait(t, 300*time.Millisecond)
	dir := budgetDir(t, 4096)
	c := openLib(t, dir)
	a, b := hold(t, c, "twin", 512), hold(t, c, "twin", 512)
	solo := hold(t, c, "solo", 512)
	open, err := c.FailOpen(spec.Request{Label: "solo", NeedMiB: 256}, "test")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { open.Close() })

	code, _, stderr := trimIn(t, dir, "--label", "twin")
	ids := []string{holdIDOf(t, a), holdIDOf(t, b)}
	if ids[0] > ids[1] {
		ids[0], ids[1] = ids[1], ids[0]
	}
	want := "coreslot: trim: 2 live holds have the label twin; trim one by id: " + ids[0] + ", " + ids[1] + "\n"
	if code != 75 || stderr != want {
		t.Errorf("--label twin: exit %d, stderr %q; want 75 and %q", code, stderr, want)
	}
	if trimFileExists(dir) {
		t.Fatal("an ambiguous label wrote trim.json")
	}
	if code, _, stderr := trimIn(t, dir, "--label", "solo"); code != 0 {
		t.Fatalf("--label solo: exit %d (stderr %q)", code, stderr)
	}
	if !trimRequested(solo) {
		t.Error("--label solo wrote no request for solo's hold")
	}
	if trimRequested(a) {
		t.Error("--label solo asked a twin to trim")
	}
}

// The command says what the run answered: lowered; following with nothing released yet; already
// following; the hold ended before an answer; or no answer, which is not a refusal. A container
// hold adds what is not measured. Mutations: take a lowered need_mib as the answer instead of
// trimmed → the case that sets trimmed alone gets "has not answered yet", red; read a hold that is
// gone as no answer → "ended" gets "has not answered yet", red; leave Trimmed out of the
// snapshot's hold (engine's info) → every answered case gets "has not answered yet", red. A lowered
// answer carries a fresh sample, as a ticking run's does: a hold its run does not measure reserves
// what it asked for.
func TestTrimAnswers(t *testing.T) {
	const asked = 4000
	lowered := func(h *wire.Hold) {
		h.Trimmed, h.AskedMiB, h.NeedMiB, h.FootprintMiB, h.SampledNS = true, asked, 600, 200, store.NowNS()
	}
	following := func(h *wire.Hold) { h.Trimmed, h.AskedMiB, h.FootprintMiB = true, asked, 3000 }
	cases := []struct {
		name      string
		container bool
		end       bool               // the hold ends once asked, unanswered
		before    func(h *wire.Hold) // the body before the command
		answer    func(h *wire.Hold) // the run's answer; nil for none
		want      []string           // the lines printed
	}{
		{name: "lowered", answer: lowered,
			want: []string{"coreslot: x reserves 600 MiB now (asked 3.9 GiB) and follows what it uses"}},
		{name: "following", answer: following,
			want: []string{"coreslot: x follows what it uses from now on; nothing is released yet (asked 3.9 GiB); coreslot status shows its reservation when it falls"}},
		{name: "ended", end: true,
			want: []string{"coreslot: x: asked, but the hold ended before its run answered"}},
		{name: "no answer",
			want: []string{"coreslot: x: asked; the run has not answered yet. A run started by an older coreslot never will; see coreslot status"}},
		{name: "already", before: lowered,
			want: []string{"coreslot: x already follows what it uses (reserves 600 MiB, asked 3.9 GiB)"}},
		{name: "container", container: true, answer: lowered,
			want: []string{"coreslot: x reserves 600 MiB now (asked 3.9 GiB) and follows what it uses",
				"coreslot: its containers' memory is not measured, so its reservation follows the client's own memory"}},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			shortTrimWait(t, 1500*time.Millisecond)
			dir := budgetDir(t, 16384)
			writeConfig(t, dir, "[memory]\nreserve = \"0\"\n")
			g := hold(t, openLib(t, dir), "x", asked)
			if err := g.UpdateHold(func(h *wire.Hold) {
				h.Container = c.container
				if c.before != nil {
					c.before(h)
				}
			}); err != nil {
				t.Fatal(err)
			}
			if c.answer != nil || c.end {
				answerTrim(t, g, c.answer)
			}
			code, stdout, stderr := trimIn(t, dir, holdIDOf(t, g))
			if want := strings.Join(c.want, "\n") + "\n"; code != 0 || stdout != want {
				t.Errorf("exit %d, stdout %q (stderr %q); want 0 and %q", code, stdout, stderr, want)
			}
		})
	}
}

// trim <id> --to SIZE, the id first. Asked 8 GiB, it refuses above that with
// 64 and writes nothing; it writes {"to_mib":N} and waits for the target, past a hold already
// trimmed; a plain trim after a target writes {} and waits for the target to go; a hold that
// reserves nothing is exit 0 before any bound; a body that does not parse is written unbounded and
// the wait ends on the run's clamped target. Mutations: no bound → 9216 written, exit 0, red;
// fs.Parse in place of parseInterleaved → 64 for every id-first case, red; the old early return on
// trimmed → "already follows" for the plain case, red; wait for trimmed alone → the target case
// prints the plain answer, red; the bound before the check of what it reserves → 64, red; the
// bound on a torn body → 64, red; wait for target_mib equal to N → the torn case does not answer, red.
func TestTrimTo(t *testing.T) {
	answered := func(need, target int64) func(h *wire.Hold) {
		return func(h *wire.Hold) {
			h.Trimmed, h.AskedMiB, h.NeedMiB, h.TargetMiB, h.SampledNS = true, 8192, need, target, store.NowNS()
		}
	}
	for _, c := range []struct {
		name, to       string
		torn, open     bool
		before, answer func(h *wire.Hold)
		code           int
		entry          string // trim.json's entry for the hold; "" for no file
		want           string // stderr for exit 64, stdout otherwise
	}{
		{name: "above asked", to: "9216M", code: 64, want: "coreslot: trim --to: at most the 8 GiB it asked for\n"},
		{name: "target", to: "3072M", before: answered(1843, 0), answer: answered(3072, 3072), entry: `{"to_mib":3072}`,
			want: "coreslot: x reserves 3 GiB now and at least 3 GiB from now on, more if it uses more (asked 8 GiB)\n"},
		{name: "plain after a target", before: answered(3072, 3072), answer: answered(1843, 0), entry: `{}`,
			want: "coreslot: x reserves 1.8 GiB now (asked 8 GiB) and follows what it uses\n"},
		{name: "reserves nothing", to: "3072M", open: true, want: "coreslot: open reserves nothing (it runs outside the budget): nothing to lower\n"},
		{name: "torn body", to: "9216M", torn: true, answer: answered(8192, 8192), entry: `{"to_mib":9216}`,
			want: "coreslot: x reserves 8 GiB now and at least 8 GiB from now on, more if it uses more (asked 8 GiB)\n"},
	} {
		t.Run(c.name, func(t *testing.T) {
			shortTrimWait(t, 1500*time.Millisecond)
			dir := budgetDir(t, 16384)
			writeConfig(t, dir, "[memory]\nreserve = \"0\"\n")
			e := openLib(t, dir)
			g := hold(t, e, "x", 8192)
			if c.open {
				var err error
				if g, err = e.FailOpen(spec.Request{Label: "open", NeedMiB: 256}, "test"); err != nil {
					t.Fatal(err)
				}
				t.Cleanup(func() { g.Close() })
			}
			if c.before != nil {
				if err := g.UpdateHold(c.before); err != nil {
					t.Fatal(err)
				}
			}
			if c.torn {
				if err := os.WriteFile(filepath.Join(dir, store.HoldsDir, g.HoldName()), []byte(`{"label":`), 0o600); err != nil {
					t.Fatal(err)
				}
			}
			if c.answer != nil {
				answerTrim(t, g, c.answer)
			}
			args := []string{holdIDOf(t, g)}
			if c.to != "" {
				args = append(args, "--to", c.to)
			}
			code, stdout, stderr := trimIn(t, dir, args...)
			if got := map[bool]string{true: stderr, false: stdout}[code == 64]; code != c.code || got != c.want {
				t.Errorf("exit %d, stdout %q, stderr %q; want %d and %q", code, stdout, stderr, c.code, c.want)
			}
			raw, err := os.ReadFile(filepath.Join(dir, store.TrimFile))
			if want := fmt.Sprintf(`{"holds":{%q:%s}}`, holdIDOf(t, g), c.entry); c.entry == "" && err == nil || c.entry != "" && string(raw) != want {
				t.Errorf("trim.json %q, %v; want %q", raw, err, map[bool]string{true: "none", false: want}[c.entry == ""])
			}
		})
	}
}

// A hold's line ends with its id, as a ticket's does; a trimmed one shows what it asked for and
// says it was trimmed. The document carries id, asked_mib (need_mib when the body has none) and
// trimmed on every hold. Mutations: print asked_mib as the body's alone → 0 for b, red; drop the
// trimmed word → red.
func TestStatusShowsHoldIDAskedTrimmed(t *testing.T) {
	rep := memReport()
	rep.Holds = []engine.HolderInfo{
		{Name: "n1", ID: "id-a", Label: "a", PID: 7, NeedMiB: 600, AskedMiB: 4000, Trimmed: true},
		{Name: "n2", ID: "id-b", Label: "b", PID: 8, NeedMiB: 512},
	}
	h := buildStatus(rep, 0, nil, 0).human()
	for _, want := range []string{"\n  a  pid 7  mem 600 MiB (asked 3.9 GiB)  held ", "  trimmed  id id-a\n", "\n  b  pid 8  mem 512 MiB  held ", "  id id-b\n"} {
		if !strings.Contains(h, want) {
			t.Errorf("status lacks %q:\n%s", want, h)
		}
	}
	if strings.Count(h, "asked") != 1 || strings.Count(h, "trimmed") != 1 {
		t.Errorf("status shows asked or trimmed on b:\n%s", h)
	}
	var doc struct {
		Holds []struct {
			ID        string `json:"id"`
			AskedMiB  *int64 `json:"asked_mib"`
			Trimmed   *bool  `json:"trimmed"`
			TargetMiB *int64 `json:"target_mib"`
		} `json:"holds"`
	}
	if err := json.Unmarshal([]byte(statusJSON(t, rep)), &doc); err != nil {
		t.Fatal(err)
	}
	if len(doc.Holds) != 2 {
		t.Fatalf("holds %+v", doc.Holds)
	}
	for i, want := range []struct {
		id      string
		asked   int64
		trimmed bool
	}{{"id-a", 4000, true}, {"id-b", 512, false}} {
		got := doc.Holds[i]
		if got.ID != want.id || got.AskedMiB == nil || *got.AskedMiB != want.asked || got.Trimmed == nil || *got.Trimmed != want.trimmed {
			t.Errorf("hold %d: %s; want id %q asked_mib %d trimmed %v", i, statusJSON(t, rep), want.id, want.asked, want.trimmed)
		}
	}
	// target_mib is present while a target is set, absent otherwise. Mutation: leave it out of
	// the document's hold → absent for a, red; drop omitempty → present for b, red.
	rep.Holds[0].TargetMiB = 3072
	doc.Holds = nil
	if err := json.Unmarshal([]byte(statusJSON(t, rep)), &doc); err != nil || doc.Holds[0].TargetMiB == nil || *doc.Holds[0].TargetMiB != 3072 || doc.Holds[1].TargetMiB != nil {
		t.Errorf("status --json: %s, %v; want target_mib 3072 on a alone", statusJSON(t, rep), err)
	}
}

// trim says a container hold's containers are not measured only when they are not: a hold with a
// Docker footprint follows them too, as status says. Mutation: dropping the footprint test prints
// the line for the measured hold.
func TestTrimContainerLineOnlyWithoutDockerPart(t *testing.T) {
	zero := int64(0)
	for _, c := range []struct {
		h    engine.HolderInfo
		said bool
	}{
		{engine.HolderInfo{Container: true}, true},
		{engine.HolderInfo{Container: true, DockerFootprintMiB: &zero}, false},
		{engine.HolderInfo{}, false},
	} {
		var b strings.Builder
		containerLine(&b, c.h)
		if said := strings.Contains(b.String(), "not measured"); said != c.said {
			t.Errorf("hold %+v: said %q, want the line %v", c.h, b.String(), c.said)
		}
	}
}
