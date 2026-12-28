# Run your projects in Cradle

Choose **Projects → Add project**. Pick the main Git folder or any linked worktree. Cradle finds the main worktree, even when its branch has a different name. Check the services, the files they will use and any shared data. Select **Save project**. No service starts when you save.

Cradle prepares local HTTPS addresses for matching worktrees in the background. Choose **Start** or open an address to run the app. The main worktree gets the project address. The initial branch `feat/order-list` becomes `feat--order-list` in the linked address. A suffix resolves conflicts. Existing addresses stay in place.

Use Git or your coding agent to manage worktrees. Cradle checks configured projects for new members approximately every 15 seconds. A worktree with a different Compose recipe, build inputs or dependency access may need its own configuration. Cradle leaves it out instead of extending access silently. A disconnected disk or missing folder is insufficient evidence of deletion.

You can also [ask a connected agent to add the project](#let-agents-manage-projects). **Add project** works even if you previously registered just one worktree. A local HTTPS trust setup may be needed once per Mac.

## Desktop setup and updates

On first launch, choose **Set up dmx** in Settings and follow the [runtime setup instructions](Desktop-controls.md).

Click the Cradle icon in the menu bar. Choose **Environments** for the primary manager or a running Cradle build by name, then select a checkout to start, sleep or wake its environment. Active environments come first, here and in the **Projects** window. The others follow by the date of their last edit. **Find a Worktree…** opens the searchable list. **Open in Browser** and **Copy URL** use the verified HTTPS address. Choose **Show Cradle** for setup and detailed diagnostics. While Cradle runs, it also appears in Command-Tab and the Dock. Both open its window, also after you close it. Closing the window leaves project environments available. Sleep active environments before stopping the manager.

A new version of Cradle replaces its manager the first time it opens. That stops every running environment, including pinned ones, and Cradle says so. Data and links stay. Open a link or choose **Start** to run one again. If **Manager update ready** appears, that step failed or belongs to another worktree’s build. Select **Activate update** to try again. No data import is needed.

Cradle recognizes an existing trusted mkcert authority. On a Mac without one, **Set up HTTPS** offers a separate local authority and requests macOS approval for TLS trust in the login keychain. The signing key can issue certificates trusted by this user. Keep the state directory private. **Remove Cradle trust** targets the recorded Cradle fingerprint and requires all environments to be asleep. If you already removed the certificate in Keychain Access, you can still remove the local signing files from the repair screen. Cradle checks the issuing authority, hostname and matching key before deleting cached environment identities. Cradle leaves an externally installed mkcert authority under its owner’s control. The install and removal prompts still need a clean-Mac test.

## Compare two worktrees

Open both environments in the same browser profile. Each has its own address, so cookies and logins stay separate. Changes to the app source in one checkout sync only to that checkout.

Each project owns its accounts, imports and seed data. Services get [the settings they ask for](Compose.md#settings-and-secrets), and Cradle never copies `.env` files into the VM.

### What runs

Cradle runs the services in the project's [Compose file](Compose.md). Each worktree has private services and data unless the project [shares a service](Data-isolation.md).

If there is no active lease, job or review, Cradle sleeps the checkout after 15 idle minutes. Opening its URL wakes it. When the last project sleeps the VM stops. Cradle keeps the private disk, the containers with their files, named volumes, images and the build cache for the next start. Review holds last 30 minutes. Select **End review** before manually sleeping a protected environment.

Only run projects you trust. Even a private container can reach servers on your Mac through `host.docker.internal`, including servers bound to `127.0.0.1`. Share services only between worktrees that trust each other. Cradle copies only files that Git lists, without the ones that usually hold secrets. The Git directory stays on your Mac. Keep secrets out of source.

### Filter by project

Choose a repository from **All projects** to filter Worktrees, Services and Containers. The selection stays in place when you refresh. Settings contains machine-level controls. **Worktrees** lists the latest edits first. The date is the newest uncommitted change, commit or branch switch. Search by folder, branch or state. Choose **Start** to run a branch with the project defaults or its saved overrides. Cradle handles first-time setup and shows **Open** and the app URL once the HTTPS check passes. Choose **Sleep** when you finish. Reopening a bookmarked URL wakes a sleeping environment. The browser refreshes while the services start.

The **•••** menu on a worktree row includes **Configure environment**. Review a branch that needs different services or select a private copy for an eligible service. Save your choices to apply them on the next start. Choose **Use project default** to clear an override. **Manage** opens details for a registered environment.

The **•••** menu beside the project name contains two infrequent actions.

- **Repair project** immediately restores project settings from a matching registration, prepares missing environments and refreshes local addresses. It preserves active work and data. It skips incompatible worktrees and keeps service links intact.
- **Configure project** opens the main worktree’s settings. Use **Show in Finder** to edit the active Compose file or [local profile](Local-profiles.md). Select **Reload** to review the result and **Save project** to apply it to matching worktrees. Use this for a change in services or permissions.

### Service settings

Select the project and open **Services**. The filters show all services or just Shared, Project or Worktree services. A provider appears once even if multiple clients or aliases use it.

Under **Project defaults**, select **Configured provider** or **Private copy** for eligible services. Private copies use separate storage and may begin empty. To make an exception, expand the worktree, select the desired placement and save. **Use project settings** clears that exception. Changes apply on the next start. Sleep a running environment first to switch. An explicit cross-project binding cannot be converted into a private copy this way.

Select **Suggest to other projects** to make a standalone project provider discoverable to other projects and agents on this manager. This exposes its qualified service name and image reference. **Stop suggesting** withdraws it from future suggestions. Neither action connects or disconnects clients. Read [how to connect an existing service](Data-isolation.md#use-an-existing-provider-from-another-repository). An image match alone cannot establish application compatibility.

Agents can read `settings` and `suggestions` in `stack_inspect`, then preview and save one change with `stack_configure`. Use the returned revision. A stale edit requires a fresh inspection. Replan after changing settings.

### Share a server across projects

Under **All projects → Services**, choose **Create shared service** to define an image-only server before its first use. Connect a project using **Add service**. For custom initialization, application settings, health checks or named storage, start a project provider first. In **Services → Service settings**, expand the running worktree and choose **Make shared** for that provider. Check the scope before saving. The original project and its consumers can now use the same container even if the project is later removed. Only share between projects that you trust.

**Suggest to other projects** exposes a project service for discovery. Its project must remain configured until you disconnect consumers or use **Make shared**. Making a service shared preserves the running container, setup rules, volume identities and original settings. Cradle does not create a replacement on a mismatch, reload data, read another project's credentials to wake it, or apply later changes to the original project's environment to the promoted server. Keep a separate backup of important data. The shared service remains on this Mac. Removing a project never removes this service.

Choose **Keep running** to retain a started shared server after its last consumer sleeps. **Use auto sleep** restores the five-minute idle policy. The setting does not start a dormant VM. An explicit manager shutdown still stops services. Use a dedicated host if you need continuous availability.

With MCP, inspect a configured worktree and use `stack_configure` with `scope: machine`. Choose `create_shared` with a name and image, `promote` with a running local service name, or `always` or `auto` with an exact name from `settings.shared`. Preview first, check the affected worktree count and save with the same revision. New image-only definitions are available as `shared.<name>`. Existing providers keep their qualified name.

### Add a dependency

In **Services**, expand **Add service** under the intended project. This works from a single project or **All projects**. Give the service a local name such as `cache`. Choose a separate instance per worktree, one per project, or an existing service offered by another project on this Mac. For a new service, enter its image, for example `redis:7-alpine`. Cradle adds the dependency to the web service in every configured worktree. The change takes effect on demand. Save while all worktrees of the affected project are asleep and free of holds.

A coding agent can do the same using `stack_configure`. Supply the inspected revision, worktree, `scope: project`, `service: cache`, `placement: add_project` and `image: redis:7-alpine`. Preview first, then save. Use `add_private` for one instance per worktree. For `connect`, copy the exact `from` and `image` pair from `settings.available`. A connection stays pinned to that provider. It fails if the original provider is unavailable. To disconnect, use **Remove dependency** or `placement: remove`. This only removes dependencies added here. Disconnect consumers and withdraw any offer before removing a source.

New image-only services have no configured persistent volume, custom initialization, port publishing or health check. Use Compose or a [local profile](Local-profiles.md) for those options. A connection preserves the original server's storage. Configure application credentials and data separation independently. The web service must reference `${CRADLE_NAME}` for an existing connection. This check alone cannot guarantee isolation. Verify that each app uses its assigned database, key and channel prefixes, or namespace.

Installed builds keep project defaults and placement choices under `~/.cradle/projects/<repository-id>/`. The shared service directory is `~/.cradle/shared/config.yaml`. A linked development build keeps its own copies in its private state. Cradle reads existing repository settings as a fallback. The desktop project policy editor writes to external settings. Selecting **Add project** reapplies a changed policy to the main worktree. Different existing recipes need separate attention.

<a id="find-a-container-and-manage-its-preview"></a>

### Find a container and manage its environment

**Projects → Containers** opens on **All**. It lists every container reported by each active Cradle manager, including exited containers. When an environment sleeps, its containers stop. **All** keeps the configured services visible as **Sleeping** or **Stopped**, with dashes for unavailable readings. Select **Running** to see only live containers. The filter stays selected when you refresh or sort by **Memory** or **Disk**.

Choose **Manage** to see the owning checkout, its holds and the available actions. **Sleep** applies to the whole environment. Each shared service appears once per manager in every project that uses it. Shared and unassigned containers are read only. Switch to **All projects** to see unassigned containers.

Choose **Projects → Containers** to see running containers from each approved, running Cradle manager. Select **Memory** or **Disk** to sort. Choose **Manage** to see the owning checkout, its holds and the available actions. **Sleep** applies to the whole environment. Shared services count once per manager and stay available to other consumers. Shared and unassigned containers are read only.

In **Projects → Worktrees**, expand **Cradle builds** under the host repository to start, restart or stop an approved linked build. Select **All environments** on its row to see its checkouts and add a project to that manager. Confirm the manager and folder on the approval screen. **Projects → Settings** controls local HTTPS and agent connections for the host.

### Browser addresses

The gateway binds TCP 443 on the Mac's loopback interface. It selects the certificate and checkout by TLS server name, checks the HTTP host and routes the request to that checkout’s private web service. Browsers omit the default HTTPS port. A URL such as `https://ledger-main-7h2x.localhost` includes the project, branch slug and a short checkout identifier. The manager refuses conflicting hostnames. When 443 is busy at setup, Cradle tries one shared loopback listener on 18443, then a system-assigned port. All origins include that port. Existing connections stay open during certificate refresh. Cradle checks for renewal every six hours and on startup. **Repair project** reloads the certificate and rechecks an active environment. A missing or untrusted local mkcert authority still requires user setup.

## Use Codex or Claude Desktop

Open a local Codex session or Claude Desktop **Code** session in the checkout and ask the agent to run the project’s checks.

> Use devstack on this checkout. Show me what it shares, start the environment, run the listed checks, hand me the verified HTTPS link for review, then release your lease.

The server advertises thirteen tools. Each client has separate controls for connection and personal skills. **Install skills** adds the onboarding and worktree workflows in `~/.agents/skills` for Codex or `~/.claude/skills` for Claude. **Remove skills** preserves local edits. **Disconnect** removes the matching client entry and revokes its grant. If the tools are absent, reopen the client and start a fresh local session. See the [Codex MCP guide](https://developers.openai.com/codex/mcp/) and [Claude Desktop guide](https://code.claude.com/docs/en/desktop). Registering in Claude Desktop can also make the tools available in Chat. Global skills are optional.

The manager stores approvals, grants, certificates, configuration backups and runtime state in `dist/state`. Keep that directory private. The clients use the absolute path to `dist/devstack-mcp`. To revoke the registration use `dist/devstack-mcp --unpair codex` or `dist/devstack-mcp --unpair claude`. The new manager records leases, review holds, pins, request receipts, jobs and resource bindings in an encrypted local SQLite journal. After an interruption, Cradle verifies engine identity, network and container IDs and published ports before reconnecting. Interrupted jobs fail and previously running work is held for review. Inspect the latest event in Projects. If resource identities cannot be verified, recovery pauses and leaves those resources alone. The manager cannot retroactively recover a stack created by an older version without a journal.

The engine's disk can hold up to 256 GB. It's a sparse file, so it takes only the space that images and volumes use. A 64 GB disk from an earlier version grows in place the next time the engine starts and keeps its data. Older versions can't open it after that. When less than 10 GB is free, in the engine or on your Mac, a start first removes images and build cache that no worktree needs. It never removes volumes. A start that still runs out of space says so.

A shared service that ended by itself, such as a database that ran out of memory, comes back with the next start, in its original container.

If the private VM stops, Cradle can restart it from the original disk. The manager checks the saved configuration, engine and complete set of containers before starting any service. It verifies the network connections, volumes and published ports before reopening each environment. Check the URL and latest event in **Projects**. Leases, timed pins and reviews keep their original deadlines, including time spent offline. An interrupted check fails and can be retried.

### When recovery pauses

Read the latest event in **Projects** and check which manager owns the environment. A recovery pause protects every checkout on that manager, including sleeping ones. Cradle blocks starts, unpinning and retirement. Leave the original checkout folders, approvals and keys in place.

- **The original private VM stopped.** Cradle could not safely restore every service. Older journal records may lack disk evidence. A changed disk, configuration, volume or network can also block recovery. Leave the original files in place. With the private VM and manager stopped, keep a private backup of the entire `dist/state` directory, including its disk, journal and keys. Have a maintainer inspect the saved identities and the original files together before retrying. A replacement disk will fail the identity check even when it has the same size.
- **Cradle could not verify the engine or services.** The original VM may still be running. Keep it intact. Check access to its private socket and verify the engine, container and network identities and published ports. If access is restored to the original, unchanged VM, restart only its manager and recheck **Projects**. If identities differ or remain uncertain, leave recovery paused for inspection.

Do not delete the journal, replace the engine, or run a container or volume prune to clear a hold.

### Let agents manage projects

A connected agent can preview and save service settings, including shared services, with `stack_configure`. For an explicit [project removal](Worktree-cleanup.md), it must preview the main worktree with `stack_remove` and submit the matching ID and revision. Only connect clients you trust to make these changes.

Ask a connected agent to **Add project** from the main folder or a matching worktree.

> Add this project to Cradle, start only my current worktree and give me its verified HTTPS link.

The agent calls `stack_add` with `scope: project`. Cradle uses the main worktree’s configuration and prepares addresses for matching worktrees. You can ask to add the project without starting anything. An ordinary request to run a single worktree keeps the narrower permissions of `stack_add` without project scope.

Project registration authorizes the configured [settings and secrets](Compose.md#settings-and-secrets), live reload files and shared services for matching worktrees. Project code can run with network access. For an [existing provider](Data-isolation.md#use-an-existing-provider-from-another-repository), Cradle checks the source and pins its identity. Verify that each caller uses its own data and restricted credentials. A project cannot replace a worktree-specific service link.

To manage projects and shared services yourself, choose **Projects → Settings → Agents can manage projects → Turn off**. Agents can still run configured projects. The desktop controls this setting, service replacement links and HTTPS trust.

### Manual controls

Review estimated memory and placements before starting. Under **Settings**, review shared services and [set resource limits](Desktop-controls.md#resource-limits) for the local manager. The **Review limits** button on an environment that may be short of memory opens these settings. The defaults allow four active environments and 5,120 MiB of projected engine workloads. Plans reserve nothing. The manager checks capacity again under lock at start and deduplicates shared reservations. **Pin** protects a checkout until you unpin it. **Review 30 min** creates a timed hold. Run the named checks in the project card and open the event list for results. Close the window to leave the manager running.

The engine memory limit is a ceiling. The VM takes up to 8 GiB of it at boot, or three quarters of a smaller limit, so Linux can cache the files that compilers and databases reread. It takes more only while files are still being reread. Unused pages go back to the Mac, and most of the cache follows once the disk is quiet.

Expand the activity details for per-service estimates and the reasons for them. Cradle reserves 512 MiB for a local image build. Estimates follow what each service recently used, with room for the largest recent peak in the engine. They never refuse a start. If memory may be tight, Cradle first checks for work already eligible to sleep, then starts and leaves a note. It preserves active leases, pins, reviews, jobs and requests. A sleeping Compose checkout can leave its last shared provider running for five minutes. This provider still counts toward the budget and can serve the next compatible checkout.

### Set limits and share stateless tools

[Compose files in Cradle](Compose.md) explains what a project needs. See [Ledger and Letters](Example-catalog.md) for a complete example.

An optional `cradle.toml` next to the Compose file adds what Compose has no field for, such as memory estimates, [named checks](Example-catalog.md) and a stateless service that every project on this Mac can use. For a project folder named `letters` with a renderer that keeps no data, use the following policy.

```toml
version = 1
project = "letters"
compose = ["compose.yaml"]
entrypoints = ["web"]

[services.web]
port = 3000
estimate_mib = 256

[services.pdf]
scope = "machine"
provider = "pdf-v1"
state = "stateless"
estimate_mib = 128
```

The renderer has no published ports or dependencies. Machine-wide providers need matching names, image digests, commands and memory in every project. They join the networks of all approved consumers, so use only stateless images that you trust. Request `private_services = ["letters.pdf"]` in a plan to get a separate renderer. Sleep an existing checkout before changing placement.

To share a database or anything else that keeps data, use [`x-cradle` in the Compose file](Data-isolation.md).

**Link a replacement.** Configure both projects on the same manager. Sleep the consuming environment, expand **Link a service from another worktree**, then choose **Review link**. Review the source and port before approving. The consumer starts a private copy of the selected leaf under its own dependency name. Other checkouts continue to use their original service. A link cannot depend on another link. Use **Review unlink** before changing or retiring the source approval.

See [cleanup and retained data](Worktree-cleanup.md) for the difference between sleep and retirement.

### Live reload for a private Compose service

Most projects should [mount their source folder](Compose.md#edit-code-while-it-runs). Use this older method when a build must not see the files that change. Choose the exact files your development server watches. For a service named `web` with `build: ./web`, track `web/src/label.cjs` in Git and add this table to the project's `cradle.toml`.

```toml
[services.web.live_reload]
target = "/app"
files = ["src/label.cjs"]
```

Set the Dockerfile's final `WORKDIR` to `/app`. For a Node server that imports `./src/label.cjs`, use a watch command such as `CMD ["node", "--watch", "server.cjs"]`. Sleep the environment before changing its configuration. Check the service, file list and guest directory before using **Add project** in Cradle or through a connected agent. Matching worktrees inherit the settings. Only approve code you trust to run with the service's network access and credentials.

Cradle keeps the listed files out of the Docker build. Build steps such as `COPY` and `RUN` must work without them. Cradle copies them to the private container before startup and copies edits while it is awake. In this example `web/src/label.cjs` becomes `/app/src/label.cjs`. There are no host mounts. The app handles reloading and any browser updates. A server that reads a file only at startup needs a watcher. Edits made during sleep arrive on wake.

- Use a private worktree build with no volumes, service replacement or shared placement. It can still depend on shared services.
- Use the exact image working directory under `/app`, `/srv`, `/workspace`, `/usr/src/app` or `/home/node/app`. List up to 128 existing paths relative to the build context. Cradle accepts source modules, styles and HTML under `src/` or `app/` and root modules named `app`, `main`, `server` or `index`. No globs, links, executables or hidden paths. Each file must be UTF-8 text up to 4 MiB.
- Keep secrets out of approved sources. Cradle does not inspect their contents for credentials. Explicit live copies are separate from Docker's `.dockerignore`.
- A missing, untracked or unsafe listed file pauses sync. Restore it, or update the list and review again. Changes to the Dockerfile, Compose commands or policy also pause sync. Restore the approved inputs to continue or sleep the environment and review the changes. Replan if you edited source between planning and starting.

Run [the isolated live reload test](../tools/test-compose-live.py) with `python3 tools/test-compose-live.py` after building. It uses the existing HTTPS authority, two disposable checkouts and a private VM. Add `--policy-only` to check approvals without starting a VM.

## Engineering checks

For isolated provider and admission checks, build the manager and use an already trusted development authority. Run [the recovery test](../tools/test-start-recovery.py) with `python3 tools/test-start-recovery.py` to interrupt a disposable Compose start and verify provider reuse after restart. Run `python3 tools/test-start-recovery.py --capacity` for changing engine load and a five-minute grace period with another environment serving traffic. The second run creates a bounded workload inside a private test VM. It leaves host pressure settings alone.

The interruption test also releases the last client lease while the manager is creating services. A committed startup job has its own hold. After the job finishes, the test sleeps that checkout and verifies the peer’s original response and container IDs. The [agent contract](../contract/MCP.md#result-handling) has no operation to cancel a committed start. The desktop can [cancel its own unbound start](Desktop-controls.md#cancel-a-startup). Run `python3 tools/test-start-recovery.py --cancellation` to check safe cleanup with a live peer and protected jobs. Run it with `--leftovers` to abandon creates and check that recovery, starts and boots remove what they leave.

Build on Apple silicon with `tools/build-mac.sh`. The local build expects a Docker CLI and mkcert. Changes to the branch, Compose file or Dockerfile need an update from the agent or a new review in Cradle.

From the Cradle repository, with the Python packages in `tools/requirements.txt` installed and two worktrees of one project approved, run the following command with their real paths.

```sh
python3 tools/test-clients.py /path/to/first --second /path/to/second
```

It invokes both registered stdio launch commands and verifies the contract, reuse, independent leases, named checks and HTTPS. Add `--handoff` if both environments should stay awake for review.

Run `python3 tools/test-compose.py --crash` after building to exercise three synthetic projects, two isolated stdio grants, stateless sharing, a private override and recovery after an abrupt manager exit. This test starts a second dmx VM and uses the Mac's existing trusted mkcert authority. It targets only the test manager. Run it separately from memory measurements.

Add `--compare /path/to/new.csv` to the Compose test to compare private and shared renderers on warm images.


Run `tools/serial python3 tools/test-agent-add.py` after building to check Add project, repair and worktree preferences. It uses private managers and throwaway Git repositories, starts no VM and needs the Mac's existing trusted mkcert authority.

Run `tools/serial python3 tools/test-worktree-start.py` with the cached runtime to verify first start in a disposable VM. It fetches content unique to the selected branch over trusted HTTPS, sleeps the environment and checks that Start restores the same URL.

Run `python3 tools/test-any-stack.py` after building to start stacks that have nothing in common, in Python, PHP, Go and Ruby with different databases. It checks builds, live edits, settings, sharing and recovery. Add `--only` with one name for a shorter run.

Use [the linked Compose test](../tools/test-linked-compose.py) for temporary client registrations, three concurrent sessions per client, private volumes, builds and service replacement. [The retirement test](../tools/test-retirement.py) verifies refusal paths and successful cleanup. [The browser test](../tools/test-browser-previews.py) opens two disposable environments in Safari and Chrome and checks live edits without bypassing certificate verification. It requires both browsers and existing local trust. Run these tests separately from memory qualification.
