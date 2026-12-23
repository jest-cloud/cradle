# Contributing to Cradle

Bug reports, fixes and focused features are welcome. Open an issue first for a large change, so we can agree on the approach. Report security problems [privately](SECURITY.md). The website is kept elsewhere, so open an issue here if something on it is wrong.

## Set up

You need a Mac with Apple silicon, macOS 15 or newer, Rust 1.100.0 and the Xcode command line tools. The contract checks need Python 3.11 or newer.

[Build and verify](README.md#build-and-verify) has the build commands. For separate branches, see [development in linked worktrees](README.md#develop-cradle-in-linked-worktrees).

## Check your change

During development, run focused tests for the edited code. For example, `tools/serial cargo test --locked -p devstack-mcp compose::syntax` exercises the Compose parser. Before submitting, run the applicable checks below one at a time.

| You changed | Run |
| --- | --- |
| Rust | `cargo fmt --all --check`, then the clippy and test commands in [Build and verify](README.md#build-and-verify) |
| The Mac interface | `tools/build-mac.sh`, then `"dist/Cradle Build.app/Contents/MacOS/cradle-build" --ui-test` |
| Local build scripts | `python3 tools/test-serial.py`, then build and restart a linked checkout with `tools/worktree rebuild` |
| Packaging | `tools/package-mac.sh`, then `python3 tools/test-installed.py build/release-0.1.1/Cradle.app` |
| Rust dependencies | `python3 tools/notices.py` to refresh the third-party notices |
| The contract, skills or docs | `python3 tools/test.py`. Regenerate the contract with `python3 tools/contracts.py` |

CI runs the build, interface, packaging, Rust and contract checks on every pull request. The check named `required` passes when all of them do. Tests that need a virtual machine, local HTTPS trust or real client apps don't run in CI. If your change touches those parts, say in the pull request what you ran on a Mac.

## Pull requests

- Keep each pull request to one change, and explain why it is needed.
- Add a test that fails without a bug fix.
- Never commit credentials, `.env` files or data from a real project.
- Merging to `main` releases nothing. Maintainers build, sign and publish releases from `main` separately, then [list them here](.github/workflows/publish-release.yml).

By contributing you agree to license your work under the [Apache License 2.0](LICENSE).
