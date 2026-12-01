# `status --json`

The document `coreslot status --json` prints. Its `"schema"` rule, what a consumer must ignore and
what raises the number are in [compatibility.md](compatibility.md#status---json). Every key is
listed below, one table per object. Times named `_ns` are Unix nanoseconds by the wall clock; `_s`
is seconds; `_mib` is MiB. Integers may be large: a reader tolerates any non-negative value (a
signed `room_mib` excepted, see `mem`), and a nonzero `_ns` value exceeds 2^53, so a reader that
parses numbers as doubles loses their last digits. Labels are carried exactly as stored, JSON-encoded, so
escape one before printing it to a terminal.

## Top level

| key | type | meaning |
|---|---|---|
| `schema` | int | the document's schema number, 1 |
| `state_dir` | string | the state directory read |
| `state_dir_exists` | bool | false on a machine where nothing has run yet: everything else is then empty |
| `format` | int | the state directory's `FORMAT`; 0 when it is absent, unreadable or malformed |
| `format_present` | bool | `FORMAT` was read, well-formed or malformed |
| `format_understood` | bool | this client implements `format`; an absent `FORMAT` counts as understood |
| `format_error` | string | set when `FORMAT` is malformed or unreadable, otherwise empty |
| `gen` | int | the queue's generation counter |
| `reconciled_ns` | int | when the state was last reconciled |
| `config_error` | string | set when the configuration or the machine's memory could not be read, otherwise empty |
| `config_warnings` | array of string | what the configuration's lenient keys made of a value they could not use, such as `[docker] enabled` that is not a boolean; `[]` when none |
| `degraded` | object or null | the degraded-mode record; null when none is recorded |
| `section` | object | the admission section |
| `mem` | object or null | the memory budget; null when the configuration or the machine's free memory cannot be read |
| `watch` | object | the watchdog |
| `holds` | array | the live holds, in name order |
| `tickets` | array | the queue, in queue order |
| `dead_holds` | array of string | names of holds whose lock is free, awaiting reconciliation |
| `cancel_requests` | array of string | pending cancel requests (ticket ids) |
| `start_requests` | array | pending start requests (`coreslot start`) |
| `head` | string or null | the id of the ticket a waiter's re-election would pick now: the first live ticket in queue order without a VM wait, so not always `position` 1; null with none. Each waiter decides on its own, so one that has just found the first ticket STALLED may act on another for up to one election |
| `yield` | object or null | the head's yield to short jobs while it is valid (PROTOCOL.md section 10.3); null otherwise |
| `ignored` | object | per directory (`queue`, `holds`, `cancel`, `start`, `order`), the number of entries that do not match the grammar or whose body is malformed |
| `observed_s` | number | how long `--observe` watched the queue; 0 without it |
| `docker` | object | Docker Desktop's VM and its running containers; present only with `status --docker`, absent otherwise |

## `docker`

Present only with `status --docker`, which reads Docker's socket once per call; with
`[docker] enabled = false` it reads nothing and says `off`. Every key is always present. In every
`state` but `ok`, `vm` carries nulls and `identified` false, `free_est_mib` is null and `containers`
is `[]`.

| key | type | meaning |
|---|---|---|
| `state` | string | `ok`, `off`, `not_running`, `other_engine` or `no_reading` |
| `reason` | string | for `off`, why: `platform`, `config`, `nested`, `state-dir` or `remote-host`; for `no_reading`, the failed read's code: `no_socket` (Docker's VM runs, and the socket `DOCKER_HOST` names, or each of the usual places under the home, is no socket), `connect`, `deadline`, `http` or `parse`; otherwise empty |
| `vm` | object | Docker's VM |
| `free_est_mib` | int or null | an estimate of what the VM has left: its memory less the containers' usage |
| `containers` | array | every running container, in the engine's order |

`not_running` means no Docker Desktop VM was found, on the Apple hypervisor or on Docker VMM; nothing was connected to. OrbStack and Colima are not read: with them it
says `not_running` while the engine runs. `other_engine` is an engine that is not Docker Desktop, which has no VM size to show.
`no_reading` is all or nothing: one failed call leaves no figures.

## `docker.vm`

| key | type | meaning |
|---|---|---|
| `mem_mib` | int or null | the VM's memory as the engine reports it |
| `identified` | bool | exactly one Docker VM process was found, so `footprint_mib` is its footprint: a process running `com.apple.Virtualization.VirtualMachine` (Apple's hypervisor) or `com.docker.sailor` (Docker VMM) in the resource coalition of `com.docker.backend` |
| `footprint_mib` | int or null | the VM process's physical footprint: on Apple's hypervisor the most the guest has touched, which does not fall while the VM runs; on Docker VMM what the guest holds now, file cache included; null unless `identified` |

## `docker.containers[]`

An engine's strings are carried like labels: JSON-encoded, so escape one before printing it to a
terminal. `name`, `image` and `project` are cut to 128 bytes on a character boundary. A
container whose id is not 64 hexadecimal characters makes the reading `no_reading`, with `parse`.

| key | type | meaning |
|---|---|---|
| `id` | string | the container's full id: 64 hexadecimal characters |
| `name` | string | its name, without the leading slash |
| `image` | string | the image it runs |
| `project` | string | its Compose project; empty when it has none |
| `usage_mib` | int | its memory usage as `docker stats` shows it: inactive file pages are left out |
| `limit_mib` | int | its memory limit |

## `degraded`

| key | type | meaning |
|---|---|---|
| `reason` | string | why the runs fail open |
| `first_ns` | int | when degraded mode was first recorded |
| `count` | int | how many times it was recorded |
| `malformed` | bool | the record's body could not be read; degraded mode is still recorded |

## `section`

| key | type | meaning |
|---|---|---|
| `held` | bool | some client is inside the admission section now |
| `holder` | object or null | null while the section is free |

## `section.holder`

From the section's informational body. `pid` and `entered_ns` are 0 when the body is unreadable.

| key | type | meaning |
|---|---|---|
| `pid` | int | the process inside the section |
| `entered_ns` | int | when it entered |
| `held_for_s` | number | how long it has been inside |
| `alive` | bool or null | whether that process is alive (signal 0); null when `pid` is 0. A holder that is not alive is a stale record |

## `mem`

The memory budget. `free_mib` and `room_mib` are the room a new job may take: the headroom (the
memory the kernel can hand out now without paging,
[`PROTOCOL.md` section 5.1](../PROTOCOL.md#51-the-machines-memory)), less `reserve_mib` (what
admission keeps free), less what each live hold reserves and its run has not used yet
(`need_mib − footprint_mib`, never below 0), less the growth of Docker Desktop's VM that each
live hold of a run gated on Docker reserves on the host (its body's `docker_growth_mib`).
`reserved_mib` is a different number, the sum of what the live holds reserve. `room_mib` is unclamped: it is negative when the reserve and the holds take more
than the headroom, with no hold live too when the headroom is below the reserve. `free_mib` is the
same room clamped at 0. A reader of
telemetry's `waiting` line sees that line clamp its own `room_mib` at 0.

| key | type | meaning |
|---|---|---|
| `reserved_mib` | int | the sum of what the live holds reserve, each hold's `need_mib` below |
| `free_mib` | int | the room, never below 0 |
| `machine_mib` | int | the machine's memory |
| `reserve_mib` | int | what admission keeps free |
| `headroom_mib` | int | the headroom admission read |
| `room_mib` | int | `headroom_mib` less `reserve_mib` less the holds' unused needs and their reserved VM growth; may be below 0 |

## `watch`

The watchdog, from the newest shared sample.

| key | type | meaning |
|---|---|---|
| `level` | string | the memory level of the newest sample: `green`, `yellow`, `red`, `floor` or `unknown` ([`PROTOCOL.md` section 23.4](../PROTOCOL.md#234-levels)); empty without a sample taken in the last 6 s |
| `excess_points` | number | the machine's excess `E`, in percentage points, at the newest sample ([`PROTOCOL.md` section 23.3](../PROTOCOL.md#233-the-stall-measure)) |
| `protecting` | bool | whether the watchdog is protecting the machine now |
| `reason` | string | why it is not, empty when it is |
| `next_victim` | string | the hold the next stop round lists first; empty when none |
| `learning` | int | running jobs whose label has no normal share yet |
| `mode` | string | the watchdog's mode on this machine, `enforce` or `observe`, whether or not a job runs |
| `mode_source` | string | where the mode comes from: `config` (`[watch] mode`) or `override` (`coreslot watch`, this machine only) |
| `mode_until_ns` | int | when an override ends, by the wall clock; 0 for an override until switched back, or none |

## `holds[]`

| key | type | meaning |
|---|---|---|
| `name` | string | the hold's file name in `holds/` |
| `id` | string | its first three fields: what `coreslot trim` takes |
| `label` | string | the holder's label |
| `pid` | int | the owner's pid as the hold names it: the `coreslot run` process that published it |
| `start_ns` | int | when the hold was admitted |
| `held_for_s` | number | how long it has been held |
| `arrival_ns` | int | when its run first arrived in the queue |
| `need_mib` | int | what the hold reserves: the `need_mib` its run last wrote while the run measures it, and at least `asked_mib` once it does not (its command exited, or no sample for 6 s); 0 for a run outside the budget |
| `asked_mib` | int | the need the hold was admitted with; equal to `need_mib` unless the hold follows what its run uses or was trimmed, with or without a target (`target_mib`) |
| `trimmed` | bool | its run acted on a `coreslot trim` request: `need_mib` follows what the command uses, up to `asked_mib` |
| `target_mib` | int | present while its run applies a target set with `coreslot trim --to`: `need_mib` is at least this, and rises above it with what the command uses, up to `asked_mib` |
| `forced` | bool | its run started at once on a `coreslot start` request, whatever the room: `need_mib` is still its full need, so `mem.room_mib` may be below 0 |
| `quiet` | bool | marked with `coreslot quiet`: while it runs no other job is admitted, and every waiting ticket waits for it to end |
| `no_stop` | bool | marked with `coreslot no-stop`: no stop round lists it |
| `footprint_mib` | int | what its run last measured |
| `stops` | int | how many times it was stopped |
| `owner_exited` | bool | the owner exited while a descendant that inherited the hold's descriptor keeps the reservation; false also when the process table could not be read; true for a `pid` of 0 or 1, never a run's |
| `container` | bool | present and true for container work, whose containers' memory is not measured unless `docker_footprint_mib` is present |
| `no_cpu_s` | int | present once its tree has used next to no CPU for 30 minutes: for how long, in s |
| `typical_s` | int | the label's typical run time; 0 when unknown |
| `left_s` | int or null | what remains of `typical_s`, never below 0; null when `typical_s` is 0 |
| `stoppable` | bool | where a reader may offer to stop the run |
| `docker_footprint_mib` | int | present, 0 included, while its run counts its own containers through a forwarder (macOS), from the forwarder's first connection: what they have grown by since the run first touched each |
| `docker_note` | string | present when its run says why its Docker work has no forwarder or is not counted, such as `no-forwarder: address`, `ungated: blind` or `ungated: no-reading` ([`PROTOCOL.md` section 7.4](../PROTOCOL.md#74-hold)) |
| `docker_need_mib` | int | present while its run is gated on Docker Desktop's VM (macOS): its Docker need, the label's `docker_mem` |
| `docker_growth_mib` | int | present while it is gated and reserves some: the growth of Docker Desktop's VM it reserves on the Mac, up to twice what its containers have yet to reach of its Docker need on Apple's hypervisor, one and a half times on Docker VMM |

`left_s` of 0 on a hold that is still live means it has outlived its typical run time.

A live hold whose body cannot be parsed, or names another pid or start than its file name, is shown
from its name: `pid` and `start_ns` from the name, `need_mib` the cold start need
([`PROTOCOL.md` section 5.1](../PROTOCOL.md#51-the-machines-memory); 1 while `config_error` is set),
and what its body would supply at its zero value: `label` empty, `arrival_ns`, `footprint_mib` and
`typical_s` 0, so `left_s` null and `stoppable` false. It is not counted in `ignored`.

`stoppable` is a convenience, not a control: it prevents nothing. It is true where the hold's body
marks it a victim (its run is restartable, its command has a process group of its own and is not
container work), its command has not exited, and `status` read the process table and found a
process `pid`, never 0 or 1, that started no later than `start_ns`, with a second's slack. It does not show that
this process is a `coreslot run`, that it holds the hold's lock, or that it is still the same
process when a signal goes out. A `pid` means something only on the host that printed it, so a `status --json` read
over `ssh` ([remote.md](remote.md)) names processes on that host. When `status` cannot be sure,
`stoppable` is false: an unreadable process table makes every `stoppable` false.

A reader that stops a run whose hold is `stoppable` reads `status --json` again just before and
matches the hold by `name`, then sends `SIGTERM` to `pid` and nothing else: `coreslot run` relays it
to its command's own process group, which a `stoppable` run always has. A `SIGKILL` ends
`coreslot run` alone; its command keeps running and keeps the reservation (`owner_exited` then
shows it). A run stopped this way is not restarted, though `stoppable` asks for a restartable run:
only the watchdog's own stops restart it. `coreslot stop <hold-id>` is such a reader on the host
that runs the hold: it makes these checks itself, reading the process table just before the
signal, and refuses (exit 75) when it cannot read it.

## `yield`

A long head that fits lets short jobs it would displace go first, until a deadline it publishes.

| key | type | meaning |
|---|---|---|
| `head` | string | the head's ticket id, equal to the top-level `head` |
| `until_ns` | int | the deadline, by the wall clock: no short job starts that is expected to end after it, and the head starts by then or as soon as the room allows after it |
| `last_pass_ns` | int | when a short job last started past it; 0 before any |

## `start_requests[]`

| key | type | meaning |
|---|---|---|
| `ticket` | string | the ticket id the request names |
| `age_s` | number | since the request was written; 0 when its body is malformed, which its run ignores |
| `unanswered` | bool | the request is older than 10 s and its ticket still waits: its run is stopped or STALLED, or an older coreslot started it, and it will not act on it |

## `tickets[]`

| key | type | meaning |
|---|---|---|
| `name` | string | the ticket's file name in `queue/`, the value telemetry's `enqueue.ticket` carries |
| `id` | string | the ticket's first three name fields: what `cancel` names |
| `label` | string | the requester's label |
| `pid` | int | the requester's pid |
| `need_mib` | int | the memory it asks for |
| `created_ns` | int | when it was published |
| `waited_s` | number | how long it has waited |
| `position` | int | 1 is the head; 0 for a dead ticket |
| `state` | string | `waiting`, `stalled` or `dead` |
| `stalled` | bool or null | null unless `--observe` ran |
| `expected_wait_s` | int or null | the first live ticket's expected wait, see below |
| `docker_need_mib` | int | present for a ticket gated on Docker Desktop's VM: its Docker need |
| `vm_wait` | bool | present and true while the gated ticket fits on the Mac and waits for room in Docker Desktop's VM, or for a reading of it: every other run passes over it |
| `quiet` | bool | marked with `coreslot quiet`; the window opens once it is admitted |
| `no_stop` | bool | marked with `coreslot no-stop`; it acts once it is admitted |

`expected_wait_s` is the head's expected wait `W` of the passing rule, the rule by which a waiter
with a typical run time may start ahead of the head when it is expected to end within `W`
([`PROTOCOL.md` section 10.3](../PROTOCOL.md#103-waiting-and-election)). The same rule also lets
one waiter at a time go out of turn while the head does not fit, whatever `W` is: that bound is the
waiter's own watched time of the head, not an estimate, and never shows here. It is given on the first
live ticket in queue order only; every later ticket and every dead ticket has null. It is null as
well when the rule leaves the wait unknown: the headroom is unread while a hold is live, the live
holds with a typical run time cannot cover the need, or the ticket is a restart whose watch state
cannot be read. It is null for every ticket while `config_error` is set, even with no hold live. A
`mem` of null with `config_error` empty only means the headroom is unread: the first live ticket's
wait is then 0 when no hold is live and null when one is. Otherwise it is 0 when the ticket fits
now, when the holds that would cover it have outlived their typical run time, and when no hold is
live, where the idle rule starts the head whatever the numbers say
([`PROTOCOL.md` section 12.1](../PROTOCOL.md#121-steps)). While a hold is live, a restart's number
is at least the calm it still needs, so the first two cases give it that calm rather than 0.

A number, or a 0, is not a start time. A hold may overrun its usual time; a memory gate may hold the
head; a container request is judged against real free memory rather than `room_mib`; and under
`--observe` the number stays on the first live ticket even when `status` shows it stalled.
