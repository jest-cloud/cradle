# Developing Cradle

This repository is **public**: `jest-cloud/cradle` holds the Mac app, engine, agent tools, examples and docs. The website, signing and release process live in a separate private repository. Never commit credentials, customer or client names, machine paths, or data from a real project. Changes here must build and pass tests without the private repository.

The primary checkout on `main` hosts Cradle. Use the linked checkout assigned to your session for feature work. Check `git status -sb` and `tools/worktree list` to identify the branch and running builds.

- Work on one Cradle development task at a time. Finish the current Cargo, packaging or VM job before starting the next. Use `tools/serial` for direct Cargo and VM commands. If a job is busy, check the running job instead of queuing copies.
- Inside a running linked checkout, use `tools/worktree rebuild` to compile and relaunch that checkout after changes. Use `tools/worktree show` to bring its window forward.
- Keep build outputs, manager state and test data local to the checkout. Leave the host and sibling worktrees running when testing a single feature.
- For native UI changes, run `"dist/Cradle Build.app/Contents/MacOS/cradle-build" --ui-test` after building. For Rust edits, run focused development tests such as `tools/serial cargo test --locked -p devstack-mcp compose::syntax`. Reserve `tools/serial cargo test --workspace --locked --release` and applicable end-to-end checks for final verification. For packaging, run `tools/package-mac.sh`, then `python3 tools/test-installed.py` on the result.

See [development in linked worktrees](README.md#develop-cradle-in-linked-worktrees) for initial setup and the two-worktree isolation test. The devstack MCP server controls web development environments. Use the host dashboard or `tools/worktree` for Cradle itself.
