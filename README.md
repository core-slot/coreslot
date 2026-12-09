# coreslot

[![CI](https://github.com/core-slot/coreslot/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/core-slot/coreslot/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/core-slot/coreslot?sort=semver)](https://github.com/core-slot/coreslot/releases/latest)
[![License: MIT](https://img.shields.io/github/license/core-slot/coreslot)](LICENSE)

Four coding agents on one laptop each start a test suite or a build, and each of those sizes itself
to the whole machine. Together they need more memory than the machine has: it swaps, and every
build slows to a crawl. On the Claude Code tracker, a Mac running many agents ended with its swap
full and a load average of about 726
([anthropics/claude-code#101193](https://github.com/anthropics/claude-code/issues/101193)).

**coreslot is a memory guard for those heavy commands**, on macOS (Apple silicon) and Linux. Put
`coreslot run` in front of one, and it starts when the machine has the memory for it.
On a 16 GiB Mac, 16 agents started real checks 2 s apart; coreslot queued them, and none failed
where 43 failed without it. Counting six CPU-timing tests that it does not help with, 12 checks
failed with it, all Vue runs, against 45 without it ([Measured](#measured)).

<!-- DEMO: a 20-second recording of docs/demo/demo.sh goes here once the maintainer has approved it. -->

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/menubar-dark.png">
  <img src="docs/img/menubar-light.png" width="420" alt="The coreslot menu bar popover, with sample data: two commands running with the memory each uses and reserves, two waiting in queue order, each saying it needs 1 GiB while about 245 MiB is free, and a bar of where the machine's memory is.">
</picture>

The optional macOS menu bar app, [coreslot-menubar](https://github.com/core-slot/coreslot-menubar),
shows what runs, what waits and why; coreslot itself is the command line below.
On several machines each runs its own coreslot, and a pool lets a waiting run go to whichever
starts it first; the app shows each of them ([Several machines](#several-machines)).

```sh
brew install core-slot/tap/coreslot
```

Without Homebrew, on macOS (Apple silicon):

```sh
curl -fsSL https://github.com/core-slot/coreslot/releases/download/v0.18.1/coreslot_0.18.1_darwin_arm64.tar.gz | tar -xzf - coreslot
sudo install -d /usr/local/bin && sudo install coreslot /usr/local/bin/   # or any directory on your PATH
```

On Linux take `linux_amd64` or `linux_arm64`. To check the checksum and the build provenance first,
see [Install](#install). Then:

```sh
coreslot run --restart=yes -- go test ./...   # starts when the memory is there
coreslot status                                # what runs, what waits, and why
```

What happens next:

- **It waits for room, in one queue.** The first run of a command reserves a default (the smaller
  of 4 GiB and a quarter of the machine's memory); later runs reserve what its earlier runs used.
  A command that does not fit waits its turn and says why.
- **It stops its own commands only under real danger.** When the machine is paging hard or swap is
  about to run out, it kills the newest restartable command it started and runs it again once
  memory is calm.
- **It guards only what you start with `coreslot run`.** Nothing else is queued, slowed or killed.
  There is no daemon and no root: the state is a directory of files and `flock(2)` locks.

## For coding agents

A [Claude Code plugin](integrations/claude-code/README.md) refuses a bare `go test ./...`,
`cargo test` or `pytest -n 8` once and offers it back as `coreslot run --restart=yes -- <the same
command>`:

```text
/plugin marketplace add core-slot/coreslot
/plugin install coreslot@coreslot
```

The plugin installs from a release tag, not from `main`. Other agents get the same rule as a
short paragraph in their instructions
([the snippet](integrations/claude-code/README.md#other-coding-agents)).

## Measured

**Sixteen agents on a 16 GiB Mac.** On a MacBook Air (Apple M4, `Mac16,12`) on 2026-12-03, the
published 0.15.1 and no coreslot at all took turns on ten sets of 16 agents arriving 2 s apart.
Each agent ran one real check of a public project at a pinned commit: ten commands of seven kinds
(a VS Code type check, FastAPI's and SQLAlchemy's test suites, Vue's vitest suite, Caddy's
`go test`, Caddy's `go build` in a `golang` container in Docker Desktop's VM, mypy and ruff), with
a 600 s limit from the agent's arrival that includes its wait in coreslot's queue. 600 s is the
largest timeout an agent's tool call allows; a shorter one, such as the 120 s default, would also
fail some of 0.15.1's queued checks. The arm that went first alternated, a rest came before every
set, and 0.15.1 learned each check's need from 42 alone runs before the sets. The claims were
registered before the first pair; each needed 9 of 10 pairs.

- **Without coreslot every set overloaded the Mac:** swap grew by 1.9 to 4.8 GiB and macOS's
  memory pressure sat at warn or above for 288 to 580 s of each set.
- **Failed checks:** 43 without coreslot (35 non-zero exits, 8 at the time limit; 3 to 12 a set),
  none with 0.15.1, Vue's six wall-clock tests counted apart (below). Fewer failures held in 10 of
  10 pairs (one-sided sign test, p = 0.001).
- **Time:** the mean time from an agent's arrival to its verdict was a median 0.31 of no coreslot's
  (0.17 to 0.42), and the whole set finished in a median 0.41 of the time (185 to 193 s with
  0.15.1). 0.15.1's queue peaked at 6 to 13 waiting checks a set.
- **Swap and kills:** with 0.15.1 swap did not grow and memory pressure never reached warn in any
  set; no check was killed.

**The limits of that run.** The load was raised before the run was registered, until no coreslot
failed checks and 0.15.1 did not (it last changed after the second smoke, and the last smoke still
had one 0.15.1 failure). Six of Vue's tests assert wall-clock times and fail under CPU contention
in both arms; coreslot gates memory, not CPU. They were set apart after the first smoke, when they
were 0.15.1's only failures. Counting them, 12 of 0.15.1's 20 Vue runs failed (25 test failures)
against 18 of 20 without coreslot (85), and 12 failed checks against 45 overall. Without coreslot
the other failures are also timing under CPU and memory contention together (test timeouts, the
600 s limit), and the run has no arm with a plain cap on concurrent jobs, so it does not say how
much of the result a job limit alone would give: coreslot's queue also cuts CPU concurrency. One
machine, one mix, no Rust check, default settings, the local record on in 0.15.1's arm only.

**At moderate load**, on the same Air from 2026-12-02 to 03, four agents ran five checks, with and
without six containers beside them; each rule held in 10 of 10 pairs (median time 0.80 and 0.63 of
no coreslot's). Neither arm failed a check there; with containers no coreslot grew swap by 3,516 to
5,723 MiB a pair and 0.15.1 by none.

**The watchdog.** Three memory hogs that each grow to 6 GiB start under a label that had learned
256 MiB, so all three are admitted and the Air runs short. Each demo passed, 5 of 5 after the
moderate run and 3 of 3 after the heavy one: the watchdog stopped hogs 2 and 3 once each when
coreslot's own memory level read red, never hog 1, and both ran again to exit 0. In two of the
first five, macOS's memory pressure never left normal.

**Nineteen agents on a Linux VM.** On 2026-12-03, in WSL2 (Ubuntu 24.04) on a Windows PC, with
12 CPUs, 31.3 GiB of memory and 8 GiB of swap, all the VM's, the published 0.15.1 and no
coreslot took turns on ten sets of 19 agents arriving 3 s apart, in ten fixed orders. Each agent ran
one real check of a public project at a pinned commit: eight kinds from six projects (a VS Code
type check of 7.0 GiB alone, seven times; VS Code's oxlint three times; Vue's vitest three times;
Prometheus's `go test` twice; SQLAlchemy's and FastAPI's test suites, mypy on FastAPI and ripgrep's
`cargo test` once each). Their peaks alone add up to 76.2 GiB, against the VM's 31.3 GiB of memory
plus the swap. The 600 s limit and the alternation are as on the Mac; 0.15.1 learned each check's
need from one alone run. Every claim, registered before the first pair, held in 10 of 10 pairs.

- **Without coreslot every set overloaded the VM:** swap grew by 8,064 to 8,096 MiB, all of it,
  available memory reached 0, and the kernel's out-of-memory killer acted 16 times.
- **Failed checks:** 49 of 190 without coreslot (2 to 9 a set), none of 190 with 0.15.1; fewer
  failures held in 10 of 10 pairs (one-sided sign test, p = 0.001). Of the 49, 14 were killed by a
  signal, 5 hit the time limit, 8 were test suites that exited non-zero, and 22 were ended by the
  run's emergency guard. Of the 8, 6 are timing under CPU and memory contention (FastAPI runs where
  a telemetry test's subprocess timed out), and 2 are SQLAlchemy runs where a greenlet concurrency
  test failed. The guard ends a set when available memory stays under 128 MiB for 180 s, so the VM does
  not freeze, and its unfinished checks count as failed; it did so in the no-coreslot sets of 3
  pairs.
- **With 0.15.1** swap did not grow, memory stall time (PSI `some`) was 0 s in every set against a
  median 109 s without it (20 to 248 s), the kernel killed nothing, and the watchdog stopped
  nothing. Its queue peaked at 6 to 11 waiting checks.
- **Time:** the whole set finished in a median 402 s against 464 s, and the mean time to a verdict
  was a median 176 s against 233 s; 44 of the 49 checks that failed without coreslot ended early,
  and an agent would have to run them again.

**The limits of that run.** One VM on a Windows PC that a person also uses, not native Linux; one
mix, tuned in smokes on the same host before the run was registered. Its size was raised until no
coreslot lost checks to the out-of-memory killer. The VS Code type check leaves out the project's
tests, so that a second wave fits the limit. Vue's per-test timeout is 60 s instead of 5 s, and
137 of its 3,783 tests (the `Suspense` suite and a performance test) are left out: they failed in
both arms from CPU load alone. SQLAlchemy's `test/orm` and FastAPI's CLI test are left out so that
each check passes alone at its commit. The emergency guard is the harness's, not coreslot's. CPU
contention is in both arms, and there is no arm with a plain cap on concurrent
jobs. The sampler itself paged in the no-coreslot sets, so its lowest readings may miss a moment;
swap, stall and kill counts are counter differences. Default settings, the local record on in
0.15.1's arm only.

**At moderate load on Linux**, on the same VM the same day, four synthetic gates of 7 to 10 GiB,
34 GiB together, started 1 s apart; every claim held in 10 of 10 pairs. Without coreslot swap grew
by 1.3 to 3.1 GiB a pair and stalls were 1 to 2 s a set, with no gate killed; with 0.15.1 swap did
not grow, the watchdog stopped nothing, and the mean time was a median 0.78 of no coreslot's (0.73
to 0.89).

**0.15.1 against Go 0.14.0**, in the Air's moderate-load run, without containers, with 0.15.1's run log
seeded from 0.14.0's learn so that both started from the same learned needs: it held in 10 of 10
pairs (p = 0.001), median ratio 0.999 (0.94 to 1.03); neither version failed a check, reached warn,
grew swap or stopped a command. 0.15.0 had shown the same on 2026-12-02 (median 0.995).

**What coreslot itself costs.** The same Air on 2026-12-02, a build of 0.15.1's code before its
version bump (the release differs from it only in its version string, tests and documents) against
Go 0.14.0, two runs each, alternating. Long rows are per process over a 120 s window after a 15 s
warm-up; one-shot rows are the median wall time of 200 runs. The local record was off in the
watching and `run` rows and on in the waiting and `status --json` rows, the same for both versions.

| | 0.15.1 | 0.14.0 |
|---|---|---|
| a `coreslot run` watching its command: CPU | 2.56 to 2.60 ms per second | 3.60 to 3.97 ms |
| its physical footprint | 2.55 to 2.56 MiB | 11.14 to 11.44 MiB |
| its threads and wakeups | 1 thread, 1.37 to 1.39 wakeups per second | 12 to 13, 50.5 to 53.2 |
| a run waiting behind the head of the queue: CPU | 0.49 to 0.66 ms per second | 0.73 to 0.96 ms |
| `coreslot run --restart=yes --mem 64M -- true`, start to exit, wall time | 4.19 to 4.22 ms | 6.62 to 6.70 ms |
| `coreslot status --json` beside 5 running commands, wall time | 1.78 ms | 3.73 to 3.74 ms |

On Linux (WSL2 on an AMD Ryzen 7 5700G, the same commit built for Linux, the same scenarios and
evening), a watching run
used 1.17 to 1.26 ms of CPU per second and 0.25 MiB of private memory, against 0.14.0's 3.22 to
3.30 ms and 6.91 to 6.93 MiB. The macOS binary is 1,448,464 bytes; each release archive is under
900 kB.

Earlier releases were measured against running the same work without coreslot
([the runs, their records and their limits](evidence/air-v04/README.md)). Admission has changed
since v0.5.0, so those numbers are not repeated here.

## When you do not need coreslot

- One agent, or work that never overlaps, on a machine with plenty of memory.
- Work that runs elsewhere (CI, a cloud sandbox) and never shares your laptop.
- A tool that already queues its own heavy work and is the only one that does.

## Why not ...

| Instead of coreslot | Good at | Where it stops |
|---|---|---|
| Tuning each tool (`make -jN`, `pytest -n`, `--maxWorkers`) | No new tool; the right fix when one command runs at a time | Each tool sizes itself without knowing the others, so four tuned commands still overlap, and a worker count is not a memory size. |
| `nice`, `taskset` | Keeping the desktop responsive under CPU load | They share CPU time, not memory: a lower priority does not make a test suite need less of it. |
| cgroup memory limits (`systemd-run -p MemoryMax=`) | A hard cap the kernel enforces | A command over its cap is killed, not queued; Linux only. Pair one with coreslot: coreslot decides when to start, the cap bounds what one command may take. |
| The kernel's out-of-memory killer, or a userspace one | Keeping a machine alive when memory runs out | It acts after the slowdown, picks its victim anywhere on the machine, your editor included, and neither queues nor restarts. |
| GNU parallel's `sem`, a lock file | Simple, and fine when one slot count fits every command | One fixed count for all commands: it does not know what a command needs or how much memory is free. |
| The `make` jobserver | Sharing job slots inside one build | Each top-level build has its own pool, and memory is not counted. |
| Running agents in the cloud | Not sharing a laptop at all | Do it where you can; coreslot is for work that stays on your machine. |

## Install

Download the archive for your system from the
[releases page](https://github.com/core-slot/coreslot/releases): `coreslot_<version>_darwin_arm64.tar.gz`
for macOS on Apple silicon, `coreslot_<version>_linux_amd64.tar.gz` or
`coreslot_<version>_linux_arm64.tar.gz` for Linux on x86_64 or arm64 (static musl binaries). Each
holds the `coreslot` binary, `LICENSE`, `README.md`, `PROTOCOL.md`, `CHANGELOG.md` and
`THIRD_PARTY_LICENSES.md`. Each release carries `checksums.txt` and a build-provenance
attestation for every archive. Download the archive and `checksums.txt`, from the releases page or
with `gh`, and check both before you extract it:

```sh
gh release download v<version> --repo core-slot/coreslot \
  -p coreslot_<version>_darwin_arm64.tar.gz -p checksums.txt
shasum -a 256 -c checksums.txt --ignore-missing
gh attestation verify coreslot_<version>_darwin_arm64.tar.gz --repo core-slot/coreslot \
  --signer-workflow core-slot/coreslot/.github/workflows/release.yml --source-ref refs/tags/v<version>
tar -xzf coreslot_<version>_darwin_arm64.tar.gz
```

Or build it from a checkout with the Rust toolchain that `rust-toolchain.toml` names:

```sh
cargo install --locked --path crates/coreslot
```

`brew install core-slot/tap/coreslot` installs the same archives: the formula carries the
checksums of the release's `checksums.txt`. There is no build for Intel Macs or Windows. The
binaries are not signed with an Apple Developer ID. `curl` and `cargo` do not quarantine what
they write, but a browser does: if macOS refuses to run a binary extracted from a downloaded
archive, clear the attribute once with `xattr -d com.apple.quarantine ./coreslot`.

`coreslot version` prints the version and the protocol format it implements (8). **Upgrading from
0.14.0 or earlier:** 0.15 does not use an older state directory; its runs start unbudgeted with a
notice until `coreslot doctor --reset`, which keeps the run log, so no command learns its memory
need again. Do not run 0.14 and 0.15 on one machine. **From 0.15 to 0.16:** set again a watchdog
mode set with `coreslot watch`. **From 0.16:** `[memory]` is no longer read, and a level or reserve
set with `coreslot memory` reads as a reserve of 0; set it again as `coreslot memory <N>%`. To
uninstall, remove the binary, the state directory and `~/.config/coreslot/`, and `~/.coreslot-fw/`
if an earlier release left it.

## Usage

```sh
coreslot run --restart=yes -- pytest -n 8                 # label "pytest@proj", need learned from earlier runs
coreslot run --restart=yes --mem 3G -- make test          # say what it needs when it has no history
coreslot run --restart=yes --label gate:unit -- npm test  # a label of your own
coreslot run --restart=no -- ./migrate.sh                 # never killed and run twice
coreslot status            # the watchdog's level, running commands, the queue; --json for scripts
coreslot status --docker   # also Docker Desktop's VM and each running container
coreslot stats             # per label, what its need is learned from
coreslot report            # the last 7 days: runs, waits, memory stops, heaviest labels
coreslot doctor            # state directory, filesystem, permissions, format, readings
coreslot cancel <ticket-id>   # withdraw a waiting request; or --label L
coreslot start <ticket-id>    # start a waiting job now, out of turn
coreslot move <ticket-id> --first   # or --last, --before <id>, --after <id>
coreslot quiet <id>           # while this job runs, no other job starts; --off removes the mark
coreslot no-stop <id>         # the watchdog never stops this job; --off removes the mark
coreslot trim <hold-id>       # a running job reserves what it uses; --to SIZE: at least SIZE
coreslot stop <hold-id>       # SIGTERM to a running job's run; it is not restarted
```

`coreslot <command> --help` prints each command's usage, and [`PROTOCOL.md`](PROTOCOL.md) sections 13
and 12.5 define `cancel`, `move`, `start` and `trim` exactly.

While it waits, a run prints why, and every 30 s again:

```text
coreslot: waiting for mem 28.8 GiB: position 1 (0s); needs 28.8 GiB, 0 MiB free; holders: sleep pid 36022 mem 28.8 GiB (0s); if your tool has a time limit, run this in the background or raise the limit
```

An agent's tool call can time out before the wait ends, so run long waits in the background or raise
the tool's limit.

**`--restart=yes|no` is required** wherever coreslot could stop the command: when memory runs
short it kills the newest commands and runs them again from scratch. `--restart=yes` is for a
command that is safe to kill at any moment and run again (tests, builds, linters, type checks);
`--restart=no` for anything that changes the world outside its own output (databases,
migrations, deploys, pushes, sending messages, writing shared files), which is then never
stopped. When unsure, choose no. Without it such a run refuses with a usage error (exit 64) that
says so. A run in a terminal, a run nested inside another run, and a command named `docker`,
`docker-compose` or `podman` are never stopped and need no flag.

`--no-wait` refuses at once instead of queueing; `--timeout D` bounds all of the run's waiting,
restarts included, and `--on-timeout run` then runs the command outside the budget. To stop a run,
send `SIGTERM` to the `coreslot run` process, which relays it to the command's process group, or use
`coreslot stop <hold-id>`. Run a pipeline as one command with a label of its own:
`coreslot run --restart=yes --label gate:pipe -- sh -c 'a | b'`.

### Labels are automatic

Without `--label`, the label is the command's shape (its program and up to two leading word-like
arguments: `go test`, `npm run test`) and the name of the git repository it runs in, such as
`go test@proj`. The worktrees of one repository share it, so what a label learns follows the
project. A launcher (`caffeinate`, `env`, `nice`, `nohup`, `stdbuf`, `time`, `timeout`) takes the
shape of the command it runs: `timeout 10m npx jest` is `npx jest@proj`.

Commands with the same shape share one learned need. The shape ends at the first argument that
starts with `-` or a digit or contains `/`, `=` or `.`, so `python -m pytest` and `python -m mypy`
both become `python@proj`, and every `sh -c '…'` is `sh@proj`: give such commands a `--label`. Two
repositories with the same directory name share their automatic labels too.

### Exit status

A run exits with its command's own status. Otherwise 75 means refused (`--no-wait`, a timeout,
cancellation, `--strict`, giving up after 3 stops), 69 a run lost with the machine it was sent to
([Several machines](#several-machines)), 64 a usage error, 130 `Ctrl-C` while waiting,
126 / 127 a command that is not executable / not found, and 70 an internal error. `status` exits 3
while runs fail open, and `doctor` 1 when it finds a problem
([`PROTOCOL.md` section 19](PROTOCOL.md#19-exit-status)).

When the state directory cannot be used (a network filesystem, permissions open to group or others,
an invalid configuration), `run` fails open: it runs the command at once, says so on stderr and
exports `CORESLOT_UNBUDGETED`. `--strict` refuses instead. `coreslot doctor` names the fix.

## Several machines

Each machine runs its own coreslot, with its own queue and budget. A **pool** joins their queues
without a server: a run that waits on one machine also waits in the queue of each other machine it
may go to, at the place its own arrival gives it, and the first machine that admits it runs it
when that beats waiting here. coreslot runs `ssh` for this; nothing listens on a port.

**Opt in** on the machine that starts the runs: name the others in `config.toml` and let a label go
in `needs.toml`. `coreslot run --where auto` lets one run go without an entry, and `--where local`
keeps one here.

```toml
# config.toml
[pool]
name = "examplemac"            # this machine; default its short host name
[pool.hosts]
alpha = "alpha"                # a name, and what ssh is given: a lower-case host or Host alias
beta = "beta.local"

# needs.toml
[needs."npm test@proj"]
where = "anywhere"             # or ["alpha"]; "local", the default, never sends
needs = ["node"]               # programs the other machine must have
prepare = "npm ci"             # run there first when prepare_key's files change
prepare_key = ["package-lock.json"]
```

One `config.toml` can serve every machine when it leaves `name` out, so that each machine takes
its own host name: a host named as the machine reading it is left out.

Each other machine needs coreslot, `git` and key login without a prompt. `needs` are looked up on
its **login** `PATH` (`$SHELL -l`), so a `node` that nvm sets up in `~/.zshrc` must be set up in
`~/.zprofile` (or `~/.profile`) there. A run is offered only from the first 8 places of its queue,
from a git work tree with a commit (not shallow, no submodules or LFS), and never with `--no-wait`,
after a memory stop, or for a command named `docker`, `docker-compose` or `podman`.

**What travels:** the repository's objects, the whole history at its first send and only what
changed after; the working tree as it is, committed or not, as a commit on `HEAD`; the command
line, its label, `--mem`, what is left of `--timeout`, `needs` and `prepare`. **What does not:**
ignored files, untracked secret-looking files (`.env*`, `.npmrc`, `.netrc`, `*.pem`, `*.key`,
`id_*`, `*.p12`), which it names (`coreslot: left on this machine: .env.local`), and the
environment: the command runs with the other machine's login environment, in a workspace of its own
there. Ignored files the command makes there, a `node_modules`, stay in that workspace for the next
run. A secret once committed travels with the history.

A sent run says `coreslot: sent to alpha (waited 2m00s here)`, then passes on the command's output
and exit status. A pack over 50 MB adds its size to that line, since an unignored build directory
travels too. `status` lists it here as `sent: npm test@proj to alpha (12s)`, and there as a job
`from examplemac`. If the other machine cannot take it, or the send fails before its last byte, the
run goes back into this queue at its place. After that, a lost machine or session, a crash of
coreslot there, or a failed `prepare` ends it with **69** and a line that says which; it is never
run twice. A `coreslot run` here that is stopped, asleep, or blocked for 30 s because its caller
stopped reading its output loses its command there the same way. Each machine keeps the
repositories sent to it and their workspaces under `pool/` in its state directory, and removes a
workspace unused for 7 days and a repository unused for 30.

**By hand.** A label not opted in can run on another host over `ssh`, with `coreslot run` in front
of it there. A non-interactive `ssh` shell has only the system directories on its `PATH`, so add
the places [Install](#install) uses, or call coreslot by its full path:

```sh
ssh build-host 'export PATH="$PATH:/opt/homebrew/bin:/usr/local/bin:$HOME/.cargo/bin"
  cd ~/src/myproj && coreslot run --restart=yes --strict -- make test'
```

It waits in that host's queue and learns its need there. `--strict` refuses (75) instead of running
unbudgeted when the host's state cannot be used, and `--timeout D` or `--no-wait` let a caller try
another host; the command's own status passes through, so a 75 or 127 can also be the command's.
`coreslot status --json` over `ssh` shows a host's memory, jobs and queue
([`docs/status-json.md`](docs/status-json.md)). Everything that logs in as one user shares that
host's budget ([`PROTOCOL.md` section 4.1](PROTOCOL.md#41-location)).

**In the menu bar app.** [coreslot-menubar](https://github.com/core-slot/coreslot-menubar) 0.2.0
and later lists `ssh` hosts in Settings, Machines. While the popover is open it reads each at most
every 30 s with `coreslot status --json` over `ssh`, and a click shows that machine's memory bar,
jobs, queue and watchdog, with the same actions on its jobs: withdraw, reorder, start now, mark
quiet or no-stop, set a running job's reserve, stop. Since 0.2.1 it also reads what is outside
coreslot there with `ps`. Each host needs key login and coreslot 0.14 or later, on the
non-interactive `PATH` or in `/opt/homebrew/bin` or `~/.local/bin`. The app never starts a new
command on another machine; its "start now" starts one already waiting in that host's queue.
Nothing about several machines was measured.

## How it decides

**Admission.** A command's need is `--mem`, else its label's `mem` in `needs.toml`, else the 90th
percentile of what the label's last 20 runs held, else 1 MiB for a command named `docker`,
`docker-compose` or `podman`, else the smaller of 4 GiB and a quarter of the machine's memory. The
room is the free memory (on macOS free, speculative, purgeable and file-backed pages; on Linux
`MemAvailable`), less the reserve kept free for your own work (none by default), less what each
running command may still grow into. A command starts when its need fits the room; otherwise it waits in one first-in, first-out
queue. A command that fits may start ahead of a head that does not when its earlier runs say it ends
before the head could start, or, one at a time, while macOS reports normal memory pressure; a
command with no earlier run never does. When no coreslot command runs, the head starts once the
reserve is free.
After a command's peak, a learned or default need shrinks to what it has used lately plus a margin
([`PROTOCOL.md` sections 10 and 12](PROTOCOL.md#12-admission)).

**Container work.** A container's processes are not in the command's process tree. A command named
`docker`, `docker-compose` or `podman` with no pinned need passes the queue while another command
runs, waits only on the machine's real memory, and is never stopped. coreslot cannot see inside a
VM, so it does not prevent a container being killed there. `coreslot status --docker` reads Docker
Desktop on Docker VMM; OrbStack and Colima are not supported.

**When it kills.** Every running `coreslot run` measures how much of its command's time goes to
memory work, beyond what that label normally spends, while the kernel is paging:

| Level | When | Effect |
|---|---|---|
| yellow | the commands lose noticeably more time to memory than their normal | nothing new starts |
| red | they lose a large share of it for tens of seconds | the newest commands are killed until enough memory is free |
| floor | swap is nearly out of room and still growing | the same, at once |

A stopped command is killed with `SIGKILL` and queued again at its first arrival, so it keeps its
place; after the third stop it gives up and prints `coreslot: gave up after 3 memory stops`. Never
stopped: the oldest command still running unless an older one is starved, which is spared instead
(a run outside the budget never counts as the oldest), a `--restart=no` run, a label with
`no_restart = true`, a run marked `no-stop`, container work, and anything coreslot did not start. A process that left the
command's process group (`setsid`, a build daemon) survives a stop. A command is judged only after
a run of its label has completed and measured its normal; until then only the floor can stop it.
`[watch] mode = "observe"` does everything but the kill. The thresholds are fixed
([`PROTOCOL.md` sections 22 to 24](PROTOCOL.md#23-the-watchdog)), and
[the calibration notes](calibration/README.md#what-the-defaults-rest-on) say which of them recorded
runs of two Macs support.

## Configuration

Every key is optional. `~/.config/coreslot/config.toml` (the home directory comes from the password
database, not `$HOME`):

```toml
[watch]
mode = "enforce"      # "observe": everything but the kill

[telemetry]
enabled = false       # true: keep a local record of what each run waited for
```

By default coreslot may use all of the machine's memory: measurements run on the default, a reserve
would only lower them, and no fixed reserve covers a sudden burst such as many new browser tabs.
`coreslot memory 20%` keeps 20 % of this machine's memory free for your own work until set again
(`0%` goes back to the default); with no argument it prints the reserve and what everything outside
coreslot uses. The watchdog never reads the reserve, so raising it makes runs wait sooner but stops
none of them.

`needs.toml`, beside it, pins what a label needs or spares it from stop rounds. A label with a space
or an `@` is not a bare TOML key, so quote it:

```toml
[needs."go test@proj"]
mem = "3G"            # a pin: learning never replaces it

[needs."gate:docker"]
no_restart = true     # never stopped, so never run twice; wins over --restart=yes
```

The state lives in `~/Library/Application Support/coreslot/` on macOS and `~/.local/state/coreslot/`
on Linux, and must not be open to group or others. `CORESLOT_STATE_DIR` overrides it, with the
configuration, for a separate budget. The local record ([its files](docs/telemetry.md)) stays on
this machine, and [`docs/status-json.md`](docs/status-json.md) describes `status --json`.

## Status and limits

`v0`, one maintainer, a young tool with few users so far. Until `v1.0.0` anything may change
between minor releases, the CLI, the configuration and `status --json` included, and the
[changelog](CHANGELOG.md) says what did. The on-disk format is versioned
([`PROTOCOL.md` section 15](PROTOCOL.md#15-formats-and-an-unimplemented-format)): a client never
uses a state directory of another format.

- **Platforms.** macOS on Apple silicon and Linux on x86_64 and arm64. No Intel Mac build, and it
  does not build on Windows. The defaults are not calibrated on Linux at all
  ([calibration](calibration/README.md)), and the admission reserve is not calibrated anywhere. For
  the watchdog this means that on Linux most labels never measure a normal, so red rounds stop
  almost nothing and only the floor acts, which needs swap. In the Linux runs above it stopped
  nothing; the queue alone kept the checks within memory.
  On Linux a run raises its own `oom_score_adj` to 500, so the kernel's out-of-memory killer takes
  a coreslot command before your desktop; a `--restart=no` run, a label with `no_restart = true`
  and a command named `docker`, `docker-compose` or `podman` keep their score.
- **Not enforcement.** coreslot is cooperative admission control. It caps nothing: a command may use
  more than its need, and work you run outside it is neither queued nor stopped. A hostile process
  of the same user can corrupt the state ([SECURITY.md](SECURITY.md)).
- **Not a daemon, not multi-user.** Nothing runs between commands; one budget per user and host.
  A `coreslot run` inside a container sees the container's own budget.
- **Nothing leaves the machine** unless you opt in to a pool, which runs `ssh` to the machines you
  name ([Several machines](#several-machines)). coreslot opens no network connection itself;
  `status --docker` reads the local Docker socket when asked.

## Contributing

Issues and pull requests are welcome: [CONTRIBUTING.md](CONTRIBUTING.md) says how to build and test,
how to pick a first issue, and what a pull request must say. The normative definition
of the state directory is [`PROTOCOL.md`](PROTOCOL.md), format 8; a client written from it shares
the same budget. Security problems go through [SECURITY.md](SECURITY.md).

If coreslot kept your laptop out of swap, a star helps others find it.

Related: [local-ci-pool](https://github.com/Nezhinskiy/local-ci-pool) runs self-hosted GitHub
Actions runners on your own Macs; `coreslot status --docker` shows which pool each container belongs
to.

MIT licensed ([LICENSE](LICENSE)). [Changelog](CHANGELOG.md) ·
[calibration](calibration/README.md) · [code of conduct](CODE_OF_CONDUCT.md) ·
[third-party licenses](THIRD_PARTY_LICENSES.md)
