# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html): until `v1.0.0` a minor release may
change anything, and this file says what it changed; `v1.0.0` freezes the on-disk format then
current and the CLI surface.

## Unreleased

## v0.19.0 (2026-12-10)

`status --json` says how much memory a new request would be admitted with now, for a tool that
starts work on the machine.

### Added

- `status --json` reports `mem.admits_mib`, the largest need a new request, a container request
  excepted, would be admitted with now: the room, never below 0, and 0 while a ticket waits, while a
  quiet hold is live, or while a hold is live and the watchdog's level in a sample of the last 6 s is
  `yellow` or above.

## v0.18.2 (2026-12-10)

A fix to staging on the peer pool, found by running 0.18.1 between two machines.

### Fixed

- A run is staged on another machine the first time that machine says it is not prepared for it,
  whether it queues the run or, with no wait for the run known here, is ready for it before a send
  would pay; once per machine per run. In 0.18.1 a machine with room for the run was never staged:
  the run waited about three minutes for a send that allows two for `prepare`, then ran `prepare`
  there itself.

## v0.18.1 (2026-12-09)

Fixes to the peer pool, found by running it between two machines.

### Fixed

- A run whose other machine says `ready` before a send would pay is offered there again the moment
  it would, not at its next waiting line 30 s later: up to a cycle sooner. With no wait known here,
  equal run times and no `prepare` left to run, that is about 61 s after its arrival rather than
  91 s. Runs that arrived within about a second of each other can still swap.
- A label's `prepare` staged on another machine is queued there just ahead of its own run, so it
  runs while the run waits there rather than after it.
- A staged `prepare` that prints, as `npm ci` does, no longer fails at its first line there. In
  0.18.0 such a `prepare` never ran to its stamp, so every run sent to that machine ran `prepare`
  itself after its start.
- A host in `[pool.hosts]` named as this machine is left out, so one `config.toml` can list every
  machine.

## v0.18.0 (2026-12-09)

A pool of machines, with no server. A run that waits on one machine can also wait in the queues of
the other machines of its pool, at its own place, and run on the first that admits it; its output
and exit status come back. Nothing changes until `[pool]` names other machines and a label's
`where`, or `--where auto`, lets a run go. The format stays 8.

### Added

- `[pool]` in `config.toml`, this machine's name and the `ssh` destinations of the others; the
  keys `where`, `needs`, `prepare` and `prepare_key` of `needs.toml`; `run --where local|auto`.
  This machine's name defaults to its host name up to the first dot, lower-cased, every other
  character `-`, a leading `-` dropped.
- A sent run's line `coreslot: sent to <host> …` adds the size when its pack is over 50 MB, since
  untracked files that are not ignored travel with it; it warns and never refuses.
- A sent run's working tree goes as a commit on `HEAD` with the repository's history, the whole
  history at the first send; ignored files, untracked secret-looking files, which it names, and the
  environment stay. On the other machine it runs in a workspace of its own, after the label's
  `prepare` when `prepare_key`'s files changed, which is staged there ahead while the run waits.
- Exit status 69: a run lost with the machine it was sent to once the last byte of its pack was
  out (a lost session, a crash of coreslot there, a failed `prepare`); it is never run twice. Lost
  before, or refused there, it waits here again at its place.
- `status` shows a job another machine sent `from <name>` and a run sent from here as
  `sent: <label> to <host>`; `status --json` has `pool_from` on holds and tickets and a top-level
  `sent`, and ticket and hold bodies the optional key `pool_from`
  ([`PROTOCOL.md` section 25](PROTOCOL.md#25-the-pool)). The local record has a `sent` event.

### Changed

- The `prepare` key is the `git hash-object` id of the label's class and of `prepare_key`'s files.
  A peer that ran a pre-release build of the pool finds no stamp with the new key, so each of its
  workspaces runs `prepare` once more.

## v0.17.1 (2026-12-09)

### Fixed

- A stop round at the memory floor or at red could stop nothing. A job whose run wrote its memory sample while another
  run waited to tick looked sampled after the tick's own time, so the tick did not count it as running. When it was the
  only job to stop, the round stopped no one, and the next round still waited as if a job had been stopped. The tick
  now takes its time after it lists the jobs, so every job it lists counts as running.

## v0.17.0 (2026-12-09)

One reserve percent. By default coreslot may use all of the machine's memory, since measurements run on the
default and a reserve would only lower them; `coreslot memory <N>%` keeps a share free for your own work.
**Upgrading from 0.16:** a level or extra reserve set with `coreslot memory` is no longer read and reads as a
reserve of 0, and `[memory]` in the configuration is no longer read; set a reserve again with
`coreslot memory <N>%`. `status --json` no longer has a `settings` object; the reserve is in `mem`.

### Changed

- `coreslot memory <N>%` sets the share of this machine's memory admission keeps free, 0 % to 100 %, default 0;
  `coreslot memory` prints it and what everything outside coreslot uses. `status --json` carries
  `mem.reserve_pct`, `mem.outside_mib` and `mem.outside_pct`.
- With no coreslot job running, the head now waits until the reserve is free instead of starting at once.
- The watchdog's shortage reads a fixed stop floor of 1 GiB of headroom, never the reserve.

### Removed

- The memory levels, the extra reserve, the 1 GiB admission margin, `coreslot memory config` and `--reserve`, and
  the `settings` object of `status --json`. `[memory]` in `config.toml` is no longer read, and a level or reserve
  set with 0.16 reads as a reserve of 0.

## v0.16.1 (2026-12-09)

### Fixed

- A stop round, at the memory floor or at red, could spare the wrong job and leave the newest one running. When the
  oldest job's own coreslot run had been starved for more than 6 s, the round spared the next-oldest running job in
  its place; with two jobs it stopped nothing. The round now spares only the oldest job whose command has not ended,
  starved or not, so it stops the newest one. A run outside the budget (fail-open or `--on-timeout run`) never counts
  as the oldest, so the oldest budgeted job stays exempt while one runs. `status` names the next victim by the same
  rule, and so does the Go reference client.

## v0.16.0 (2026-12-08)

A memory level. `coreslot memory` sets how much memory admission keeps free on this machine: the default, `max`,
keeps what 0.15 kept, while `medium` and `light` also leave 10 % or 25 % of the machine's memory to everything else.
**Upgrading from 0.15:** a watchdog mode set with `coreslot watch` is no longer read, so set it again after the
upgrade; a `[memory] reserve` in the configuration now adds to the 1 GiB margin instead of replacing it.

### Added

- `coreslot memory max|medium|light`, with `--reserve SIZE`, sets how much memory admission keeps free on this
  machine until `coreslot memory config` returns to the configuration; with no argument it prints the setting.
  `[memory] level` sets the same in the configuration. `status` names a level other than `max` or an extra
  reserve, and `status --json` carries a `settings` object.

### Changed

- Admission keeps a fixed 1 GiB margin free, plus the level's share of the machine's memory (0 %, 10 % or 25 %),
  plus `[memory] reserve`, which is now that extra and defaults to 0. The defaults keep what 1 GiB kept before; a
  configuration that set `reserve = "2G"` now keeps 3 GiB. The watchdog's shortage reads the margin and the
  extra, never the share.
- The state directory's `watch-mode` file is replaced by `settings`, which holds the watchdog mode and the memory
  setting. A mode set with `coreslot watch` before is no longer read and must be set again; `doctor --reset` removes
  the old file.
- The Claude Code plugin is installed from a release tag instead of whatever `main` holds: the marketplace
  entry names the tag, and each release moves it. The plugin's manifest no longer sets `version`, so Claude Code
  takes the tag's commit as the version and an update reaches existing installs when the tag moves.

### Fixed

- `status` no longer counts a run that has just ended as running and learning: its `learning` count, and
  `status --json`'s `watch.learning`, now take only the holds still live and running, as `holds:` does.

## v0.15.1 (2026-12-03)

A speed release. Each change removes a read whose result was not used, or that repeated one made in the same step,
so coreslot does less work for the same answer, except where Changed says otherwise. Measured against 0.15.0 on an
Apple-silicon Mac and on Linux, a wrapper takes 24-40 % less CPU, a waiting head 15-23 % less, and `run -- true` up to
25 % less. A run against a 10 MB run log takes 65-73 % less CPU and 43-66 % less peak memory.

### Changed

- A run reads the run log once, keeping only its own label's records, and its timer's start reads nothing more. A
  restart reads the log again, filtered the same way.
- A run's timer lists the process table once per tick: the container check uses the listing its tree came from. On
  Linux, a listing no longer reads each process's owner and makes no size-hint calls per process.
- A head's attempt reads `queue/`, `order/` and `watch.json` only when it reaches the steps that use them, and the
  configuration is parsed once per change of its bytes.
- The store opens each directory once per loop over its entries, and an open makes no system call it does not need.
- The `admitted` and `enqueue` telemetry lines read only what their keys come from, not a whole `status` snapshot.
  - `enqueue`'s `ticket` is now always this run's own ticket. Before, it was empty when the snapshot failed, or
    another ticket of the same process that sorted first.
  - `admitted` leaves out its memory keys only when `holds/` cannot be read. Before, it left them out, and wrote
    `watch_gate` as `unknown`, when any part of a snapshot failed.
- **As in 0.14:** a head whose `queue/` or `order/` cannot be read when it stops for room or for a quiet job now
  waits, instead of failing.
- **As in 0.14:** a container request with a hold live no longer reads `queue/` or `order/` when it tries to start,
  so one it cannot read no longer stops it.
- **As in 0.14:** a cancel request found when a waiter enters the admission section cancels it, exit 75, even when
  the configuration is invalid or memory cannot be read, instead of failing open.

## v0.15.0 (2026-12-02)

This release is coreslot rewritten in Rust, and it writes format 8. It does not use a format-7
directory: its runs start unbudgeted with a notice (`--strict` refuses) until `coreslot doctor --reset`, which
refuses while a hold or a ticket is live and otherwise recreates the directory as format 8, keeping the run log and
the local record. Do not run 0.14.0 and 0.15.0 on one machine.

### Added

- `status --json` gives each running container of `docker.containers[]` its `pool`: the container's `local-ci-pool`
  label, empty when it has none, cut to 128 bytes.

### Removed

- The Docker forwarder: `coreslot forward`, `~/.coreslot-fw/`, the `DOCKER_HOST` a run set for its command, the needs
  file's `docker_forward`, and the holds' `docker_footprint_mib` and `docker_note`.
- The wait for room in Docker Desktop's VM: the needs file's `docker_mem`, `vmwait/` and its notes, the `docker_need_mib`,
  `docker_growth_mib` and `docker_sampled_ns` of tickets and holds, and `status`'s VM wait.
- Docker's VM on Apple's hypervisor and the search for `podman` sockets: `status --docker` and the local record read
  Docker Desktop's VM on Docker VMM alone.
- The yield: a long head no longer lets short jobs go first. `yield.json`, the ticket's `typical_s`, `status --json`'s
  `yield`, and the local record's `yielding`, `until_ns`, `yield_ended` and `short` pass go with it.
- Options no caller used: `status --observe`, `start --label`, `start --no-wait`, `trim --label`, `watch --for`,
  `run --independent`, `run --same-group` and `run --refusal-code`. A refusal always exits 75.
- Configuration no machine set: the `[watch]` thresholds and waits (`yellow_points`, `red_points`, `red_samples`,
  `gate_pages_s`, `floor`, `spacing_s`, `calm_s`, `post_kill_s`, `trim_window_s`), now fixed at their defaults,
  `[watch] sample_log`, `[docker]` and `[platform] windows_warning`. A file that sets them reads as if it did not.
- Outputs nobody read: `CORESLOT_GRANTED_MEM`, the local record's `containers` line, and `status --json`'s
  `state_dir_exists`, `format_present`, `dead_holds`, `observed_s`, `section.held`, the holder's `entered_ns` and
  `alive`, `watch.excess_points`, the tickets' `stalled`, and the `docker.reason` values `config`, `nested` and
  `remote-host`.
- Older formats and systems: the reset's upgrade of a format-3 to format-6 directory (a reset now keeps the run log
  of any format), `log/watch.jsonl`, and Windows, where coreslot no longer builds.
- The documents on a remote run's budget and on the compatibility policy (README's status paragraph says what may
  change), the Homebrew tap, and the build for Intel Macs.

### Changed

- **Format 8**: format 7 without the Docker budget, the forwarder, the yield and the keys that went with them.
- The state directory must have no permission bit for group or others; a looser one is a state error, and
  `coreslot doctor` names the `chmod` that closes it. The entries below it keep their check.
- A reader of the run log skips and counts a line with a value outside its range.
- `trim.json` and `watch-mode` match their keys exactly, and a rewrite keeps the keys it does not know. A
  `watch-mode` override has no end time: `coreslot watch config` removes it, and `watch.mode_until_ns` is 0.
- `coreslot doctor --reset` keeps `log/` and `telemetry/` whatever the format was, and removes the `vmwait/`,
  `yield.json` and `res/` an older format left.
- `coreslot doctor --reset` exits 0 when it went ahead, rather than with the problems it had just removed.
- Options are written `--name value` or `--name=value`, a boolean bare, and `--` ends them; one-dash long options and
  Go's spellings of booleans and integers are refused. A duration is a number and a unit, `h`, `m`, `s` or `ms`, with
  an optional fraction (`90s`, `1h30m`, `1.5s`). An error in an option or in a TOML file is the parser's own text.
- Several messages, `status` lines and local-record fields read differently: each refusal, wait reason and size is
  printed by one renderer.

## v0.14.0 (2026-12-01)

This release writes format 7, as v0.13.0 does: the two share a state directory, and nothing needs a reset. A v0.13.0
client does not know `trim --to`'s `to_mib` and drops it when it writes a trim of its own.

### Added

- `coreslot trim <hold-id> --to SIZE` sets a running job's reservation to a value rather than to what it uses: once
  trim's window of readings is full, its hold reserves at least SIZE, and more while its use plus trim's margin
  calls for more, never above the need it asked for. A SIZE above that need is exit 64 and writes nothing. The hold
  shows the value as `target_mib`, in its body and in `status --json`; a later plain `coreslot trim` returns it to
  trim's rule, and a restart drops it. The format stays 7: the keys are optional.
- `coreslot stop <hold-id>` stops a running job by the id `status` shows on its hold's line: on the host that runs
  it, it checks that the hold is live and `stoppable`'s conditions hold, reads the process table just before the
  signal to check that the hold's `pid` is a process that started no later than the hold's start plus a second, and
  then sends `SIGTERM` to that `pid`. Its run ends the command and does not restart it. A refusal sends nothing and
  exits 75 with one line saying why, a process table it cannot read included.

### Changed

- The idle wait of 0.13 is off: a head that does not fit the room starts at once when no coreslot job runs, as in
  0.12, because the fall of free memory it waited on also counted the growth of coreslot's own containers in
  Docker's VM, so every queued job waited about half a minute after such jobs ended.
- A writer of `trim.json` now keeps the other holds' entries whole, keys included, so a trim of one job no longer
  drops another job's `to_mib`. An older client's trim still drops it, and that job falls back to trim's rule.

## v0.13.0 (2026-11-30)

This release writes format 7. Upgrade every client of a machine together.

### Upgrading

A client of this release does not use a format-6 directory (v0.12.0), nor a format-5, format-4 or format-3 one: its
runs start unbudgeted with a notice (`--strict` refuses) until `coreslot doctor --reset`. Run the reset when no job is
running or waiting; it refuses while a hold or a ticket is live, and names it. On a format-6, format-5, format-4 or
format-3 directory the reset is an upgrade to format 7 that keeps the run log and the telemetry, so no label learns
its need again. A v0.12.0 client treats a format-7 directory as foreign in the same way, so do not run the two on one
machine.

### Added

- A head that does not fit the room no longer starts the instant no coreslot job runs while memory outside coreslot
  is growing: it waits, with the `waiting` reason `idle_growing`, while the free memory it read fell by more than
  1 GiB within the last minute or the kernel's memory pressure is not normal, for at most 5 minutes, then starts as
  before. On a calm machine nothing changes. Its `admitted` line carries `idle_waited_s`.
- A command whose need was not pinned (learned, or the default) stops reserving its whole need after its peak: once
  it has run for its label's window, its hold reserves the most it used within that window plus a margin, never more
  than its need, and rises again with its use. The window is 1.5 times the longest gap a run of the label needed,
  from its last 20 runs, at least 120 s and at most a day; 600 s until 3 runs have recorded one. Each run's line in
  the run log gains `mem_window_s`, and `coreslot stats` prints each label's window. A pinned need, a run with a
  Docker interest, an oversized need and a restart keep their whole need.

### Changed

- **Format 7.** Every client must apply one rule for what a live hold reserves (below), since a run may now lower
  its `need_mib` without a request, so a client of format 6 steps out of the budget with its existing notice. Run
  `coreslot doctor --reset` once nothing is live: on a format-6 to format-3 directory it is an upgrade that keeps the
  run log and the telemetry.
- What a hold reserves has one definition: its `need_mib` while its run measures it, and at least its `asked_mib`
  once its command has exited or it has not been sampled for 6 s, so a lowered reservation nobody measures no longer
  stands. The room, the head's expected wait, `status`'s `reserved_mib` and each hold's `need_mib` use it
  (`PROTOCOL.md` section 12.1).

## v0.12.0 (2026-11-25)

This release writes format 6. Upgrade every client of a machine together.

### Upgrading

A client of this release does not use a format-5 directory (v0.11.0), nor a format-4 or format-3 one: its runs start
unbudgeted with a notice (`--strict` refuses) until `coreslot doctor --reset`. Run the reset when no job is running
or waiting; it refuses while a hold or a ticket is live, and names it. On a format-5, format-4 or format-3 directory
the reset is an upgrade to format 6 that keeps the run log and the telemetry, so no label learns its need again. A
v0.11.0 client treats a format-6 directory as foreign in the same way, so do not run the two on one machine.

### Added

- A long head lets short jobs go first: a head whose label typically runs 10 min or more, and that could start now,
  lets the jobs behind it that typically run 2 min or less, and would not fit beside it, start first, until a
  deadline of a quarter of its typical run time (10 min for a 40-min head), which it publishes in the new
  `yield.json`. It starts by the deadline, or once the short jobs still running end; a short job that runs past its
  typical time, or 3 s with nobody taking the room, ends the yield at once. A head never yields twice, nor when it is a
  restart, was moved, cannot read the headroom or the kernel's pressure is not normal (so never on Linux). Tickets
  carry their label's `typical_s`. `status` reads "letting short jobs go first until 14:32"; `status --json` gains the
  top-level `head` and `yield`, under the same `schema` 1; telemetry gains the `waiting` reason `yielding` with
  `until_ns`, `yield_ended`, the `short` pass and its `no_pass` reasons.
- Two marks on a job, set with `coreslot quiet <id>` and `coreslot no-stop <id>` on a waiting or running job and
  removed with `--off`. While a job marked quiet runs, no other job is admitted (a forced start still is); the
  window ends when the job ends, however it ends, or with `--off`. A job marked do-not-stop is never a stop round's
  victim. Neither moves a job in the queue. An `--independent` run started inside a quiet job runs inside its
  parent's grant instead of waiting for the window. `status` shows the marks, and `status --json` each hold's and
  ticket's `quiet` and `no_stop`; the protection reason covers the floor too. Telemetry gains the `waiting` reason
  `quiet` and the `pass_through` reason `quiet`.

### Changed

- **Format 6.** The state directory gains `quiet/` and `nostop/`, the marks (`PROTOCOL.md` section 7.18), which
  every client must read at admission and in its own run's ticks, so a client of format 5 steps out of the budget
  with its existing notice. Format 6 also carries the optional `yield.json` (section 7.17) and the ticket's optional
  `typical_s`. Run `coreslot doctor --reset` once nothing is live: on a format-5, format-4 or format-3 directory it
  is an upgrade that keeps the run log and the telemetry.

### Fixed

- `coreslot watch --for` refuses, as a usage error, a duration whose end is past the clock's range, which
  wrote an override with no end while it printed a time. An end on another day prints its date.
- `status` no longer says a stop round written before a switch to observe still stops its jobs once every
  listed job has found a container client, which ignores the stop.
- The telemetry `memory` line's `vm.name` is the VM program's full name; on Apple's hypervisor it was the kernel's
  31-byte `com.apple.Virtualization.Virtua`.
- A command could start on memory a running command had just released and was about to use again:
  the room counted it as free and, until the running command's next report, as still in use. Before
  a command starts beside running ones, coreslot now measures their process trees and the free
  memory at that moment, and waits when the room is not there (`PROTOCOL.md` section 12.1, the
  confirmation). `status` still shows the room from the last reports.
- A gated Docker run kept the VM growth its containers had already taken reserved for up to 8 s after they took
  it, so commands and containers behind it waited for memory that was in use, not about to be. A gated run now samples its
  containers every tick (2 s) until they reach its Docker need, then every third tick as before (`PROTOCOL.md`
  section 23.1).

## v0.11.0 (2026-11-24)

This release writes format 5. Upgrade every client of a machine together.

### Upgrading

A client of this release does not use a format-3 directory (v0.10.0) or a format-4 one: its runs start unbudgeted
with a notice (`--strict` refuses) until `coreslot doctor --reset`. Run the reset when no hold and no ticket is
live; it refuses while one is, and names it. On a format-3 or format-4 directory the reset is an upgrade to format 5
that keeps the run log and the telemetry, so no label learns its need again. A format-2 directory's reset removes
its run log.

### Added

- `coreslot start <ticket-id>` (or `--label L`) starts a waiting job now, ahead of the queue and whatever memory is
  free: its own run admits itself at its next poll with a hold that still reserves its full need, so the room may go
  below zero and other jobs wait. It waits up to 8 s for the run to start, or returns at once with `--no-wait`. A
  started job is a red-round victim by its queue arrival, like any other. `status` marks its hold `started now, out of
  turn`; `status --json` carries each hold's `forced` and the pending `start_requests` (`ticket`, `age_s`,
  `unanswered`), under the same `schema` 1, and the `admitted` telemetry line's `pass` gains `forced`.

- `coreslot watch observe` and `coreslot watch enforce` switch the watchdog's mode on this machine, until
  `coreslot watch config` or, with `--for DURATION`, for a while; the configuration file is never
  written, and a stop round already written still acts. `status` shows an override in its watch line, and `status --json` carries `watch.mode`, `watch.mode_source` and
  `watch.mode_until_ns` whether or not a job runs, under the same `schema` 1. The `enqueue` telemetry's `mode` is
  the mode in force.

- Telemetry records the host's CPU without acting on it: each sample line gains `ncpu`, `load1` and `load5`,
  `cpu_busy_pct` (the busy part of the CPU ticks since the previous sample) and, on Linux with PSI,
  `psi_cpu_some_us_s`. Each key is absent where it was not read, never 0. A run's `ended` line gains `tree_cpu_s`,
  its hold's tree CPU summed over its watch ticks. Admission is unchanged.
- On macOS, a label's Docker need, `docker_mem` in `needs.toml`: each of its runs that gets a forwarder waits until
  that much fits inside Docker Desktop's VM, as well as its own need on the Mac, reading Docker's socket at most
  once every 2 s, plus one immediate retry, while it could otherwise start. Once started, its hold reserves on the
  Mac the growth its containers may still cause the VM, which comes off every run's room. A run that fits on the Mac
  and waits only for the VM has a note in the new `vmwait/` directory, and every other run passes over it. After 8
  failed readings in a row, or for a need that can never fit the VM, the run waits for the Mac alone and says so
  when it starts. `status` shows each hold's `docker_mem` and what it reserves on the Mac for Docker's VM, and each
  waiting run's `docker_mem` and VM wait; `status --json` carries them as `docker_need_mib` and `docker_growth_mib`
  on holds and `docker_need_mib` and `vm_wait` on tickets, under the same `schema` 1. The telemetry `waiting` line's
  `reason` gains `vm_room_short` and `docker_no_reading`. README, "Waiting for Docker's VM", says what the
  reservation does not hold back. The growth reserved is up to twice the unfilled need on Apple's hypervisor, whose
  VM keeps the pages a transient touched, and one and a half times on Docker VMM, which gives them back.

### Changed

- **Format 5.** The state directory gains `watch-mode`, this machine's override of the watchdog's mode
  (`PROTOCOL.md` section 7.15), which every client must read for the mode it ticks in, and `start/`, the start
  requests, whose holds carry the optional key `forced` (sections 7.16 and 13.4), so a client of format 4 steps
  out of the budget with its existing notice. Run `coreslot doctor --reset` once nothing is live: on a format-4 or a
  format-3 directory it is an upgrade that keeps the run log and the telemetry. A format-2 directory is another
  format, whose reset removes its run log.
- **Format 4.** Tickets and holds gain the optional keys `docker_need_mib`, `docker_growth_mib` and
  `docker_sampled_ns`, and the state directory gains `vmwait/` (`PROTOCOL.md` sections 7.14 and 12.6). Every
  client must take the holds' VM growth off its room and pass over a noted ticket, so a client of format 3 steps
  out of the budget with its existing notice. Run `coreslot doctor --reset` once nothing is live: on a format-3
  directory it is an upgrade that keeps the run log and the telemetry. A format-2 directory is now another format,
  whose reset removes its run log.
- Docker VMM is read and budgeted again: Docker Desktop's VM is found on Docker VMM (`com.docker.sailor`) as on
  Apple's hypervisor, for `status --docker`, the telemetry `memory` line's `vm` and a run's Docker need.
- `[docker] enabled = false` also turns off every run's Docker need.

## v0.10.0 (2026-11-21)

### Added

- `coreslot move <ticket-id> --first | --last | --before <id> | --after <id>` (or `--label L`) changes a waiting
  request's place in the queue without ending its run, which `cancel` and a new request could only send to the end.
  The ticket keeps its file and its lock: the new place is an override in `order/`, read by every client that orders
  the queue, removed with the ticket. `status` lists the queue in that order.
- `coreslot trim <hold-id>` (or `--label LABEL`) asks a running job's `coreslot run` to reserve what the job has
  used lately, its largest reading of the last minute plus a margin of a tenth of its need and at least 256 MiB,
  instead of what it asked for; the reservation rises again as the job grows, never above what it asked for. It
  raises the room without changing the queue's order. The request is the new optional file `trim.json` in the
  state directory, which no admission reads (`PROTOCOL.md` sections 7.13 and 12.5); refusals exit 75 as
  `cancel`'s do.
- `[watch] trim_window_s`, from 2 to 3600 seconds and 60 by default: how far back a trimmed job's reservation
  looks. An invalid value is a configuration warning and the default, never an invalid configuration.
- `status` shows each hold's `id`, what a trimmed hold asked for (`(asked …)`) and a `trimmed` mark;
  `status --json` carries a hold's `id`, `asked_mib` and `trimmed`, under the same `schema` 1. A hold body may carry
  the optional keys `asked_mib` and `trimmed`.
- The telemetry `trim` event, written when a run first acts on a request to trim its hold.
- On macOS with Docker Desktop, a run whose label has a Docker interest (a command named `docker`,
  `docker-compose` or `podman`, an earlier run of its label that did container work, or
  `docker_forward = true` in `needs.toml`) gets a forwarder: a `coreslot forward` process that relays its
  command's Docker traffic through a socket in `~/.coreslot-fw/`, which the command's `DOCKER_HOST` names, and
  notes the containers the command creates or touches. The run reads their memory every 6 s, and `status` shows
  each hold's Docker footprint, what its containers grew by since the run first touched them, and its note,
  why a run has no forwarder or stopped counting; `status --json` carries them as `docker_footprint_mib` and
  `docker_note` on each hold, under the same `schema` 1. The format stays 3: the hold body gains these two
  optional keys. `docker_forward = false` turns the forwarder off for a label, and a selected Docker
  context other than `default` or `desktop-linux` gives no forwarder. A run whose forwarder the user turned off
  (`docker_forward = false`, or `[docker] enabled = false`) says nothing about it; only its hold keeps the note.
  A forwarder serves its command's background Docker connections after the command ends; `doctor` lists the
  forwarders still serving and `doctor --reset` removes the entries of `~/.coreslot-fw` that none serves. `net` and `net/http` are now
  linked; coreslot still connects only to unix sockets on this machine. Under an agent sandbox,
  `~/.coreslot-fw` has to be admitted (README, "Under an agent sandbox"); to uninstall, remove it beside the
  state directory.

### Changed

- **Format 3.** The state directory gains `order/` (PROTOCOL.md sections 7.12, 9 and 13.3), which every client must
  read, so a client of format 2 steps out of the budget with its existing notice. Run `coreslot doctor --reset` once
  nothing is live: on a format-2 directory it is an upgrade that keeps the run log and the telemetry, so no label
  learns its need again.
  Format 3 also carries the trim requests of `trim.json` and a hold's optional keys `asked_mib` and `trimmed`
  (sections 7.13 and 12.5).
- A live hold's `need_mib` may now be lower than the need it asked for, after a `coreslot trim`. A consumer that
  took `need_mib` for the need asked (`status --json`, the telemetry `jobs` and `holders`) then sees the current
  reservation where it expected the need asked, which a trimmed hold carries as `asked_mib`; admission arithmetic
  is unaffected, since it computes the room from `need_mib` as the body says it.
- A label's learned need counts the level its runs' memory holds, not their briefest peak. Each run writes the new
  optional run-log key `mem_sustained_kib`, the largest level its tree held for 5 watch ticks in a row (about 10 s),
  and a run's figure is that level, never more than 1 GiB under its peak; a line without the key counts its peak.
  The need of a label with brief peaks falls once its last 20 runs carry the key, by up to 1 GiB, and for a label
  of small runs of 10 to 20 s possibly by more of its need. A label whose measured peaks are all 0 now asks for 1 MiB.
- `coreslot stats` prints `need  <need> sustained (mem = "<peak need>")` when the runs hold less than their peaks,
  and still suggests the peak-only need as the pin; `stats --json`'s `need` is that pin.
- A stopped run whose need was learned comes back with at least its label's peak-only need reserved.

### Fixed

- The watchdog no longer turns yellow or red, or stops a command, because of trees that hold almost no memory. A
  tree under 128 MiB that spent its time in the kernel while the host paged for other reasons could raise the stall
  excess on its own, and a red round then stopped it, freeing nothing, again on every attempt of the same run. The
  excess is now the smaller of the mean over every measured command and the same mean over those of 128 MiB or more,
  so it never rises, and it falls below the large trees' own mean only where the old mean was lower still. A red
  round spares a nearly finished command only when the command it stops in its place holds at least 128 MiB.

## v0.9.1 (2026-11-19)

### Changed

- A job that fits no longer waits behind a head that cannot start. When the head does not fit, one waiter at a
  time may go ahead of it out of turn, for no longer than it has itself watched the head wait, whether or not
  the head's wait is known: a small job no longer waits behind a large one that waits for memory held outside
  coreslot (other programs, Docker Desktop's VM), nor behind one whose expected wait is a little shorter than
  the job. Since runs out of turn never overlap, the head still gets its idle start, and going out of turn at most
  doubles its wait. A run goes out of turn only while the kernel's memory pressure level is normal (macOS); where
  the level is unknown, as on Linux, nobody does. The telemetry `admitted` line says how a run passed the head
  (`pass`), and `no_pass` gains `head_fits`, `pressure_not_normal`, `hold_unreadable` and `out_of_turn_live`.

- The telemetry `no_pass` of a waiter behind the head while no hold is live and the headroom is unread is
  `no_holds`, the head starting at once, rather than `headroom_unknown`.

### Fixed

- `status --json` no longer marks `stoppable` a hold that names pid 0 or 1, which is never a run's; such a hold
  shows `owner_exited`.
- A restart head's `expected_wait_s` no longer reads the whole calm for one poll when a watch sample lands just as
  `status` reads its clock: the snapshot reads the clock once, after the hold bodies and the watch state.

## v0.9.0 (2026-11-18)

### Added

- `coreslot status --docker` shows Docker Desktop's VM (its memory, footprint and a free estimate) and every
  running container's name, image, Compose project and memory, read once from the local Docker socket. It shows
  them to any caller of the user. `status --json` carries them under `docker`, present only with the flag, and a
  top-level `config_warnings`, under the same `schema` 1.
- `[docker] enabled = false` in the configuration reads no Docker socket at all, for `status --docker` and for the
  `containers` telemetry line. A value that is not a boolean switches the features off, and `status` and `doctor`
  print a configuration warning that never changes their exit status.

### Changed

- An automatic label of a command behind a launcher is the shape of the command it runs (README, "Labels are
  automatic"): `timeout 10m npx jest` is `npx jest@proj`, not `timeout@proj`, so it no longer shares one learned
  need with every other command behind the same launcher. History and `needs.toml` keys under a launcher's label
  no longer apply to such commands; move a key to the new label.
- The `vm` of the `memory` telemetry line is Docker Desktop's VM process: the Virtualization VM in the resource
  coalition of `com.docker.backend`, matched by executable path. A VM of another tool no longer counts, and the
  `com.docker.krun`, `sailor` and `virtualization` names are no longer looked for. A setup whose VM is not a
  Virtualization VM, such as Docker's VMM backend, no longer has a `vm`.
- `status --docker` reads only Docker Desktop with its VM on the Apple hypervisor. Docker VMM, OrbStack and
  Colima are not supported in this release: for them it says `not_running` and opens no socket.

### Fixed

- `PROTOCOL.md` section 10.3 says a hold expected to end frees the larger of its `need_mib` and its
  `footprint_mib`, as the CLI has always counted it; the text said `need_mib`.
- `docs/status-json.md` says what `stoppable` and `pid` establish and what they do not, how a reader
  stops a `stoppable` run (match the hold by `name`, send `SIGTERM` to `pid`), and the cases it left
  out; the v0.8.0 entry below now says `expected_wait_s` is on every ticket.

## v0.8.0 (2026-11-12)

### Added

- `coreslot status --json` carries more, under the same `schema` 1: per hold `typical_s`, `left_s`
  (null without a typical run time) and `stoppable`; per ticket `name`; in `mem` `machine_mib`,
  `reserve_mib`, `headroom_mib` and `room_mib`, the room before it is clamped at 0.
- `coreslot status --json` gives every ticket an `expected_wait_s`: on the first live ticket the
  expected wait the passing rule judges other requests by, null on every other ticket and where the
  rule leaves it unknown.
- `docs/status-json.md` describes every key of `status --json`, and a test keeps it complete.

## v0.7.0 (2026-11-11)

### Added

- `coreslot status` marks a running command whose process tree has for 30 minutes or more used next
  to no CPU, shown no new process and held no container client: `no CPU for 2h10m` on its line,
  `no_cpu_s` in `--json`. It only informs. A command that waits without being stuck, a slow download
  say, is marked too, as is work it cannot see: containers whose client has closed, a build daemon, a
  child run as another user. No mark does not say a command is working: a container hung behind a
  live client gets none, nor does a command that keeps starting processes, a wait loop such as
  `until nc -z db 5432; do sleep 1; done` included, since a process that lives between two samples
  leaves no CPU time they see.
- `coreslot doctor` says whether the local record is on. An `enabled` that is not the boolean `true`
  reads as off, and until now nothing said so.

## v0.6.0 (2026-11-09)

### Added

- An optional local record, off by default: `[telemetry] enabled = true` writes to `telemetry/` in the
  state directory why each run waited, how it ended, the machine's memory by part and by process and,
  for container work, each container's memory, read from the local Docker socket. Nothing leaves the
  machine and coreslot opens no network connection. Keys in `docs/telemetry.md`; up to about 1 GiB.
  A run that records sets `CORESLOT_TELEMETRY` for its command, so that a run nested in it records
  without reading the switch again.

### Changed

- A need above what the machine has less the reserve now says it `starts only when no other coreslot
  job runs`, in place of `runs only alone`: a container request may start beside it. With the
  headroom unreadable nothing gates it, and the notice is no longer printed.
- A container request's waiting line no longer gives a queue position or holders while a hold is
  live, as it waits on neither.
- Machine samples move from `log/watch.jsonl` to `telemetry/samples.jsonl`. A file left by an older
  release stays where it is; no reader of the format needs either, but the harness under
  `evidence/air-v04` reads the old file. A run of an older release still alive takes the sample too
  and writes it to the old file or nowhere, so `samples.jsonl` can stay empty while one lives: upgrade
  with none running.

### Deprecated

- `[watch] sample_log`, in favour of `[telemetry] enabled`. It still works and writes the machine
  samples alone, now to `telemetry/samples.jsonl`, rotated at 256 MiB in place of 10 MiB.

## v0.5.2 (2026-11-06)

### Changed

- A command named `docker`, `docker-compose` or `podman` needs no `--restart`, does not honour
  `--restart=yes` and takes 1 MiB when it has no pin and no history. Without a pin (`--mem`, or `mem`
  in `needs.toml`) it passes the queue while another run is live and ignores what other runs
  reserved, but still waits below the reserve and at the yellow level. A stop round never stops it,
  nor a run from the moment coreslot sees such a command in its tree or, on macOS, a connection to a
  socket named `docker.sock`; a stop before that can still land. A Podman library client on macOS is
  not seen. Holds and run-log lines gain an optional `container` key, and `status` and `report` say
  what such work leaves unmeasured.

## v0.5.1 (2026-11-05)

### Changed

- The watchdog's thresholds are back to those before v0.5.0: `[watch] red_samples` defaults to 10
  (red needs about 20 s of danger held) and yellow clears after 15 samples below its threshold.
  v0.5.0's faster values (5 and 5) rested on a simulation alone; they are withdrawn until a
  measurement supports them. The yellow latch still clears after a pause of more than 20 s, and
  `calm_s` stays at 10 s.

## v0.5.0 (2026-11-04)

### Changed

- **Breaking:** `coreslot run` requires `--restart=yes` or `--restart=no` wherever the watchdog
  could stop the command, that is, wherever its command gets a process group of its own. When
  memory runs short coreslot kills the newest commands and runs them again from scratch, which is
  right for tests, builds, linters and type checks (`yes`) and wrong for anything that changes the
  world outside its own output, such as databases, migrations, deploys, pushes, sending messages
  or writing shared files (`no`, never stopped). Without the flag such a run refuses before it
  queues, with a usage error (exit 64) that says which to pick; when unsure, `no`. A run in a
  terminal, with `--same-group`, nested inside another run's reservation or outside the budget is
  never stopped and needs no flag; there `--restart=no` only keeps the Linux `oom_score_adj` the run
  would otherwise raise. `needs.toml`'s `no_restart = true` still works and wins over
  `--restart=yes`. Scripts and wrappers that call `coreslot run` must pass the flag. The stop line
  says that the command was declared restartable.
- The default `[watch] calm_s` is 10 s instead of 30 s: a stopped command comes back, and starts
  are spaced, after 10 s of calm. The value rests on a simulation calibrated on the recorded runs,
  not on a measurement ([the calibration notes](calibration/README.md#what-the-defaults-rest-on));
  the next acceptance run measures it.
- The watchdog acts sooner. The default `[watch] red_samples` is 5 instead of 10, so red needs about
  10 s of danger held instead of about 20 s, and yellow clears after 5 samples below its threshold
  instead of 15. They rest on a simulation calibrated on the recorded runs and, for `red_samples`,
  on a replay of the samples logged by three acceptance runs, which found no false red at 5; not on
  a measurement ([the calibration notes](calibration/README.md#what-the-defaults-rest-on)). The next
  acceptance run measures them.
- The Claude Code hook offers `coreslot run --restart=yes --` and no longer recognises `make -j`,
  Gradle or `xcodebuild`, whose targets can deploy, migrate or upload; its instructions snippet for
  other agents asks them to choose `--restart` per command. The refusal tells the agent to change
  it to `--restart=no` when the tests or their setup or teardown scripts touch a shared database,
  external services or shared files, and says so when the shape came from the user's own shape
  file rather than the defaults. The hook runs no process; its refusal says what to do when an
  older coreslot rejects the flag. The plugin is version 0.2.0 and expects a coreslot newer than
  0.4.1.

### Added

- `coreslot report [--days N] [--json]` summarizes the run log's last N days (7 by default): runs,
  labels and attempts; the attempts that waited 1 s or more (total, median, p90, longest, and how
  many waited over 2 and over 10 minutes); the attempts stopped for memory, the run time lost to
  those stops and the runs that gave up; and the heaviest labels by memory peak. It claims no time
  saved, since what the runs would have done without coreslot is not measured, and points to the
  results measured on one MacBook Air. It reads the existing run log and writes nothing; lines that
  do not decode, lie in the future or hold an impossible value are skipped and counted.
- A red stop round may pass over its newest victim when that command is nearly finished and stop the
  next newest one instead, when that one alone covers what the round must free and has done less CPU
  work. A command is nearly finished when its label has at least 10 counted runs, its CPU time so
  far against the median CPU time of those runs gives a progress strictly between 0 and 1, and the
  remaining time that progress predicts, slowed by its recent share of time lost to memory, is under
  the label's typical run time. The first keep sets a deadline, its time plus that estimate; a later
  round keeps the command again only before the deadline and while the estimate keeps shrinking. The
  run prints `coreslot: kept … (memory red, about N s left, P% done, until HH:MM:SS)`, and a
  later stop of it says that an earlier round kept it. A floor round keeps nothing. Holds carry the
  optional keys `cpu_ns`, `typical_cpu_s` and `stall_ewma`, and `watch.json` the detector's `kept`
  records.

### Fixed

- The watchdog's yellow latch keeps only fresh evidence, as its red bucket does: a reading more than
  20 s after the last one that could be read, or before it, clears it. A set of commands that
  starts after a pause no longer starts at a yellow left over from an earlier one.

## v0.4.1 (2026-11-02)

### Changed

- README: the section on automatic labels now says that commands behind one launcher (`python -m`,
  `sh -c`, `env`, `timeout`) can share the launcher's label, and that repositories with the same
  directory name share theirs; `--label` separates both (a `needs.toml` key on a shared label pins
  one need for all of them). The `sh -c 'a | b'` advice carries a `--label`.
- `coreslot doctor --reset` of a format-2 directory, or of one without `FORMAT`, is a repair and
  keeps the run log, which every label's learned memory need and normal stall share come from;
  only a reset of another format or of an unreadable `FORMAT` removes it, and says that every
  label learns again.

### Fixed

- The watchdog's red bucket keeps only fresh evidence: it is emptied when a reading comes more than
  20 s after the last one that could be read, or before it, instead of when a sleep or a reboot
  was guessed from the clocks. A bucket written long ago no longer survives a long pause without a
  sleep, and a reading that could not be read neither empties it nor clears the 20 s window.
- A need larger than any moment can hold says the bound it exceeds, the machine's memory less the
  reserve, not the machine's memory.
- The stop line shows a share below 1 % to one decimal (`0.3%`), not as `0%`.

## v0.4.0 (2026-11-02)

coreslot is a memory guard for the heavy commands of coding agents; memory is its only resource.
Its on-disk protocol is format 2.

### Upgrading

A state directory of another format is not used: runs start unbudgeted with a notice (`--strict`
refuses) until `coreslot doctor --reset` recreates it as format 2. Every client of a machine runs
the same release. The watchdog's yellow and red points were chosen on recorded runs of two Macs;
no other default is calibrated ([what the records show](calibration/README.md#what-the-defaults-rest-on)).

### Added

- Admission on real free memory: a command starts when the memory the machine can hand out, less
  what running commands are still expected to grow into and a small reserve, covers its need. The
  need is learned from the label's earlier runs, else the smaller of 4 GiB and a quarter of the
  machine's memory.
  When no coreslot command is running, the head of the queue always starts.
- Passing by duration: while the head of the queue waits for room, or a restarted command for
  calm, a command behind it that fits starts first when its label's earlier runs typically end
  before the head is expected to start. A command with no earlier run never passes.
- A watchdog shared by every `coreslot run`. It measures how much of the commands' time is lost to
  memory beyond their normal share while the kernel is paging; it holds new starts when that is
  noticeable, and under real danger kills the newest commands, never the oldest, one round at a
  time. Each killed command is restarted by its own `coreslot run` at its first arrival in the
  queue, after memory has been calm for a while; after the third stop it gives up with the refusal
  code and the line `coreslot: gave up after 3 memory stops`. The `[watch]` configuration table sets
  the mode (`enforce` or `observe`), the thresholds and the waits; `observe` logs what it would stop.
  A label is not judged until one of its runs has measured its normal share, over the ticks where
  the kernel was not paging (a run shorter than one tick, or paged throughout, measures none): until
  then its commands do not count towards the level and no red round stops them; only a floor round
  does, after every command whose label has one. A round frees the memory the
  machine is short, not what other commands have reserved and not yet used. A command a floor round
  stopped is told the whole machine ran out of memory and to free some outside coreslot.
- Labels are automatic: without `--label`, a run is labelled with the command's shape and its
  repository, such as `go test@proj`, and the worktrees of one repository share the label. A
  `needs.toml` table such as `[needs."go test@proj"]` needs TOML quoting.
- `--mem SIZE` on `coreslot run`; `mem` and `no_restart` in a `needs.toml` entry (`no_restart` spares
  a label from every stop round); `[memory] reserve` in the configuration.
- `CORESLOT_HOLD`: a `coreslot run` inside a command's reservation runs inside it without queueing,
  unless `--independent`.
- On Linux a run raises its own `oom_score_adj` to 500, unless its label has `no_restart = true`,
  so the kernel's out-of-memory kill takes a coreslot command before the desktop.
- `calibration/`: the harness that scores the watchdog's thresholds on runs of real machines, its records, and a measurement of the watchdog's own cost.
- A Claude Code plugin, `integrations/claude-code`: a `PreToolUse` hook that refuses a bare heavy
  test or build command once and offers the same command back as `coreslot run -- <command>`. The
  repository is its marketplace: `/plugin marketplace add core-slot/coreslot`, then
  `/plugin install coreslot@coreslot`.

### Changed

- The state directory is format 2. A hold is the reservation: it carries the command's need, its
  latest footprint and its time deltas in its body, and admission computes the room from the hold
  bodies. The queue is ordered by arrival. [`PROTOCOL.md`](PROTOCOL.md) defines it.
- The run log records memory peaks, `user_s`, `sys_s`, `tick_share` and `stops`, and `coreslot stats`
  shows the window the need is learned from. What is normal for a label is learned from the same
  measure the watchdog compares it with: the median `tick_share` of its earlier runs.
- Linux and Intel Macs are experimental.
