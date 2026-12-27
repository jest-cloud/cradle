# Cradle

**A Development Stack Manager for parallel coding agents**

You have five Codex sessions running on one machine. Two are testing checkout with and without store pickup. Two more are comparing the current orders dashboard with a new returns workflow. The fifth is adding low-stock alerts to inventory.

Now you want to see the two checkouts side by side. **Which `localhost` port goes with which branch? And why are five copies of the same database running?**

Git worktrees give each task its own code. Cradle gives each worktree **its own development environment**. An environment runs the app and the services it needs. You can edit code, use your dev server’s hot reload and run checks at a stable local HTTPS address. Compatible environments can share services.

**Any stack.** Cradle runs the services in your project's [Compose file](docs/Compose.md), whatever language, framework or database they use. The file stays yours and keeps working with Docker Compose.

**Status** · [Cradle](apps/cradle-build) runs on macOS 15 or newer with Apple silicon and gives agents [thirteen MCP tools](contract/MCP.md). It accepts 27 of the 39 projects in Docker's public example collection as published, and [says why](docs/Compose.md#check-it-against-real-projects) for the rest.

## Install

1. Download Cradle from [cradlebuild.com](https://cradlebuild.com/download/mac), open the disk image and drag **Cradle** to **Applications**.
2. Open Cradle and choose **Show Cradle** in the menu bar. Under **Projects → Settings**, choose **Set up dmx**, review the free downloads and set up HTTPS.
3. Choose **Add project**, pick a Git folder and review the services. **Save project** prepares addresses for matching worktrees. Open a worktree URL or choose **Start** when you need it.
4. To use an agent, connect Codex or Claude in Settings, install the skills and reopen the client. If the project has no Compose file yet, the agent can draft one.

Cradle checks for a new version when it opens and once a day. It sends no account or project details. To update, choose **Check for Updates…** in the menu bar or in **Settings**. Cradle downloads and verifies any new version, then asks you to choose **Install and Reopen** or **Later**. Installing stops your running environments and keeps their data and links. The header shows the version you’re using.

Data stays in `~/Library/Application Support/Cradle`. To keep it on another drive, use [**Settings → Storage**](docs/Desktop-controls.md#choose-where-data-is-stored). To remove Cradle, put your environments to sleep and choose **Settings → Uninstall**. You can keep or delete the data.

## How do I check the UI?

To register a repository from a connected agent, ask “Add this project to Cradle and start my current worktree. Give me its verified HTTPS link.” **Add project** prepares addresses for matching worktrees. You can ask for registration alone without starting any services.

Ask each Codex session to start its environment, run the checks and share the app URL. Open the link in the reply or open the URL under **Projects → Worktrees**. Both open the same local HTTPS address. See the [example workflow](docs/Example-catalog.md). On macOS 15, use Chrome, Firefox or Edge, because Safari there can't open `.localhost` addresses. Safari on macOS 26 can.

| Codex session | Example app URL | What to check |
| --- | --- | --- |
| Storefront · `main` | `https://shop-main-7h2x.localhost` | Check that shipping adds $8 to an $84 daypack. |
| Storefront · `pickup` | `https://shop-pickup-4k9m.localhost` | Switch to free pickup and confirm the total drops to $84. |
| Orders · `main` | `https://orders-main-8v3p.localhost` | Check the delivery status of order #1047. |
| Orders · `returns` | `https://orders-returns-2t6n.localhost` | Find the same order in the new returns queue. |
| Inventory · `low-stock` | `https://inventory-low-stock-5b1s.localhost` | Filter for low stock and check how many daypacks are left. |

Each tab stays on its own worktree. Ask Codex to adjust the pickup option, then refresh the feature tab while the other sessions keep running. If the environment goes to sleep, open the same link to wake it.

Open [Why Cradle](https://cradlebuild.com/why-cradle) to change the number of worktrees, compare service counts and trace a private dependency.

Try the [interactive browser demo](https://cradlebuild.com) to compare branches and put an environment to sleep. It simulates these five sessions with sample data and estimated memory costs.

## How much extra memory will the next stack use?

Before launch, Cradle shows which services it can reuse, which need private copies and how much memory those copies are likely to add. You decide what can be shared. Two worktrees could use one database server with [a separate database for each](docs/Data-isolation.md).

In **Projects**, select a repository from **All projects** to filter **Worktrees**, **Services** and **Containers** together. **Containers → All** includes configured services while their environments sleep or stop. Choose **Running** to compare live containers by memory or writable disk usage. Shared services count once per manager. Select private services to stop, start, pause, resume or restart them together. Click a name for dependencies and diagnostics. **Manage** opens the owning environment. See [container controls](docs/Desktop-controls.md#manage-containers) for safeguards and what happens after sleep. Choose **Refresh** for a new sample.

These recordings were made with earlier versions of the examples. In the [recorded lab run](results/README.md#does-the-right-dependency-answer), Ledger started six test services. Letters added only its web service. The invoices branch added three more for its web app, API and modified PDF renderer. When invoices went to sleep, the count dropped **from ten to seven**. The other two environments kept working. In the [full Ledger and Letters comparison](results/Catalog-memory.md#full-comparison-on-19-december-2026), sharing used 10 containers versus 15 and reduced peak host memory by 719 MiB. Accounting for different single-environment baselines, the difference was 215 MiB. Other projects may see different savings.

## Try it

In Cradle Build, you can see which test service answers each request and what happens when one environment goes to sleep. You can try it without connecting an agent.

Open Cradle. For a build from source, open **Cradle Build.app** in the local `dist` folder. Choose **Show Cradle** in the menu bar to open **Projects** for [real checkouts](docs/Real-projects.md). **Developer tools** offers separate samples and diagnostics. Opening the tools starts no services.

1. Select **View sample** to explore a read-only checkout. **View recorded run** steps through eight stages of service sharing and cleanup.
2. Choose **Start sandbox** to run three disposable environments. Ledger and Letters should share a PDF process. The Ledger invoices branch should use its own renderer.
3. Select **Sleep** beside invoices. The service count should drop from ten to seven. **Probe** either remaining environment to see the verified HTTPS response and process IDs.
4. **Wake** invoices. The private renderer gets a new process. The shared renderer keeps its old identity. **Stop all** ends the sandbox. From Projects, use **Stop sandbox** in the header.
5. Under **Developer tools**, **Run local test** uses Rust processes. **Test in dmx** asks before starting a temporary VM. Choose **View last run** to revisit the latest result. No test worker stays running after the test.
6. **View study** opens five recorded memory trials. **Repeat study** asks for confirmation and takes about 18 minutes. Each trial holds 1 GiB in a test container. New results last for the current session.

The sandbox uses a private trust root held in memory. The app verifies its own HTTPS probes. Ordinary browsers have no trust entry for these lab addresses. No Keychain change is needed.

## What runs

The native test, live sandbox and recorded study work offline. A new VM test needs the Docker CLI in Homebrew or `/usr/local/bin`, available disk space and an internet connection for uncached downloads. Each run reuses or downloads [dmx 0.5.0](https://github.com/cothis/dmx/releases/tag/v0.5.0), and its Linux guest, verifies both hashes and the CLI’s Apple signature, and uses an isolated Docker socket and configuration. No Mac folders are shared. The lab stops its own VM and removes the temporary files on completion, cancellation or normal close. Avoid force-quitting during VM work.

All routes use real TLS. The Rust fixtures return service identities over HTTP to prove which dependencies answered. The Linux test also exercises Docker network aliases and a named volume. The fixtures stand in for a PDF renderer, a database and a cache. They don’t store data the way real ones do.

The built-in test uses embedded configurations, path changes and Compose models. Separately, **Projects** can enroll selected Git checkouts, use an existing trusted local certificate authority and register the local MCP bridge with each client on request. The manager recovers verified bindings after a restart. Use Settings to install the two client skills, review services or adjust limits. [Retirement](docs/Worktree-cleanup.md) removes an unused environment without changing Git.

## Repository map

| Directory | Purpose |
| --- | --- |
| [apps/cradle-build](apps/cradle-build) | Rust desktop controller, local WebKit view, test client and memory harness |
| [apps/devstack-mcp](apps/devstack-mcp) | Local manager, worktree enrollment, environments, HTTPS routing, resource reporting and agent bridge |
| [crates/core](crates/core) | Dependency placement, private overrides, leases, review holds, sleep and wake |
| [crates/engine](crates/engine) | Native test workers, scoped dmx lifecycle, container and memory operations |
| [crates/gateway](crates/gateway) | Loopback HTTPS, per-host certificates and WebSocket routing |
| [fixtures/service](fixtures/service) | Dependency-free Rust responder for a minimal Linux ARM64 image |
| [examples](examples) | Ledger and Letters projects, provider catalog and client configuration examples |
| [contract](contract/MCP.md) and [skills](skills) | MCP contract, example calls, Codex and Claude skills |
| [docs](docs/Engineering.md) and [results](results/README.md) | Guides, engineering design, recordings and raw measurements |
| [tools](tools) | Building, packaging and tests |

<a id="develop-cradle-in-parallel"></a>

## Develop Cradle in linked worktrees

Keep the primary checkout on `main` as the host. In **Projects → Worktrees**, expand **Cradle builds** under the host repository to manage Cradle itself, including stopped builds. Unbuilt and unapproved worktrees are read only. Start a trusted build once with `tools/worktree start` to allow the host to manage it.

Build the host once with `tools/build-mac.sh`. For a fresh pair of worktrees, run these commands from the primary checkout.

```sh
git worktree add -b feat/desktop ../cradle-desktop main
git worktree add -b feat/engine ../cradle-engine main
for dir in ../cradle-desktop ../cradle-engine; do
  (cd "$dir" && tools/build-mac.sh && tools/worktree start)
done
tools/worktree list
```

Use a separate checkout for each branch and work on one Cradle task at a time. From inside the checkout, run **`tools/worktree rebuild`** after edits to compile, sign and restart just that app and manager. Use `tools/worktree status`, `show`, `stop`, `start` or `restart` to control the installed build. The host accepts the same actions with a checkout path, for example `tools/worktree show ../cradle-engine`. Refresh **Projects** after CLI changes. Choose **All environments** on a build to add a project to that manager or put its environments to sleep before stopping or restarting it.

The first local build compiles dependencies. Later builds reuse Cargo’s incremental development artifacts in that checkout’s `target/debug`. The local script defaults to two Cargo jobs. Set `CARGO_BUILD_JOBS=1` on a busy Mac. Both the app and helper are signed locally and the Linux fixture is still embedded. For a final optimized local build, run `tools/build-mac.sh --release`. Packaging always builds the release profile.

Build, rebuild and packaging commands share a nonblocking lock across the repository’s worktrees. If one is busy, let it finish. For manual Cargo or VM checks, run one command at a time from the checkout root with the same guard.

```sh
tools/serial cargo test --locked -p devstack-mcp compose::syntax
tools/serial python3 tools/test-any-stack.py --only shared
```

Use a focused test during edits. Save the VM example and full checks below for final verification. Commands outside this wrapper cannot participate in the repository lock. The guard also checks for existing Cargo locks in the selected target directory.

Each worktree has its own `target/`, signed bundle ID, manager socket, database and engine storage under `dist/state/`. Development environments use separate loopback ports. The host owns client registrations, skills and trust changes. These are trusted native processes running as your Mac user. Keep the checkout paths short enough for macOS Unix sockets. The native app controls run through the desktop and `tools/worktree`. The devstack MCP tools still manage development environments.

The primary app owns the Cradle menu bar icon. Open it to see each running host and its environment controls. **Refresh Projects** picks up newly started hosts immediately. Linked builds start in the background. Use `tools/worktree show` only when you want to inspect a development build’s own interface. Older builds keep their own menu items until rebuilt and relaunched.

To check isolation, run `python3 tools/test-worktrees.py ../cradle-desktop ../cradle-engine` with both new builds running and their project lists empty. It restarts each development build in turn and leaves both running.

## Build and verify

The tested machine used Apple silicon, Rust 1.100.0 and macOS development tools. The deployment target is macOS 15. A local build is ad hoc signed. The app on [cradlebuild.com](https://cradlebuild.com) is built from this repository, signed with a Developer ID and notarized by Apple. To build that packaged app yourself, run `tools/package-mac.sh`.

```sh
tools/build-mac.sh --release
tools/serial cargo test --workspace --locked --release
tools/serial cargo clippy --workspace --all-targets --locked --release -- -D warnings
"dist/Cradle Build.app/Contents/MacOS/cradle-build" --ui-test
```

Install the matching `aarch64-unknown-linux-musl` standard library for container builds. On the tested Rust version the bundle script can stage it under the Cargo target directory and verify its checksum automatically. Plain Cargo builds work in local-only mode if the Linux target is absent. After running the bundle script, append `-- --include-ignored` to the Cargo test command for the network-dependent dmx test. The build detects the staged standard library. Set `CRADLE_GUEST_SYSROOT` for an alternate location.

Use Python 3.11 or newer with [the validation dependencies](tools/requirements.txt) for `python3 tools/test.py`. Regenerate the MCP JSON examples and schemas with `python3 tools/contracts.py`. Run both from the repository root.

To verify project settings and worktree discovery without a VM, run `tools/serial python3 tools/test-project-environments.py` after building. For the following end-to-end tests, use a Mac with trusted local HTTPS, both dmx archives in `dist/state/cache` (`dmx.tgz` and `dmx-guest-0.5.0.tar.gz`) and the Docker CLI. Each test uses disposable repositories and its own private engine. Run one at a time.

```sh
tools/serial python3 tools/test-project-upgrade.py
tools/serial python3 tools/test-project-upgrade.py --previous /path/to/previous/Cradle.app/Contents/Helpers/devstack-mcp
tools/serial python3 tools/test-existing-provider.py --with-worker
```

The upgrade test accepts `--helper` to test a packaged helper instead of the development build. Use an earlier dmx build with local profiles for the upgrade and rollback check.

See [the measurements and their limits](results/README.md) before comparing engines. The [engineering design](docs/Engineering.md) explains the targets.

## License

Cradle’s original code is licensed under the [Apache License, Version 2.0](LICENSE). Third-party components keep their own licenses. The [third-party notices](THIRD_PARTY_NOTICES.md) cover the software inside the app.
