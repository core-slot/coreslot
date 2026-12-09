# Security policy

## Reporting a vulnerability

Report it privately, by either route:

- through GitHub: on the repository's **Security** tab, choose **Report a vulnerability**
  (GitHub's private vulnerability reporting);
- by e-mail to [mikhail.nezhinsky@gmail.com](mailto:mikhail.nezhinsky@gmail.com).

Please do not open a public issue for it. Include the coreslot version (`coreslot version`), the
operating system and architecture, and the smallest sequence of commands that shows the problem.

You will get a first answer within 7 days, in the advisory thread or by e-mail. A confirmed issue
is fixed in a release, and an advisory is published with it, crediting you unless you ask
otherwise.

Only the latest release is supported while coreslot is at `v0`.

## Threat model

coreslot is **cooperative admission control for one user on one host**. It is not a security
boundary and does not enforce anything.

- **Cooperative.** A process is admitted because it asked. Nothing stops a process that never
  asks, or one that uses more memory than its need: coreslot sets no cgroup limit. Its watchdog
  kills only a command that its own `coreslot run` started and has not reaped, by `SIGKILL` to the
  command's own process group.
- **Same user, trusted.** The state directory belongs to one user, and every process of that user
  can read and write it. Any same-user process can fill a hold with false numbers, keep a hold
  it never releases, stop inside the admission section and block every admission (`coreslot status`
  names it), or corrupt the state, `watch.json` included. coreslot detects many forms of corruption and fails open or refuses, but it
  does not defend against a hostile process of the same user. Such a process already has the
  user's whole account.
- **A sandbox that can write the state directory.** An agent sandbox that is given write access to
  the state directory lets a process inside it act on runs outside it: through the files there it
  can stop a run's command (a stop list in `watch.json`), force-start a waiting run (`start/`) or
  hold back every admission (`quiet/`). Each is write access of the same, trusted user, and coreslot
  adds no control against it: grant a sandbox that access only where its processes may act on all
  of the user's jobs.
- **One host, one user.** Never share the state directory across users or hosts. Locks on network
  filesystems are not host-local, and a second user's processes are not part of the budget.
  coreslot refuses a state directory on a network, FUSE or VM-shared filesystem (NFS, SMB, AFP,
  WebDAV, macFUSE, 9p, vboxsf, Ceph, AFS). Multi-user hosts are not supported.
- **A pool runs what its owner's machines send.** With `[pool]` naming other machines, a run whose
  label's `where` or `--where auto` lets it go is sent over `ssh`, as the user `ssh` logs in as
  there, and `coreslot pool-serve` there runs what the session asks: the command, and the label's
  `prepare` from the sending machine's `needs.toml`. A peer so runs what an opted-in run of the
  owner's own machines sends, which anyone who can log in there with that key could run anyway.
  The peer receives the repository's objects (its whole history at the first send), the working
  tree as a commit, the command's argv, label, `needs` and `prepare`. A snapshot leaves ignored
  files and untracked secret-looking files (`.env*`, `.npmrc`, `.netrc`, `*.pem`, `*.key`, `id_*`,
  `*.p12`) behind and names the latter; it carries everything else, and a secret once committed
  travels with the history. Nothing of the environment travels: `ssh` gets `HOME`, `USER`, `PATH`
  and `SSH_AUTH_SOCK` alone, with agent and port forwarding off, and the command runs in the peer's
  login environment. Opting in is a default, not a control: it lives in the configuration
  directory, which a cloned repository cannot write, and an agent with a shell can run `ssh` itself.

### State directory policy

The full rules are in
[`PROTOCOL.md` section 4](PROTOCOL.md#4-state-directory-and-filesystem-policy); in short:

- The directory is `~/Library/Application Support/coreslot/` on macOS and `~/.local/state/coreslot/`
  elsewhere, where `~` comes from the password database (`getpwuid(getuid())`), never from `$HOME`
  or `XDG_*`. When that lookup reports no entry for the uid, or finds no `/etc/passwd`, coreslot
  asks NSS by running `getent` from a fixed system path, never one found through `$PATH`. This
  matters most to a static build for Linux (the release archives, linked with musl), which reads
  `/etc/passwd` alone; a build against glibc has asked NSS already. `getent` inherits the environment deliberately: a
  variable that changes NSS (an `LD_PRELOAD` of nss_wrapper) changes its answer as it changes
  `getpwuid` in the user's other clients, and whoever sets it is the same, trusted user.
  `CORESLOT_STATE_DIR` (an absolute path) overrides it for tests and moves the configuration with
  it. Never point `CORESLOT_STATE_DIR` below a directory another user can write to:
  coreslot follows the ancestors of the state directory without checking them, so that user could
  replace one of them.
- Every directory coreslot creates is mode `0700`, every file `0600`, created with `O_NOFOLLOW`.
  `pool/`, the pool's repositories, workspaces and temporary files, is the exception: it is outside
  the layout, its entries take the umask's modes and git's, and only the state directory's own
  mode keeps them from other users.
- The state directory itself has no permission bit for group or others: one that has any is a
  state error, and `coreslot doctor` names the `chmod go=` that closes it. This keeps another user
  from reading the run log and the local record and from holding its locks.
- Every existing path of the layout must be of the expected type, owned by the real user id, not a
  symlink, and not group- or world-writable; anything else is a state error. coreslot then fails
  open (runs the command unbudgeted and says so) or, with `--strict`, refuses. `telemetry/` is the
  exception: a recorder that finds it wrong loses the line and no run's outcome changes, while
  `coreslot doctor --reset` checks it as it does `log/`, whatever the switch says. An entry inside
  `queue/`, `holds/` or `cancel/` that fails these checks is ignored and counted, never trusted or
  removed.
- A process whose effective user id differs from its real one (setuid) is unsupported.
- Descriptors on state files are close-on-exec, except the hold descriptor deliberately passed to
  the command, which keeps the reservation alive for as long as any process holds it.
- The run log (`log/runs.jsonl`) never records the environment, nor the command line beyond its
  label. A label is recorded in the run log, in `status`, in the names of tickets and holds and,
  with the local record on, in `telemetry/events.jsonl` and `samples.jsonl` (up to about 1 GiB);
  without `--label` the automatic label copies the command's shape, as README's "Labels are
  automatic" defines it: a program's name and up to two word-like arguments after it, never a
  launcher's option or assignment (`deploy hunter2@proj` for
  `coreslot run --restart=no -- deploy hunter2`). Pass `--label` for a command whose leading
  words may carry a secret.
- Deleting or resetting the directory while anything is live creates a second budget;
  `coreslot doctor --reset` refuses unless nothing is live.

### Out of scope

Denial of service by a same-user process (a hold that is never released, stopping inside the
section), anything that requires write access to the user's state directory or configuration,
and a command that uses more than its need. Reports about them are welcome as ordinary issues when coreslot could detect or report
the situation better.

coreslot opens no network connection itself, and sends nothing anywhere unless a pool is
configured and a run opts in: then it runs `ssh` to the machines `[pool]` names (above). Its
optional local record (`[telemetry]`, off by default) stays in the state directory and holds labels, the names of the
user's largest processes, whether or not coreslot runs them; it reads no Docker socket. coreslot
connects only to unix sockets on this machine. `coreslot status --docker` reads the Docker socket
when the user runs it with that flag: it shows the name, image, Compose project and `local-ci-pool`
label of every running container to
whoever runs it as that user, as any process of the user could read them from the socket itself.
Looking up the user's home
directory (`getpwuid`, or the `getent` fallback) goes through the system's name services (NSS on
Linux, Open Directory on macOS), which may contact a directory service such as LDAP, as any
program that looks up the user does.
