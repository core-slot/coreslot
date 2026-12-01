# Compatibility policy

What a coreslot release promises to keep working, and for how long. The policy applies from
`v0.4.0` on. [`CHANGELOG.md`](../CHANGELOG.md) records every change against this policy: anything removed or
changed incompatibly appears there under **Removed** or **Changed** first, and under
**Deprecated** before that where this policy asks.

## Versions

coreslot is at **`v0`** until `v1.0.0`. A format number's metadata (the names, bodies and layout of
the state directory) is never redefined once a release has shipped it, before `v1.0.0` as after it:
a release that needs different metadata introduces a new format number instead (below). Within a
format a release adds at most an optional key every reader may ignore, or an optional file no
admission reads, as `needs.toml` is. Before `v1.0.0`, a minor release may still change what a
format number means elsewhere: the configuration's defaults, including the watchdog's thresholds,
or its size grammar ([`PROTOCOL.md` section 5](../PROTOCOL.md#5-sizes-and-configuration)). Such a
change is listed in [`CHANGELOG.md`](../CHANGELOG.md) under **Changed**, with what an older client
on the same machine then gets wrong. `v1.0.0` freezes the format then current; from then on a new
format number, or a change of what one means, needs a new major version.

`v1.0.0` is not cut before the whole conformance suite passes at full length on macOS and on
Linux. That pass is necessary for `v1.0.0`, not its trigger. The suite, in
[`conformance/`](../conformance), is:

- deterministic traces that pause real CLI and helper processes at named points inside the
  protocol's steps, stop, continue or kill them there, and check the state directory and what the
  other clients do meanwhile;
- the stop-round and restart traces, which drive the watchdog through the readings test hook;
- the kill storm, which for 60 s kills, stops, resumes and cancels 50 CLI clients, some of them
  nested, while a sampler checks invariants I1, I2 and I3 of
  [`PROTOCOL.md` section 3](../PROTOCOL.md#3-state-machine-and-invariants) on the hold bodies,
  and every client the storm did not kill must exit as its fate says: no run killed a command
  other than its own (the kill side of I7).

At full length means without `-short`:

```sh
go test -tags coreslot_testhooks -race ./conformance/
```

CI runs the suite on every change, on Linux and macOS, but shortened with `-short`. The full-length
pass was last made on 2026-11-06 at `7aeef03` (v0.5.2), on an Apple M4 MacBook Air: macOS arm64
with Go 1.27.3 in 466 s, and Linux arm64 with Go 1.26.10 in 461 s, in a `golang:1.26` container
under Docker Desktop (kernel 7.0.14-linuxkit), which is not a Linux host of its own.

Until `v1.0.0` a minor release (`0.x`) may change the CLI surface within the deprecation window,
and may introduce a new format number. `v1.0.0` freezes the format then current and the CLI surface
listed here; after it, an incompatible change to either needs a new major version.

## On-disk formats

| Release | Formats implemented |
|---|---|
| `v0.4.0` | 2 |
| `v0.10.0` | 3 (format 2 with `order/`; `doctor --reset` upgrades a format-2 directory and keeps its run log) |
| `v0.11.0` | 5 (format 3 with `vmwait/`, the Docker keys of tickets and holds, and `watch-mode`; `doctor --reset` upgrades a format-4 or format-3 directory and keeps its run log) |
| `v0.12.0` | 6 (format 5 with `quiet/` and `nostop/`, the optional `yield.json` and the ticket's optional `typical_s`; `doctor --reset` upgrades a format-5, format-4 or format-3 directory and keeps its run log) |
| `v0.13.0` | 7 (format 6 with one rule for what a live hold reserves, now that a run lowers its own `need_mib` as it follows what it uses, and the run log's optional `mem_window_s`; `doctor --reset` upgrades a format-6, format-5, format-4 or format-3 directory and keeps its run log) |

`coreslot version` prints the formats a binary implements, for example
`coreslot 0.4.0 (protocol formats: 2)`. [`PROTOCOL.md`](../PROTOCOL.md) defines format 7.

`telemetry/`, and the `log/watch.jsonl` an older client may have left or still write, need no new format number:
they are optional files that no reader of the format needs, and no admission reads them
([`PROTOCOL.md` section 4.4](../PROTOCOL.md#44-layout)).

A format number versions the metadata: the names, bodies and layout of the state directory other
than `admit.lock`. A release that changes the metadata bumps the number it writes to `FORMAT`
(`coreslot-protocol <n>`). One change is not a metadata change in this sense: a new optional key in
a body or a run-log line, which a writer may leave out and which every reader of the format ignores
when it does not know it
([`PROTOCOL.md` section 7.2](../PROTOCOL.md#72-rules-for-every-body) and
[section 20](../PROTOCOL.md#20-run-log)). A key a reader must understand, a key removed, renamed
or given another type or meaning, and any other change to names or layout bump the number. `admit.lock`,
an exclusive `flock` held briefly by whoever changes admission state, never changes with a format,
so a format change never creates a second budget
([`PROTOCOL.md` section 15.1](../PROTOCOL.md#151-what-every-format-keeps)).

A client that finds a format it does not implement
([`PROTOCOL.md` section 15.2](../PROTOCOL.md#152-a-format-this-client-does-not-implement)) writes
nothing to the state directory and its run fails open: the command runs outside the budget, with a
notice, or is refused under `--strict`. `coreslot doctor --reset` recreates the directory in the
client's own format once nothing is live, removing the other format's run log, so every label
learns its need again. Mixing releases across a format change is therefore safe
but leaves the older clients unbudgeted; upgrade every client of a machine together.

## CLI

Supported: the commands, flags, environment variables and exit statuses below. Human-readable
output (`status` without `--json`, `doctor`, diagnostics on stderr) is not a contract and may
change in any release; parse `status --json` instead.

| Surface | Supported |
|---|---|
| `run` | `--mem SIZE` (such as `3G` or `768M`), `--label`, `--timeout`, `--on-timeout run\|fail`, `--no-wait`, `--strict`, `--independent`, `--same-group`, `--refusal-code` |
| `status` | `--json`, `--docker`, `--observe DURATION` |
| `cancel` | `<ticket-id>`, `--label LABEL` |
| `start` | `<ticket-id>`, `--label LABEL`, `--no-wait` |
| `trim` | `<hold-id>`, `--label LABEL`, `--to SIZE` |
| `stop` | `<hold-id>` |
| `watch` | `observe`, `enforce` (with `--for DURATION`), `config` |
| `doctor` | `--clear`, `--reset` |
| `stats` | `--label LABEL`, `--json` |
| `report` | `--days N`, `--json` |
| `version` | the output line `coreslot <version> (protocol formats: <list>)` |
| configuration | `<home>/.config/coreslot/config.toml`: `[memory] reserve`, `[watch]` (`mode`, `trim_window_s`, `sample_log` (deprecated) and the thresholds of [`PROTOCOL.md` section 5.3](../PROTOCOL.md#53-configuration-file)), `[platform] windows_warning`, `[telemetry] enabled`, `[docker] enabled`; `needs.toml` beside it: `[needs."<label>"]` with `mem`, `no_restart`, `docker_forward` and `docker_mem` |
| environment | `CORESLOT_STATE_DIR` (read); `CORESLOT_GRANTED_MEM` (MiB), `CORESLOT_HOLD` (fd 3), `CORESLOT_UNBUDGETED`, `CORESLOT_TELEMETRY` (given to the command, read by nested runs); on macOS `DOCKER_HOST` (given to the command of a run with a forwarder) |
| descriptors | the hold at fd 3 |
| exit statuses | the command's own, 130, 75, 64, 126, 127, 70, 3, 1, as [`PROTOCOL.md` section 19](../PROTOCOL.md#19-exit-status) defines them |

`coreslot forward`, which a run starts as its forwarder on macOS, is not a supported command: its
arguments and what it reports to the run may change in any release.

The marker line that a run prints when it gives up after 3 stops
([`PROTOCOL.md` section 24.2](../PROTOCOL.md#242-giving-up)) is a contract too, so that an agent
can tell it from a command's own failure.

### `status --json`

The document carries a `"schema"` number. Within one schema number, fields may be added but are
never removed, renamed or given another meaning; a consumer MUST ignore fields it does not know.
Removing or changing a field raises the number, and that release prints the new one. Labels are
carried exactly, JSON-encoded. Under schema 1, `config_warnings` (an array, always present) and
`docker` (an object, present only with `status --docker`) are keys added after the first release,
as are each hold's `docker_footprint_mib`, `docker_note`, `docker_need_mib`, `docker_growth_mib` and `target_mib` and
each ticket's `docker_need_mib` and `vm_wait`, present only when they have something to say.
[status-json.md](status-json.md) describes every key of the document.

## Deprecation window

While at `v0`:

- A flag, command, configuration key or environment variable is first marked **Deprecated** in
  `CHANGELOG.md` (and, for the CLI, warns on stderr when used), and keeps working for at least one
  further minor release before it is removed. `[watch] sample_log` is deprecated in this way: it
  is a configuration key, not the CLI, so it warns on no stderr.
- The deprecation window does not apply to the on-disk format, because an older client is never
  cut off: a release that changes the metadata bumps the `FORMAT` number (above), is announced in
  `CHANGELOG.md` and `PROTOCOL.md`, and from then on older clients on the same machine run
  unbudgeted. Before `v1.0.0` this may happen in any minor release; from `v1.0.0` it needs a new
  major version.
- `status --json` changes follow the schema rule above.

From `v1.0.0`: deprecated surfaces keep working until the next major version.

## Platforms

macOS and Linux on amd64 and arm64, built with the two Go releases the Go project supports
(`go.mod` names the older one). macOS on Apple silicon is the platform coreslot is developed and
measured on. Linux and Intel Macs are experimental: they run the same rules on their own kernel
readings, and the watchdog's defaults are not calibrated for them. CI runs the tests on Linux
amd64, Linux arm64 and macOS arm64 with both Go releases; macOS amd64 is built for the release
archives but not tested in CI. Windows builds, but runs commands without a budget.
