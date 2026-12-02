# Contributing

Thanks for helping. Issues and pull requests are welcome; for anything larger than a fix, open an
issue first so the design can be settled before the code. Security problems go through
[SECURITY.md](SECURITY.md), not a public issue. Everyone follows the
[code of conduct](CODE_OF_CONDUCT.md).

coreslot is MIT licensed ([LICENSE](LICENSE)), and contributions are taken under the same license:
by opening a pull request you agree that your change is licensed under the MIT license, as the rest
of the repository is. No contributor agreement or sign-off line is needed.

## Ground rules

- **The protocol comes first.** [`PROTOCOL.md`](PROTOCOL.md) is normative. A change to on-disk
  behavior changes `PROTOCOL.md` in the same pull request, keeps its contract inventory (section 2)
  complete, and is called out in the description and in [`CHANGELOG.md`](CHANGELOG.md).
- **No new dependencies** beyond those `Cargo.toml` names without the maintainer's agreement. A
  dependency change updates `Cargo.lock`, passes `cargo deny check` ([`deny.toml`](deny.toml)) and
  regenerates [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md).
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

The checks CI runs, in the order it runs them:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --locked --features testhooks -- -D warnings
cargo test --workspace --locked
cargo test --workspace --locked --features testhooks
cargo build --release --locked      # and CI checks that the binary holds no test hook
cargo-deny check bans licenses sources
(cd integrations/claude-code && python3 -m unittest)
```

`cargo-deny` is pinned, with its checksum, in [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

- **Test hooks.** Pause points for deterministic traces, a clock offset, machine readings and the
  other substitutes of `crates/coreslot-core/src/hooks.rs` compile only with the `testhooks`
  feature, read `CORESLOT_TESTHOOK_*` variables, and are inert without it. A release build never
  enables it, and CI fails when a release binary contains the string `CORESLOT_TESTHOOK`: a hook
  must not be reachable from an environment a repository or an agent supplies.
- **Conformance.** [`conformance/`](conformance) drives real processes through the queue traces,
  against temporary state directories whose paths contain a space. It runs a binary built with
  the hooks, named by `CORESLOT_BIN`:

  ```sh
  cargo build --locked --features testhooks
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
it names. The release workflow refuses a tag whose commit is not on `main`, builds each archive with
`cargo build --release --locked` on a runner of its own (macOS arm64, and Linux x86_64 and arm64 as
static musl binaries), writes `checksums.txt`, attests the archives' build provenance in a job of
its own, verifies both, and only then publishes the GitHub release.
