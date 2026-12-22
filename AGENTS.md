# Developing Cradle

This repository is **public**: `jest-cloud/cradle` holds the Mac app, engine, agent tools, examples and docs. The website, signing and release process live in a separate private repository. Never commit credentials, customer or client names, machine paths, or data from a real project. Changes here must build and pass tests without the private repository.

The primary checkout on `main` hosts Cradle. Use the linked checkout assigned to your session for feature work. Check `git status -sb` and `tools/worktree list` to identify the branch and running builds.

- Inside a running linked checkout, use `tools/worktree rebuild` to compile and relaunch that checkout after changes. Use `tools/worktree show` to bring its window forward.
- Keep build outputs, manager state and test data local to the checkout. Leave the host and sibling worktrees running when testing a single feature.
- For native UI changes, run `"dist/Cradle Build.app/Contents/MacOS/cradle-build" --ui-test` after building. For Rust changes, run `cargo test --workspace --locked --release`. For packaging, run `tools/package-mac.sh`, then `tools/test-installed.py` on the result.

See [parallel development](README.md#develop-cradle-in-parallel) for initial setup and the two-worktree isolation test. The devstack MCP server controls web development environments. Use the host dashboard or `tools/worktree` for Cradle itself.
