## What and why

<!-- The change, and the problem it solves. Link the issue if there is one. -->

## How it was checked

<!-- Commands you ran and what they printed. For a new invariant test, the mutation that turns it red and what the test printed then. -->

## Checklist

The checks `CONTRIBUTING.md` lists under "Test", in the order CI runs them:

- [ ] `cargo fmt --check` is clean
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings` is clean, with and without `--features testhooks`
- [ ] `cargo test --workspace --locked` passes, with and without `--features testhooks`
- [ ] `cargo build --release --locked` passes, and `cargo-deny check bans licenses sources` is clean
- [ ] The conformance suite passes against the hook build (`CORESLOT_BIN=... go test -tags coreslot_testhooks -short ./conformance/`), and so does `python3 -m unittest` in `integrations/claude-code` when the hook changed
- [ ] `go test ./internal/repocheck/` passes, and `THIRD_PARTY_LICENSES.md` matches `python3 -I scripts/licenses.py`
- [ ] On-disk format or `PROTOCOL.md` changes are called out above
- [ ] No new dependency (or a maintainer approved it)
- [ ] User-visible changes have an entry in the unreleased section of `CHANGELOG.md`
- [ ] If a coding assistant wrote part of this, it says which part above, and I read every changed line
