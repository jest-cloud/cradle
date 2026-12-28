# Engineering design · local stack manager

[MCP contract](../contract/MCP.md) / [Example catalog](../examples/machine.toml)

This document defines the release target. The [runnable Compose examples](Example-catalog.md) include the application sources and Dockerfiles for Ledger and Letters.

## Components and ownership

```text
Codex Desktop ── stdio ── Rust MCP bridge ─┐
Claude Code   ── stdio ── Rust MCP bridge ─┼─ owner-only Unix socket
Cradle desktop ── user actions ────────────┘          │
                                             Rust user daemon
                                     ┌────────────────┼─────────────────┐
                             policy + planner     supervisor       local gateway
                             Git + Compose        SQLite WAL       HTTPS + WSS
                                                      │
                                       selected Docker Engine socket
                                        ├─ machine providers
                                        ├─ project providers
                                        └─ per-environment networks
```

- Launch one daemon per macOS account on demand. Hold a single-writer lock. Tokio drives events, timers and bounded workers. Keep a separate UI process so closing the dashboard cannot strand a check.
- Isolate engine operations behind a Rust trait for capabilities, inventory, stats, build, start, health, stop and network attachment. Use Bollard or a compatible client for the Docker API. Invoke the official Compose CLI with explicit argument vectors for model resolution and approved builds where useful. No shell interpolation. Cache the context endpoint and engine identity, then recheck both before execution.
- Store mutable state under the user's Application Support directory. Use SQLite transactions for ownership, jobs, plan digests and timestamps. Store Cradle's own infrastructure secrets in Keychain, with opaque references in the catalog. Projects own database contents, seeding and application credentials. Use per-user local sockets with restrictive permissions and distinct app and bridge roles. Redact before logging.
- Treat this as a local development boundary for trusted source. A user or agent with independent [Docker daemon access](https://docs.docker.com/engine/security/) can bypass these restrictions. Do not expose that socket to project containers. No claim of hostile-code isolation.

## Identity and durable state

| Record | Unique identity and invariant |
|---|---|
| Repository | Local UUID bound to a verified Git common directory. Remote URL and display name are descriptive only. |
| Checkout | UUID bound to its Git directory, working tree and checkout identity. Verify membership with [Git worktree porcelain output](https://git-scm.com/docs/git-worktree) including detached HEAD. A reused directory or branch name cannot inherit credentials. |
| Environment | A configured project has one environment per matching Git worktree. An environment carries its own service bindings and persistent local address. Discovery does not start services. |
| Provider | Scope owner, catalog identity, immutable image or build digest and compatibility digest. At most one live instance per key. Different approved versions can coexist. |
| Binding | Unique environment, qualified service and generation. Records provider ID, network alias, state namespace and readiness. A live or pending binding protects its provider. |
| Lease / hold | Opaque ID, owner, environment, kind, creation and expiry. Managed job holds reference a durable job. A manual pin has no implicit expiry. |
| Job / action | Durable job ID, generation, input digest, phase, terminal result and redacted diagnostic. Replay keys are unique per paired principal and action. |

The desktop controls client access and HTTPS trust. When **Agents can manage projects** is enabled, a connected agent can use [Add project](../contract/MCP.md#add-project) through `stack_add` with project scope, register a single worktree with the default scope, configure a project or shared service through `stack_configure` and remove a project through `stack_remove`. The latter two operations require current revisions. Use a separate authenticated channel for desktop operations. Verify local peer identity and the bundled app signature where available. Do not trust an operation because its caller claims a desktop role.

Reconcile verified resources by engine ID, daemon owner ID, exact container or volume ID, generation and labels. An unknown label, missing record or foreign resource goes to a desktop review list. Do not adopt it by name. On missing or moved worktrees preserve state, block automatic rebuild and offer relinking. Never delete the checkout.

## Configuration and planning

Use [Ledger](../examples/ledger/cradle.toml) and [Letters](../examples/letters/cradle.toml) with [their shared catalog](../examples/machine.toml). Version 1 is strict TOML. Unknown policy keys block execution. IDs are lowercase letters, digits and hyphens. Qualified IDs in MCP use `project.service`. Invalid or ambiguous names produce a remapping request. The desktop stores the approved source baseline and trusted project bindings outside the repo. Treat the catalog as per-machine, per-operating-system-user state. A repository may request a catalog ID, but it cannot grant itself access or redefine that provider.

| Input | Meaning |
|---|---|
| `compose`, `entrypoints` | Ordered repo-relative Compose files and services whose dependency closure starts. Worktree-private by default. |
| `scope`, `provider`, `state` | A machine service references a catalog definition. Project services use the approved baseline. A plain worktree service uses the current checkout. Unknown state never qualifies for automatic sharing. |
| `private_on` | Repo-relative globs that select a declared private build. Include adds, edits, deletes, renames and relevant untracked files. Treat unresolved inputs as a blocker for inheritance. |
| `route`, `port`, `ready`, `private_ready` | Stable browser label, internal port and explicit readiness probes. Use Compose health checks when defined. A TCP-only check is allowed only when deliberately accepted. |
| `checks` | Approved executable and fixed argv, target private service and maximum duration. Changes invalidate approval. Execution remains trusted project code. |
| `estimate_mib` | Initial incremental estimate for one provider. Use approved measurements plus headroom as data accumulates. |

### Plan compilation

1. Canonicalize the selected path, reject escapes and match the paired client's local desktop grant. Read files only inside approved roots. Use a non-executing parser to inventory prospective policy before trust. Reject remote includes, host networking, privileged mode, Docker sockets, unapproved external volumes, devices and broad host mounts.
2. For a trusted project resolve [Compose configuration](https://docs.docker.com/reference/cli/docker/compose/config/) in a sanitized environment. Start with local builds and images, health checks, explicit dependencies, env bindings, scoped named volumes, approved repo mounts and bridge networks. Reject unsupported semantics with service, field and remedy. Never load the shell's environment variables into a plan. Values from `.env`, `env_file` and `secrets` stay out of it. The plan holds their names.
3. Expand the approved entrypoint closure and any linked checkout bindings. Support explicit desktop mappings such as `frontend.api → billing.api`. Decide each edge once. Detect cycles and ambiguous aliases. Give linked projects distinct internal names and consumer-local aliases. Never link by branch-name coincidence.
4. Compare the checkout against its approved baseline commit, including dirty and untracked inputs. Match private rules and explicit overrides. Compare build inputs, environment fingerprints, platform, immutable image, command, mounted inputs, credentials scope, state mode, health policy and downstream provider identities. Hash private settings using a local keyed digest. A mutable tag alone is insufficient. Do not mount a live worktree into a shared provider.
5. Propagate private placement up to callers that require a different fixed endpoint or tenant credentials. Repeat to a fixed point. For unsupported private builds or unsafe state, block with the dependency chain. Never borrow another worktree's service or quietly revert an override.
6. Estimate cost and reserve capacity only at start. Return an opaque plan ID bound to the principal, checkout identities, policy revision, source and resolved graph. Expire after five minutes. A plan may be computed with blockers. It cannot start until revalidated with no blockers.
7. Lock affected provider keys in consistent order. Recheck approval, engine, capacity, source and generation. If the desired outcome changed, reject the plan. Concurrent equivalent starts may reuse a newly ready provider if cost only decreases and the effective graph is unchanged. Reserve pending references before creating resources. Commit or roll back only this attempt's additions.

Resolve unscoped legacy dependencies during onboarding. Declared edges are authoritative. A file watcher marks potential changes and requests a new plan. It never switches shared callers mid-request. Require another explicit start or desktop apply for routing or placement changes. Do not replace a generation under another active holder without an approved handoff.

## Routing and data isolation

Give each environment a unique internal bridge network. For linked projects use consumer-specific networks where two identical aliases would collide. Attach only required providers via [network-scoped aliases](https://docs.docker.com/reference/cli/docker/network/connect/). Never attach shared and private providers under one alias. No common network containing every app. A provider attached to several networks must be trusted, must not rely on ambiguous environment-local outbound names and cannot route to arbitrary consumers. Use separate provider networks for fixed downstream dependencies.

## Automatic HTTPS

**Implemented for [real projects](Real-projects.md).** All environments share one HTTPS listener on the Mac's loopback interface. Port 443 is implicit in addresses such as `https://ledger-main-7h2x.localhost`. TLS SNI and the matching HTTP authority select the checkout. Test coverage includes origin rejection and independent wake. The environments use a single alternate port per manager when port 443 is occupied. Trust removal and repair on a clean Mac remain open.

The Rust gateway is the single browser entry point. Cradle always serves environments over HTTPS. There is no per-project switch. Private service traffic remains on its existing protocol. Use the upstream's TLS validation when configured. Remove fixed container names and host publications in the generated plan. Reach private backends through engine-assigned loopback ports or an internal forwarding adapter. Never expose a raw backend URL as the app URL.

1. **Allocate a stable origin.** Use a lowercase, single-label alias under `.localhost`. Use the project name for the main worktree and include the normalized branch for linked worktrees. Resolve collisions before assigning a name. Preserve previously assigned addresses. Bind on loopback only. Try 443 without elevation, then 18443, then a free high port automatically. Persist the selected listener and reuse it across wake, restart and certificate rotation. If another app takes it after restart, rebind safely and refresh links and dependent settings. Never displace an existing listener. Check resolution stays on loopback in supported clients. If resolution fails, run automatic diagnostics and offer desktop repair. Never put different worktrees on one bare localhost name with only ports to distinguish them. Enforce host-only cookies.
2. **Establish trust with consent.** On the first routed setup, create a per-user local certificate authority. Explain the trust change, record its fingerprint and obtain any required [macOS trust approval](https://support.apple.com/guide/keychain-access/change-the-trust-settings-of-a-certificate-kyca11871/mac) in the desktop. Limit trust to the current user and TLS server validation where supported. Keep the signing key in Keychain with access restricted to Cradle's signing component. Never copy it to a checkout, image, container, client config, log or MCP response. Do not silently modify browser stores. Respect refusal and managed-device restrictions.
3. **Issue on demand.** The signer accepts only daemon-owned, registered loopback app hosts. Issue a short-lived server certificate with an exact DNS [subject alternative name](https://www.rfc-editor.org/rfc/rfc9525.html) for each route. Never sign arbitrary names from Git, request headers or an agent. Use the same certificate handling for sleeping routes. Rotate 30-day leaf certificates with seven days remaining, checking at startup, daily and on wake. Validate the new chain before atomically switching without dropping open connections. Keep a still-valid leaf on transient failure. Proactively handle root expiry through a guided trust rotation if the OS requires approval.
4. **Proxy securely.** Reject unknown SNI, mismatched Host or authority and unregistered ports. Validate origins for WebSockets. Strip spoofed forwarding headers and supply the canonical host, port and HTTPS scheme. Pass the public origin to the app through reviewed environment bindings for callbacks, redirects, secure cookies and `wss://` hot reload. Reject projects that cannot honor their HTTPS origin with a specific diagnostic. No unsecured HTTPS listener or automatic certificate exception.
5. **Verify before sharing.** Check local resolution, chain, hostname, validity and the expected route through the actual gateway with platform trust enabled. Recheck at launch, wake, rotation, trust changes and handoff. A certificate file alone does not prove readiness. Hide links on failure. Surface one desktop **Repair project** action and a typed MCP error. Never restart unrelated containers or issue an insecure URL. Renewing a leaf or running a readiness probe must not wake sleeping services or reset their idle timers.
6. **Undo cleanly.** Provide a desktop action to remove local HTTPS trust and an uninstall flow. Remove only Cradle-owned trust entries, certificates and keys verified by identity and fingerprint. Revoke environment readiness when trust is removed. Leave other user certificates untouched.

### Wake on access

Wake only on a valid local environment request. Coalesce simultaneous opens into a single wake. Return a bounded loading response for browsers and a retryable 503 for unavailable APIs. Never replay a mutating request. A healthy reload uses the same URL. If a source or policy change requires review, display a blocked page instead of running new code on a GET. Other direct connections require the environment already awake.

Only a deliberate page load wakes a sleeping environment or resets its idle clock. The origin checks (421 and 403) run first.

| Request to a sleeping environment | Response |
|---|---|
| Typed address, link, reload by hand, or a GET or HEAD without `Sec-Fetch-Mode` (curl, older browsers) | Wakes it. 503 with a page that follows the start and opens the app once it is ready. |
| A page reloading itself, by script or a Refresh header | Never wakes it. Shows the starting page during a start. Otherwise a 503 page gives the reason for a refused wake or a **Wake it** link, and stops asking. |
| The start page’s own request for its log, with `X-Cradle-Boot` and `Sec-Fetch-Site: same-origin` | Never wakes it or counts as use. Returns the state and the log. |
| WebSocket upgrade, fetch, asset, frame, prefetch, POST and other mutations | Plain 503. Never wakes it. |

Blocking sockets alone is not enough. Some development servers' clients retry a socket every second while the tab is visible. Others retry a few times, then call `location.reload()`, which arrives as a page navigation. Chromium and WebKit both send that reload as `Sec-Fetch-Site: same-origin` with the page's own address as the Referer and no `Sec-Fetch-User`. An app with a Referrer-Policy that hides the path removes this signal, so its self reload still wakes the environment. Firefox has not been measured.

While an environment is awake, an open or reconnecting WebSocket leaves the idle clock unchanged. Live reload clients send a small message on a timer even in an untouched tab, so a message of a size that the page has already sent doesn’t count either. A message of a new size counts as activity. Streaming HTTP responses keep their request count until they close. HTTP polling still resets the idle clock.

| Mode | Release rule |
|---|---|
| Stateless | Stable image or approved build, no worktree writes, tenant-specific callbacks or unscoped queues. Shared PDF files must be request-local and cleaned by the service. |
| Private | Persistent named volume per environment and service. A restart uses the same volume. Shared provider credentials never flow to its private replacement. |
| Separate data in one server | The project’s Compose file declares `x-cradle: {share: project}` with a `setup` command that uses `CRADLE_NAME`. Cradle runs it once for each worktree and server, and records which data it ran against. It runs `remove` only after a proven interruption. The project owns the access rules. See [Share services](Data-isolation.md). |
| Separate names in one server | The project puts `CRADLE_NAME` in front of its keys, queues or topics. The review says that Cradle can’t check this. |
| Same data | A shared service with neither. The review warns that every worktree reads and writes the same data, and agents are told not to reset it. |

Cradle has no code for any particular database, queue or framework. A service that keeps data is private unless its project says how to share it. Never drop databases or volumes automatically.

## Lifecycle and recovery

**Implemented lifecycle.** Changing an approval requires the selected environment to be idle and unbound. The manager verifies linked dependencies, serializes enrollment with retirement and invalidates the previous route and plans. Another project can stay live. [Retirement](Worktree-cleanup.md) closes admission, verifies the binding before stopping private services, detaches the route and archives the job and replay receipt in the encrypted journal. Restart resumes unfinished cleanup. Ordinary sleep keeps the enrollment and its HTTPS address.

**Manager implementation.** A private SQLite WAL stores one authenticated encrypted record per environment. This includes the approved project identity and route, desired operation, jobs, request receipts, review and lease deadlines, manual pin, snapshot digests, container and network IDs, published ports and provider ownership. The local encryption key is beside the owner-only database. The key protects the journal separately from a copied database file. It does not isolate records from other processes running as this user. Plans expire at manager restart. The manager commits pending operations before spawning jobs and records bindings before announcing readiness. On restart it verifies the private engine, exact inventory and forwarding ownership, rebuilds provider references, and reinstalls listeners. Unmatched resources pause recovery for review. Interrupted starts are rolled back, including any partially created resources, whether or not the engine is still running. Docker can finish creating a container after Cradle stops waiting for it, so no record names the result. Before each start, on every boot, after a failed start and during recovery, the manager removes containers that carry its provisioning label, never ran and appear in no record. Volumes stay. See [the test and recovery instructions](Real-projects.md#manual-controls).

**[Recovery from a stopped VM](../apps/devstack-mcp/src/runtime/restart.rs).** Each new binding records the disk inode, creation time, length, configuration and guest image version along with service, volume and network metadata in the encrypted journal. A shared provider records the edges belonging to each consumer. When the saved process, PID file and socket are all gone, the manager checks the checkout approvals and disk evidence before boot. All bindings, retained services and unfinished starts must name the same engine. An unfinished start is rolled back on that disk before any container runs. A reused PID or missing proof prevents this path.

The manager compares the engine ID and entire stopped inventory against the union of active and retained bindings. It starts verified containers by ID in dependency order, restores tenant access, checks the live bindings and commits the new VM process ID across the affected records in one transaction. It prunes expired holds using their original deadlines. If the VM disappears while the manager is running, the manager re-enters the same executable once transitions are idle and uses the same recovery path. An engine that was killed leaves its sockets behind. Every three seconds the manager removes them if nothing holds the engine's lock and neither socket accepts a connection. The next start then boots a new engine. A mismatch pauses recovery for inspection.

**[Storage location](../apps/devstack-mcp/src/storage.rs).** Code always uses `<state>/engine`. After a move that path is a link to the chosen folder, and `renamex_np` swaps the link and the old folder in one step, so a crash leaves one complete engine in place. A copy that isn't finished carries a marker, and the next manager removes it. Copying gives the disk a new inode and creation time, so the copy has a `moved.json` that names both the new file and the original. Saved proofs then still match this copy and no other file. A VM whose drive was unplugged keeps running without its disk. The manager recognizes it by the lock it no longer holds, checks that the process runs the dmx in this manager's cache and ends it. Recovery starts once the drive is back.

**[Project location](../apps/devstack-mcp/src/project_place.rs).** Environment IDs, hostnames, database names, volumes and `~/.cradle/projects/<repository-id>/` derive from a checkout's identity. That identity is a digest of its paths, device number and inode when it was first approved. It is only a name after that. macOS can give an external drive another device number each time it connects, so `<state>/places` records each approved repository by path, volume UUID and inode, with the identities it already has. Every lookup matches all three. A different checkout at the same path has another inode or volume, so it gets a new identity, and an identity recorded for one place is never given to another. A volume without a UUID falls back to the device number.

At startup and every 15 seconds the manager records approvals that have no record yet, which also covers those from earlier versions. It keeps a digest of the last reflog line of each checkout. A copy of the repository contains that line and a new clone does not.

A confirmed move compares the new folder with that record. It requires the same volume and inode, or the recorded reflog line, for every approved worktree. An approval from an earlier version whose drive was renumbered before the update has no record. The manager then looks for the device number that reproduces the saved identity from the current path and inode, and still asks for confirmation. The original folder must be gone and every affected environment idle. Saving the new record is the commit point. The manager then updates the paths in approvals, service links, worktree records and the journal, and the next start finishes an interrupted move. The project's original name and shared service keys stay with it. A repository that later uses the old path gets its own.

The environment moves through `stopped → starting → ready → idle → stopping → sleeping`. Opening the app URL or requesting a start moves a sleeping environment through `waking → ready`. Failed health or launch enters `failed`. A policy or resource refusal enters `blocked` for a new environment. Preserve a previously healthy generation when an attempted replacement fails.

| Event | Required behavior |
|---|---|
| Start | Retain pending provider bindings first. Start dependencies in order and wait for [declared health](https://docs.docker.com/compose/how-tos/startup-order/). Probe the end-to-end HTTPS route before returning a usable URL. Cap readiness at 120 seconds after builds. |
| Lease acquired | Each successful start request gets its own lease, even on a reused stack. Only its owner may renew or release it. Replaying a request never adds a holder. |
| Meaningful activity | A foreground request, job start or completion, explicit open, lease creation or renewal updates the activity clock. Health checks, status polling, log tails and an idle client connection do not. Track in-flight streams. A quiet upgraded connection or a reconnecting socket alone does not prove work. |
| Last protection expires | Stop only if there is no lease, job, review hold, pin or active request and the last meaningful activity is at least 15 minutes old. The timers overlap. For instance a 30-minute review hold can end in immediate sleep after 30 quiet minutes. A manual Sleep may skip the quiet period only. |
| Managed test | Keep a separate job hold, track the process, enforce a timeout and confirm exit before releasing. Client loss does not interrupt a test. For unmanaged external workers require an explicit hold or disable auto-sleep. |
| Sleep | Gate new requests during drain. Stop private services in reverse dependency order with a graceful timeout. Verify actual exit, detach shared aliases, release bindings and preserve volumes. A timeout with uncertain writes becomes a visible failure, never an automatic forced deletion. |
| Last consumer | When the last live and pending binding leaves a provider, start its five-minute grace timer. Recheck under lock immediately before stopping. A new consumer cancels the timer. Keep downstream dependencies bound while any upstream provider is alive. |
| Crash or restart | Persist desired state before each operation. On restart compare engine resources with the journal. Rebuild references from bindings, reconcile checks, expire abandoned leases and rearm timers. If a job cannot be identified, hold for review. Reconcile before reclaiming resources after Mac sleep. |
| Shutdown | An unavailable daemon cannot be assumed to be cleaning up. Surface degraded status on reconnect. Never issue a machine-wide engine stop or prune. |

Protect restart races with a monotonically increasing generation and compare-and-swap on state transitions. Two starts for the same provider share one pending operation. If a wake arrives after a stop becomes irreversible, queue exactly one restart. Preserve the original job history when retrying.

### Capacity and memory return

**Implemented in the desktop.** The desktop bridge requests a snapshot on refresh. It uses only the private dmx socket. It matches running containers to ready checkouts by network and service name. A second inventory must confirm the same container IDs. Missing, ambiguous or changed placements and invalid counters suppress the total. Container working sets use memory usage less inactive file cache. A separate sample measures the macOS physical footprint of the dmx daemon hosting the VM. The desktop never adds these values together.

**Admission.** Settings allows 1–16 active environments, a managed VM ceiling from 4,096 MiB to three quarters of the Mac's memory (at least 16,384 MiB) and a workload budget from 256 MiB through the ceiling minus 2,048 MiB. The default is four environments and 5,120 MiB, with 2,048 MiB reserved in the 7,168 MiB VM. A lower budget applies to new starts. Engine resizing takes the same lock as admission and requires a stopped VM with no pending reservations. For a running VM the desktop asks first. The manager then [validates the size, stops every environment, saves it and wakes the same ones](../apps/devstack-mcp/src/manager/shutdown.rs) with their holds. The next boot applies the saved ceiling to the existing disk. Reconnection leaves the original VM configuration intact. Reusing a running stack needs no new reservation.

- The [reservation book](../apps/devstack-mcp/src/admission.rs) counts each active, starting or retained placement once. Engine samples are matched by exact container ID. Unmatched containers add their measured use to the total. A missing sample blocks new starts.
- A running service counts what it uses. A new placement costs the last sampled working set of the compatible build, or its configured estimate until there is one. Readings during a start only raise the peak. Services rarely peak together, so leave room for the largest recent peak once for the whole engine. Keep [hourly peaks and last samples](../apps/devstack-mcp/src/admission/peaks.rs) for the current hour and the previous 23 hours. Samples can miss short spikes.
- A start that may build a local image also reserves 512 MiB until binding. A cached Docker result alone does not waive the allowance.
- Planning projects the private capacity that idle work could release. It makes no reservations. If an actual start or browser wake looks short of memory or meets the environment limit, the manager first expires eligible providers, then [sleeps idle environments](../apps/devstack-mcp/src/manager/reclamation.rs) oldest first. It checks activity and holds again as it drains each route, then remeasures. Short memory is an estimate, so the start goes ahead with a note. Critical macOS pressure blocks a new start even when the engine has spare capacity.

**Shared Compose provider grace.** [Grace records](../apps/devstack-mcp/src/runtime/grace.rs) keep exact provider and VM identities, dependencies and deadlines in the encrypted journal. Private services stop when the environment sleeps. The manager disconnects the checkout network and holds shared services for five minutes after the last consumer leaves. A pending consumer prevents expiry. A durable new binding cancels the countdown. A downstream service stays protected while a retained caller needs it. Expiry verifies ownership and network membership under the runtime and admission locks. Explicit manager shutdown drains unused providers.

Admit when both conditions hold after reservations and any safe reclamation.

- The active-environment cap allows the new environment.
- The Mac is not reporting critical memory pressure.

Projected use above the workload budget adds a note to the plan and the environment. It never hides **Start** or refuses one. Include unmanaged workloads in the engine total. Never stop them.

On pressure, stop already eligible oldest environments and providers whose grace period elapsed. Do not shorten live leases, job holds, pins or review holds. Return a capacity error only for a condition above. Show observed Docker memory and host pressure separately. [Docker stats](https://docs.docker.com/reference/cli/docker/container/stats/) excludes some cache on Linux, so its totals cannot prove memory returned to macOS.

**Runtime qualification test.** Run from the desktop test harness on a quiet Apple silicon Mac. Start one steady service and a small shared provider. Warm for a minute and record a 30-second median host physical footprint across the chosen engine and VM processes, counting each process once. In a second environment touch and hold 1 GiB of anonymous memory. Record the loaded median after stabilization. Sleep just that second environment, keep probing the first, and sample host footprint for two minutes alongside pressure, swap and Docker stats. Repeat five times on the same versions and machine. Reject noisy runs with less than 750 MiB of measured growth or large unrelated pressure changes.

In the [desktop study](../apps/cradle-build/src/qualification.rs), each trial uses its own private volume. After the 120-second window, start a fresh container on that volume and verify the original marker, shared provider and steady environment. Count the wake probe only after those checks succeed. The [summary](../apps/cradle-build/src/study.rs) requires normal pressure and the same maximum 512 MiB swap range as the paired comparison. Older samples without wake checks remain preliminary.

Collect five valid runs. The proposed release gate requires a median recovery of at least 80% of the measured increase within 120 seconds. Every probe on the first environment must succeed and data must survive a wake. A failed gate triggers runtime evaluation before release. An engine capable only of reclaiming memory when every container stops fails this product requirement. The [19 December qualification](../results/README.md#five-wakes-on-19-december-2026) passed the five-trial gate. The [catalog comparison](../results/Catalog-memory.md#full-comparison-on-19-december-2026) measures the effect of sharing separately.

## Acceptance fixtures

These fixtures define what a release must show. The [scripts in tools](../tools) exercise them on a Mac.

| ID | Exercise | Observable pass condition |
|---|---|---|
| E01 | Launch both example projects plus the private PDF branch | 10 service containers, one shared renderer and one private renderer. Both Ledger worktrees use one database server and one cache. Response markers verify routing. |
| E02 | Race ten starts against one provider, replay one start, cancel a consumer | One provider, one lease per distinct accepted call, no double counting or orphan pending references. |
| E03 | Change a build or approved check between plan and start | The old plan fails. No new code executes. The desktop shows the changed input. |
| E04 | Shift a shared API's dependency to private | The caller is promoted to private or a clear chain blocks the plan. No shared client starts calling the private target. |
| E05 | Hold only a check for longer than the idle interval using an authorized long-test fixture | Check completes. Idle clock restarts after it finishes. Status polling never pins it. |
| E06 | Start, review, release, wait 30 quiet minutes and open the old URL twice | The environment sleeps, then wakes once. Both clients get the correct content. No repeated POST. |
| E07 | Crash after recording a pending binding, then restart | Journal reconciliation restores the reference or rolls back only this attempt. External resources remain untouched. |
| E08 | Try a different worktree, another lease, shared logs, raw shell parameters and symlink escapes | Access or validation failures. No sensitive values or unapproved execution. |
| E09 | Run `tools/test-any-stack.py --only shared` with two worktrees of one project. | Each worktree writes to its own database in one server and keeps its data through sleep. A lost setup record stops the next start and deletes nothing. |
| E10 | Simulate 512 MiB headroom and an 896 MiB request | Start with a note about memory and preserve active environments. |
| E11 | Pair Ledger web with a second checkout's API | The explicit binding wins only inside the linked environment. An unrelated checkout with the same branch name is unaffected. |
| E12 | Disconnect an agent and later uninstall its connection | Its abandoned lease expires. Its client entry and unchanged managed skill files can be removed without touching other entries. |
| E13 | Start two development environments on a fresh Mac with 443 already busy | One guided trust setup. Two trusted HTTPS origins with isolated cookies and secure hot reload. No port prompt, host edits or project certificates. |
| E14 | Advance the [renewal timer](../apps/devstack-mcp/src/manager/renewal.rs), sleep the app, restart the gateway and reopen the original link | Renewal preserves the URL and existing connections. Only the user request wakes the stack. Browser and agent receive the same verified URL. |
| E15 | Deny or remove trust, spoof a host, expire a certificate and retry after repair | No insecure link or unsafe bypass. The desktop repairs valid routes. Uninstall removes only this installation's trust materials. |
