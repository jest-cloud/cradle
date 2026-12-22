# Run your projects in Cradle Build

A connected agent can add the checkout it works in by itself. See [let agents add checkouts](#let-agents-add-checkouts). To add one by hand, launch `dist/Cradle Build.app` and select **Show Cradle → Projects** from the menu bar. Choose **Add checkout** (or **Add checkout to host** when multiple managers are running) for each Git checkout you trust. Approve the exact folder and review its hostname. Under **Projects → Environments**, select **Start environment**, then **Open site**. Cradle leaves the checkout and the default Docker context alone.

## Desktop setup and updates

Click the Cradle icon in the menu bar. Each host shows its active environment count. Choose **Cradle** for the primary manager or a running worktree by name, then select a checkout to start, sleep or wake its environment. **Open in Browser** and **Copy URL** use the verified HTTPS address. Choose **Show Cradle** for setup and detailed diagnostics. Closing the window leaves project environments available. Sleep active environments before stopping the manager.

If **Manager update ready** appears, the previous manager is still serving existing environments. Keep using them until you are ready to switch. End review holds and sleep each checkout when its work is complete, then select **Activate update**. Cradle restores sleeping links and uses the revised recipe on the next wake. No data import is needed.

Cradle recognizes an existing trusted mkcert authority. On a Mac without one, **Set up HTTPS** offers a separate local authority and requests macOS approval for TLS trust in the login keychain. The signing key can issue certificates trusted by this user. Keep the state directory private. **Remove Cradle trust** targets the recorded Cradle fingerprint and requires all environments to be asleep. If you already removed the certificate in Keychain Access, you can still remove the local signing files from the repair screen. Cradle checks the issuing authority, hostname and matching key before deleting cached environment identities. Cradle leaves an externally installed mkcert authority under its owner’s control. The install and removal prompts still need a clean-Mac test.

## Compare two worktrees

Open both environments in the same browser profile. Each has its own address, so cookies and logins stay separate. Changes to the app source in one checkout sync only to that checkout.

Each project owns its accounts, imports and seed data. Cradle keeps host `.env` files out of the VM. A Next.js app can [declare the settings it needs](#give-an-app-its-own-settings).

### What runs

| Project | Services | Data boundary |
| --- | --- | --- |
| [Compose](#onboard-a-compose-project) | The services in `compose.yaml`. Private unless you approve sharing. | Named volumes stay private to the checkout. A shared MongoDB or Redis server gives each checkout [its own credentials](Data-isolation.md). |
| Next.js | One private container with locked npm dependencies | No database or backend. The app can reach the services named in its enabled settings. |
| TanStack Start | One private container that runs Vite | No database or backend |

Next.js and TanStack Start apps receive their own address in `CRADLE_PREVIEW_URL`.

If there is no active lease, job or review, Cradle sleeps the checkout after 15 idle minutes. Opening its URL wakes it. When the last project sleeps the VM stops. Cradle keeps the private disk, named volumes, locked images and build cache for subsequent starts. Review holds last 30 minutes. Select **End review** before manually sleeping a protected environment.

Share services only between worktrees that trust each other. Shared services are unsuitable for mutually untrusted code. App code runs with network access. Only selected source files are staged, including eligible new files. Dotfiles, dependency folders and the host Git directory stay outside the guest. Keep secrets out of source.

### Filter by project

In **Projects**, choose a Git repository from **All projects**. The selection applies to **Worktrees**, **Containers** and **Environments** and stays in place when you refresh. **Settings** still applies to the manager.

**Worktrees** groups Git checkouts by repository. Cradle reads the worktree list for its own repository and for repositories with an approved checkout on a running manager. One approved checkout is enough to list the other worktrees of its repository, even when their folders have different names. Listing them grants no permissions. Use **Add checkout** to review one.

Each worktree row counts its private services. Choose **Manage** to open the corresponding environment. **Environments** lists approved checkouts. Switch to **All projects** to see leftovers from missing or retired checkouts.

<a id="find-a-container-and-manage-its-preview"></a>

### Find a container and manage its environment

**Projects → Containers** opens on **All**. It lists every container reported by each active Cradle manager, including exited containers. When an environment sleeps, Cradle removes its private containers. **All** keeps the configured services visible as **Sleeping** or **Stopped**, with dashes for unavailable readings. Select **Running** to see only live containers. The filter stays selected when you refresh or sort by **Memory** or **Disk**.

Choose **Manage** to see the owning checkout, its holds and the available actions. **Sleep** applies to the whole environment. Each shared service appears once per manager in every project that uses it. Shared and unassigned containers are read only. Switch to **All projects** to see unassigned containers.

Choose **Projects → Containers** to see running containers from each approved, running Cradle manager. Select **Memory** or **Disk** to sort. Choose **Manage** to see the owning checkout, its holds and the available actions. **Sleep** applies to the whole environment. Shared services count once per manager and stay available to other consumers. Shared and unassigned containers are read only.

In **Projects → Worktrees**, expand **Cradle builds** under the host repository to start, restart or stop an approved linked build. Select **All environments** on its row to see its checkouts and add a project to that manager. Confirm the manager and folder on the approval screen. **Projects → Settings** controls local HTTPS and agent connections for the host.

### Browser addresses

The gateway binds TCP 443 on the Mac's loopback interface. It selects the certificate and checkout by TLS server name, checks the HTTP host and routes the request to that checkout’s private web service. Browsers omit the default HTTPS port. A URL such as `https://ledger-main-7h2x.localhost` includes the project, branch slug and a short checkout identifier. The manager refuses conflicting hostnames. When 443 is busy at setup, Cradle tries one shared loopback listener on 18443, then a system-assigned port. All origins include that port. Existing connections stay open during certificate refresh. Cradle checks for renewal every six hours and on startup. **Repair HTTPS** reloads the certificate and rechecks an active environment. A missing or untrusted local mkcert authority still requires user setup.

## Use Codex or Claude Desktop

Open a local Codex session or Claude Desktop **Code** session in the checkout and ask the agent to run the project’s checks.

> Use devstack on this checkout. Show me what it shares, start the environment, run the listed checks, hand me the verified HTTPS link for review, then release your lease.

The server advertises eleven tools. Each client has separate controls for connection and personal skills. **Install skills** adds the onboarding and worktree workflows in `~/.agents/skills` for Codex or `~/.claude/skills` for Claude. **Remove skills** preserves local edits. **Disconnect** removes the matching client entry and revokes its grant. If the tools are absent, reopen the client and start a fresh local session. See the [Codex MCP guide](https://developers.openai.com/codex/mcp/) and [Claude Desktop guide](https://code.claude.com/docs/en/desktop). Registering in Claude Desktop can also make the tools available in Chat. Global skills are optional.

The manager stores approvals, grants, certificates, configuration backups and runtime state in `dist/state`. Keep that directory private. The clients use the absolute path to `dist/devstack-mcp`. To revoke the registration use `dist/devstack-mcp --unpair codex` or `dist/devstack-mcp --unpair claude`. The new manager records leases, review holds, pins, request receipts, jobs and resource bindings in an encrypted local SQLite journal. After an interruption, Cradle verifies engine identity, network and container IDs and published ports before reconnecting. Interrupted jobs fail and previously running work is held for review. Inspect the latest event in Projects. If resource identities cannot be verified, recovery pauses and leaves those resources alone. The manager cannot retroactively recover a stack created by an older version without a journal.

If the private VM stops, Cradle can restart it from the original disk. The manager checks the saved configuration, engine and complete set of containers before starting any service. It verifies the network connections, volumes and published ports before reopening each environment. Check the URL and latest event in **Projects**. Leases, timed pins and reviews keep their original deadlines, including time spent offline. An interrupted check fails and can be retried.

### When recovery pauses

Read the latest event in **Projects** and check which manager owns the environment. A recovery pause protects every checkout on that manager, including sleeping ones. Cradle blocks starts, unpinning and retirement. Leave the original checkout folders, approvals and keys in place.

- **The original private VM stopped.** Cradle could not safely restore every service. Older journal records may lack disk evidence. An interrupted launch or a changed disk, configuration, volume or network can also block recovery. Leave the original files in place. With the private VM and manager stopped, keep a private backup of the entire `dist/state` directory, including its disk, journal and keys. Have a maintainer inspect the saved identities and the original files together before retrying. A replacement disk will fail the identity check even when it has the same size.
- **Cradle could not verify the engine or services.** The original VM may still be running. Keep it intact. Check access to its private socket and verify the engine, container and network identities and published ports. If access is restored to the original, unchanged VM, restart only its manager and recheck **Projects**. If identities differ or remain uncertain, leave recovery paused for inspection.

Do not delete the journal, replace the engine, or run a container or volume prune to clear a hold.

### Let agents add checkouts

A connected agent adds the checkout it works in with `stack_add`, then plans and starts the environment. If the branch or dependencies change, the agent can update the checkout while its environment sleeps. The checkout’s activity shows which client did it. If the app is in a subfolder, the agent names it once. Other worktrees of that repository then use the same app.

Adding a checkout lets its code run in the private engine with network access. To add every checkout yourself, choose **Projects → Settings → Agents can add checkouts → Turn off**. Checkouts already in Cradle stay.

These always need you.

- App settings. An update turns them off until you enable them again.
- Linking a service from another checkout, or changing a linked checkout.
- Allowing [Compose live reload](#live-reload-for-a-private-compose-service) in a checkout or changing its approved build or policy.
- Setting up HTTPS trust.
- A Compose setup that shares a service machine-wide, until a checkout of the same repository has that exact setup approved.

### Manual controls

Review estimated memory and placements before starting. Under **Settings**, review shared services and [set resource limits](Desktop-controls.md#resource-limits) for the local manager. A blocked environment’s **Review limits** button opens these settings. The defaults allow four active environments and 5,120 MiB of projected engine workloads. Plans reserve nothing. The manager checks capacity again under lock at start and deduplicates shared reservations. **Pin** protects a checkout until you unpin it. **Review 30 min** creates a timed hold. Run the named checks in the project card and open the event list for results. Close the window to leave the manager running.

Expand the activity details for per-service estimates and the reasons for them. Cradle reserves 512 MiB for an install or local image build. It skips this allowance when all required npm dependency images are verified on the running private engine. Recent memory peaks still carry a 25% margin. If a new start needs capacity, Cradle first checks for work already eligible to sleep. It preserves active leases, pins, reviews, jobs and requests. A sleeping Compose checkout can leave its last shared provider running for five minutes. This provider still counts toward the memory limit and can serve the next compatible checkout.

### Run a Next.js app from an npm workspace

Choose the app folder, such as `apps/web`. The Git root needs a `package.json` with `workspaces` and the only `package-lock.json`. An app with its own lockfile keeps the standalone recipe.

- **What is installed.** npm installs the chosen app and the workspace packages it links. A neighboring Expo app stays out of the environment.
- **What is copied.** Cradle copies the app, plus code from each linked package. Edits to either hot reload. Packages must be used as source, for example with `transpilePackages`. Ignored build output is not copied.
- **Links.** A link must point to a declared workspace folder in the same checkout. Cradle refuses symlinked folders and paths that leave the checkout. Every other package needs an npm registry address and an integrity hash.
- **Approval.** The root manifest, the lockfile and every workspace manifest count. Review the app again after any of them changes.
- **.npmrc.** Cradle reads only `legacy-peer-deps`, because npm can reject the lockfile without it. The file is never copied.

List workspaces as plain folders or with `*` for one whole folder name, such as `packages/*`. Other patterns are refused. Workspaces are supported for Next.js only.

### Give an app its own settings

A Next.js app can ask for named settings, such as the address and keys of a test Supabase project. Add a `cradle.toml` next to the app's `package.json` and commit it. List names only.

```toml
version = 1

[app]
env = ["NEXT_PUBLIC_SUPABASE_URL", "NEXT_PUBLIC_SUPABASE_ANON_KEY", "SUPABASE_SERVICE_ROLE_KEY"]
```

1. Create `.env.cradle` in the same folder with a value for each name. Use `NAME=` to leave one blank. Keep the file owner-only and ignored by Git. Cradle refuses a file that Git tracks or would let you commit.
2. Review and approve the checkout. The review lists the names.
3. Choose **Enable settings** under **Projects → Environments** while the environment is stopped or asleep, then start it.

**Use test credentials.** The app's code can read every value and has network access. Cradle never reads `.env` or `.env.local` for this, so live credentials there stay out of environments.

Values are literal. Cradle does not expand `$NAME` or `\n`. It passes the declared names to the private container at start and ignores the rest of the file. The private engine holds them until that container is removed at sleep. Cradle does not save values in its own state, log them or return them to agents, which see only whether settings are on. Next.js puts `NEXT_PUBLIC_` values in the page, as it does elsewhere. A linked worktree without the file uses the one in the approved main checkout.

Include only settings the app needs. Omit the service role key for a frontend that needs only public settings. Cradle rejects Supabase secret and service role names under `NEXT_PUBLIC_SUPABASE_` and detects `sb_secret_` keys and legacy service role tokens in public settings. Review the app code too. It can still expose values through its own logging or responses.

Sleep and wake the environment to pick up rotated keys. If `NEXT_PUBLIC_SUPABASE_URL` or `SUPABASE_URL` changes, review the new destination in your file, disable settings and enable them again before starting. A new branch, changed names or any other new approval turns settings off until you enable them again. Agents cannot enable them. Names that Cradle sets itself, and names starting with `NODE_`, `NPM_`, `LD_` or `SSL_`, are refused.

### Onboard a Compose project

See [Ledger and Letters](Example-catalog.md) for the catalog editor, private placement rules, database adapters and application checks.

Choose the root of a Git checkout with a `compose.yaml`. The current importer supports one HTTP app endpoint, exposed ports, literal argument lists, digest-pinned images and local builds. Use short `depends_on` lists or conditions `service_started` and `service_healthy`. The latter requires a reviewed `CMD` health check. It uses the Docker Engine through the private Lighter socket. Cradle never passes the checkout to the Compose CLI. A plain file defaults to private services. Project manifests and image digests are part of the approval. Review and approve any changes before running them.

To opt in to sharing, add a reviewed `cradle.toml` next to `compose.yaml`. For a project folder named `letters` with a web entrypoint and a stateless renderer, use the following policy.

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

The example assumes the renderer has no published ports or dependencies. Review the image, scope, dependencies and cost on each checkout before approval. Machine providers require matching provider names, image digests, commands, declared ports and memory. Project scope additionally binds to the common Git repository. Shared services join the networks of all approved consumers. Use only trusted stateless images. Request `private_services = ["letters.pdf"]` in a plan before starting to get a separate renderer. Sleep an existing checkout before changing placement.

**Build from a worktree.** Use `build: ./web` or `build: {context: ./web}` in place of an image. Track the context and its Dockerfile in Git. Use one digest-pinned base and one instruction per line. Cradle stages the current contents of tracked files, checks the file count and digest again before building and excludes hidden paths other than `.dockerignore`, common secret files and generated dependencies. Keep credentials out of the context. The limit is 8,192 files and 128 MiB per build. By default, a changed input requires a fresh review.

**Keep data private.** Declare a named volume at the top level and mount it using a short entry such as `data:/state`. Cradle keeps this volume private to the checkout across sleeps. Shared services must be stateless. The importer refuses host bind mounts, implicit image volumes, secrets, interpolation and unsupported fields.

**Link a replacement.** Approve both Git roots on the same manager. Sleep the consuming environment, expand **Link a service from another checkout**, then choose **Review link**. Review the source and port before approving. The consumer starts a private copy of the selected leaf under its own dependency name. Other checkouts continue to use their original service. A link cannot depend on another link. Use **Review unlink** before changing or retiring the source approval.

See [cleanup and retained data](Worktree-cleanup.md) for the difference between sleep and retirement.

### Live reload for a private Compose service

To see source edits at the same app URL without approving every save, choose the exact files your development server watches. For a service named `web` with `build: ./web`, track `web/src/label.cjs` in Git and add this table to the project's `cradle.toml`.

```toml
[services.web.live_reload]
target = "/app"
files = ["src/label.cjs"]
```

Set the Dockerfile's final `WORKDIR` to `/app`. For a Node server that imports `./src/label.cjs`, use a watch command such as `CMD ["node", "--watch", "server.cjs"]`. Sleep any running environment and approve the checkout in **Projects**. Confirm the service, file list and guest directory. Each checkout needs this approval, including linked Git worktrees. Only approve code you trust to run with the service's network access and credentials.

Cradle keeps the listed files out of the Docker build. Build steps such as `COPY` and `RUN` must work without them. Cradle copies them to the private container before startup and copies edits while it is awake. In this example `web/src/label.cjs` becomes `/app/src/label.cjs`. There are no host mounts. The app handles reloading and any browser updates. A server that reads a file only at startup needs a watcher. Edits made during sleep arrive on wake.

- Use a private worktree build with no volumes, service replacement or shared placement. It can still depend on shared services.
- Use the exact image working directory under `/app`, `/srv`, `/workspace`, `/usr/src/app` or `/home/node/app`. List up to 128 existing paths relative to the build context. Cradle accepts source modules, styles and HTML under `src/` or `app/` and root modules named `app`, `main`, `server` or `index`. No globs, links, executables or hidden paths. Each file must be UTF-8 text up to 4 MiB.
- Keep secrets out of approved sources. Cradle does not inspect their contents for credentials. Explicit live copies are separate from Docker's `.dockerignore`.
- A missing, untracked or unsafe listed file pauses sync. Restore it, or update the list and review again. Changes to other tracked build inputs, dependencies, Dockerfile, Compose commands or policy also pause sync. Restore the approved inputs to continue or sleep the environment and review the changes. Replan if you edited source between planning and starting.

Run [the isolated live reload test](../tools/test-compose-live.py) with `python3 tools/test-compose-live.py` after building. It uses the existing HTTPS authority, two disposable checkouts and a private VM. Add `--policy-only` to check approvals without starting a VM.

## Engineering checks

For isolated provider and admission checks, build the manager and use an already trusted development authority. Run [the recovery test](../tools/test-start-recovery.py) with `python3 tools/test-start-recovery.py` to interrupt a disposable Compose start and verify provider reuse after restart. Run `python3 tools/test-start-recovery.py --capacity` for changing engine load and a five-minute grace period with another environment serving traffic. The second run creates a bounded workload inside a private test VM. It leaves host pressure settings alone.

The interruption test also releases the last client lease while the manager is creating services. A committed startup job has its own hold. After the job finishes, the test sleeps that checkout and verifies the peer’s original response and container IDs. The [agent contract](../contract/MCP.md#result-handling) has no operation to cancel a committed start. The desktop can [cancel its own unbound start](Desktop-controls.md#cancel-a-startup). Run `python3 tools/test-start-recovery.py --cancellation` to check safe cleanup with a live peer and protected jobs.

Build on Apple silicon with `tools/build-mac.sh`. The local build expects a Docker CLI and mkcert. Changes to the manifests, branch or Compose file need an update from the agent or a new review in Cradle. Next.js, TanStack Start and reviewed Compose environments use the same HTTPS listener.

From the Cradle repository, with the Python packages in `tools/requirements.txt` installed and two worktrees of one project approved, run the following command with their real paths.

```sh
python3 tools/test-clients.py /path/to/first --second /path/to/second
```

It invokes both registered stdio launch commands and verifies the contract, reuse, independent leases, named checks and HTTPS. Add `--handoff` if both environments should stay awake for review.

Run `python3 tools/test-compose.py --crash` after building to exercise three synthetic projects, two isolated stdio grants, stateless sharing, a private override and recovery after an abrupt manager exit. This test starts a second Lighter VM and uses the Mac's existing trusted mkcert authority. It targets only the test manager. Run it separately from memory measurements.

Add `--compare /path/to/new.csv` to the Compose test to compare private and shared renderers on warm images.


Run `python3 tools/test-agent-add.py` after building to check how agents add checkouts. It uses private managers and throwaway Git repositories, starts no VM and needs the Mac's existing trusted mkcert authority.

Run `python3 tools/test-workspace.py` after building to serve [the workspace fixture](../fixtures/npm-workspace/README.md) from a private manager. It edits the app and a linked package, checks settings on and off and retires the environment. The first run downloads packages and needs about 10 GiB of free disk space. With Chrome installed, run `npm install --prefix target/browser playwright-core` before the test to also [check the live page](../tools/workspace-browser.cjs) for preserved state and server credentials in loaded scripts.

Use [the linked Compose test](../tools/test-linked-compose.py) for temporary client registrations, three concurrent sessions per client, private volumes, builds and service replacement. [The retirement test](../tools/test-retirement.py) verifies refusal paths and successful cleanup. [The browser test](../tools/test-browser-previews.py) opens two disposable Next.js environments in Safari and Chrome and checks secure Fast Refresh without bypassing certificate verification. It requires both browsers and existing local trust. Run these tests separately from memory qualification.
