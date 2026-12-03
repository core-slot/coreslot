# Contributing

Thanks for helping. Issues and pull requests are welcome; for anything larger than a fix, open an
issue first so the design can be settled before the code. Security problems go through
[SECURITY.md](SECURITY.md), not a public issue. Everyone follows the
[code of conduct](CODE_OF_CONDUCT.md).

coreslot is MIT licensed ([LICENSE](LICENSE)), and contributions are taken under the same license:
by opening a pull request you agree that your change is licensed under the MIT license, as the rest
of the repository is. No contributor agreement or sign-off line is needed.

## Where to start

- **A question** goes in an issue with the `question` label.
- **A first issue** is one labelled `good first issue`: a small change with a test that shows it.
  Each names the file, the behavior it wants and the command that checks it. If none is open, or you
  want to work on something else, say so in an issue first.
- **A bug report** gives `coreslot version`, the system and the smallest sequence of commands that
  shows it; the issue form asks for each.

## AI-assisted contributions

You may use a coding assistant. Say in the pull request, not in commit messages, which parts a tool
wrote, and confirm that you ran the checks under [Test](#test) and read every changed line. Tests a
tool wrote follow the mutation rule below like any others. A pull request whose author cannot
explain its own code when asked is closed. Write issues and review comments yourself, or check them
before you post; do not paste a model's output unread.

## Ground rules

- **The protocol comes first.** [`PROTOCOL.md`](PROTOCOL.md) is normative. A change to on-disk
  behavior changes `PROTOCOL.md` in the same pull request, keeps its contract inventory (section 2)
  complete, and is called out in the description and in [`CHANGELOG.md`](CHANGELOG.md).
- **No new dependencies** beyond those `Cargo.toml` names without the maintainer's agreement. A
  dependency change updates `Cargo.lock`, passes `cargo deny check` ([`deny.toml`](deny.toml)) and
  regenerates [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) from `cargo metadata` with
  `python3 -I scripts/licenses.py > THIRD_PARTY_LICENSES.md`; CI fails when the two differ.
- **Nothing leaves the machine.** coreslot sends nothing anywhere, opens no network connection
  itself and writes nothing outside the user's state directory. The optional local record is off by
  default. `status --docker` reads the local Docker socket when asked; coreslot connects only to
  unix sockets on this machine, and a change must keep it so. Looking up the user's home directory
  goes through the system's name services, which may contact a directory service such as LDAP
  ([SECURITY.md](SECURITY.md)). The run log and the local record never hold the
  environment, nor the command line beyond a label, which an auto-label takes from the command's shape
  (README, "Labels are automatic").
- **The library crates stay quiet.** `coreslot-core` and `coreslot-sys` never print and never choose
  an exit status, and the engine never decides on its own to run unbudgeted; the `coreslot` crate
  does all of it.
- **One crate holds `unsafe`.** `coreslot-sys` wraps the system calls; every other crate keeps the
  workspace's `unsafe_code = "forbid"`. Each `unsafe` block carries a `SAFETY:` comment.
- **Every invariant-bearing test names the mutation that turns it red.** A mutation is one
  deliberate break of the code the test guards: invert a comparison, drop a check, skip an unlock.
  Make it, run the test, see it fail for that reason and no other, revert it, and paste both
  outputs in the pull request. An assertion nobody has seen fail is not coverage.
- English for all prose, comments and messages.

## Build

The toolchain is the one [`rust-toolchain.toml`](rust-toolchain.toml) names; `rustup` installs it.

```sh
cargo build --release --locked      # target/release/coreslot
```

## Test

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) runs three kinds of job. `rust / <os>`, on
`macos-latest`, `ubuntu-24.04` and `ubuntu-24.04-arm`, runs in this order:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --locked --features testhooks -- -D warnings
cargo test --workspace --locked
cargo test --workspace --locked --features testhooks
cargo build --release --locked      # on Linux also --target <arch>-unknown-linux-musl
cargo-deny check bans licenses sources
cargo-deny check advisories         # a report: it does not fail the job
```

and between the build and `cargo-deny` checks that the release binary holds no test hook and runs
its `version`, `doctor` and `run --restart=yes --mem 64M -- true`. `cargo-deny` is pinned, with its
checksum, in the workflow. `conformance / <os>`, on the same three systems, runs
`go vet -tags coreslot_testhooks ./conformance/...`, the suite against the hook build (below) and
the Claude Code hook's `python3 -m unittest` in `integrations/claude-code`. `repository checks`
runs `go vet -tags coreslot_testhooks ./...`, `go test ./internal/repocheck/` (no local path, no
Markdown name that resolves to nothing) and compares `THIRD_PARTY_LICENSES.md` with
`scripts/licenses.py`'s output. The Go parts need a Go toolchain. On a pull request, a job named
`changes` first skips the Rust and conformance jobs when only documents, records or issue templates
changed; every other event runs all of them.

- **Test hooks.** Pause points for deterministic traces, a clock offset, machine readings and the
  other substitutes of `crates/coreslot-core/src/hooks.rs` compile only with the `testhooks`
  feature, read `CORESLOT_TESTHOOK_*` variables, and are inert without it. A release build never
  enables it, and CI fails when a release binary contains the string `CORESLOT_TESTHOOK`: a hook
  must not be reachable from an environment a repository or an agent supplies.
- **Conformance.** [`conformance/`](conformance) drives real processes through the queue traces,
  against temporary state directories whose paths contain a space. It runs a binary built with
  the hooks, named by `CORESLOT_BIN`:

  ```sh
  cargo build --locked -p coreslot --features testhooks
  CORESLOT_BIN="$PWD/target/debug/coreslot" go test -tags coreslot_testhooks -short ./conformance/
  ```

  Without `-short` it runs at full length.
- **The Claude Code hook.** [`integrations/claude-code`](integrations/claude-code) is a plugin
  whose hook is one Python file (Python 3.9 or newer, standard library only), so that it runs on
  the `python3` macOS ships. It never decides anything about the budget: it only offers a command
  back with `coreslot run` in front of it.

### State directories in tests

Never point a test at your real budget. `CORESLOT_STATE_DIR` (an absolute path) gives a separate
budget and moves the configuration to `$CORESLOT_STATE_DIR/config.toml` with it:

```sh
CORESLOT_STATE_DIR="$(mktemp -d)/state" \
  ./target/release/coreslot run --restart=yes --mem 512M -- sh -c 'echo $CORESLOT_HOLD'
```

## Pull requests

Fill in the template: what changed and why, the commands you ran with what they printed, and the
mutation that reddens each new invariant test. Add an entry in the unreleased section of
[`CHANGELOG.md`](CHANGELOG.md) for anything a user or a client implementer would notice.

## Releases

Releases are cut by the maintainer by pushing a `v*` tag on a commit of `main` whose crate version
it names. The release workflow refuses a tag whose commit is not on `main` or that names another
version, reruns CI on it, builds each archive with
`cargo build --release --locked --target <target>` on a runner of its own (`aarch64-apple-darwin`
on `macos-latest`, `x86_64-unknown-linux-musl` on `ubuntu-24.04`, `aarch64-unknown-linux-musl` on
`ubuntu-24.04-arm`), checks that the binary prints `coreslot <version> (protocol formats: 8)`,
writes `checksums.txt`, attests the archives' build provenance in a job of
its own, verifies both, and only then publishes the GitHub release. A manual run of the workflow
is a dry run: it does all of that but publish.

The Claude Code plugin is served from the tag that `.claude-plugin/marketplace.json` names in its
entry's `ref`, not from `main`. Once the release is published, move that `ref` to the new tag in a
pull request of its own; not before, because until the tag exists the entry names nothing to
fetch and the plugin cannot be installed. Claude Code takes the plugin's version from the commit
the `ref` resolves to, so moving the `ref` is the whole step: do not set `version` in the plugin's
`plugin.json` or in the entry, because a fixed `version` keeps every existing install on the copy
it has.

The quick install in [`README.md`](README.md) names the version in its URL, and the formula in
`core-slot/homebrew-tap` names the archives and their checksums: both move to the new release once
it is published.
