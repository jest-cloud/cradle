# Desktop setup and environment controls

<a id="desktop-setup-and-preview-controls"></a>

An environment runs an app and its services for a Git checkout. Find it under **Projects → Environments**. Choose **Start environment** to launch it, **Open site** to visit its app URL, or **Sleep** to stop idle services. **Wake environment** brings it back at the same URL.

## Open a worktree

In **Projects → Worktrees**, choose **Start** on the branch you want. Cradle uses the project defaults on first start, launches the required services and checks the app over HTTPS. Choose **Open** or click the URL when it appears. A saved URL can also wake a sleeping app.

For a different service configuration, choose **••• → Configure environment** on the worktree row. Save changes before the first start or for the next time you start it. Other worktrees keep their settings. If this branch needs different access, review its services here before starting it.

Use **•••** beside the project name for **Configure project** and **Repair project**. Repair runs immediately and restores matching worktrees and their addresses. Configure lets you [change the services the project runs](Real-projects.md).

## Manage containers

Open **Projects → Containers** and choose a repository. Scroll the table, filter by service or branch, and sort by memory or writable disk. **Refresh** keeps the filter, search and scroll position. If an engine misses a reading, its last inventory stays visible without live measurements or container actions until it responds again.

- Choose **Stop** to free a private service’s working memory. Find it under **Inactive** and use **Start** to bring back the same container. For a group action, check services in the same state and environment.
- Click a name, right-click its row or choose **•••** to see the image size including shared layers, inspect dependencies, see which services may be affected, restart a service or open **Logs & health**. **Pause** suspends work and retains memory. **Resume** continues the process.
- The confirmation names the environment and the services involved. Cradle validates the entire selection against the manager’s private container IDs before acting. If the engine only completes part of a batch, refresh before retrying.
- Shared providers and the service that owns the preview URL stay under environment control. A running job, a lease, a review hold or an active request can temporarily block changes. Check **Environments** for details.
- A service stop lasts for this run. A fresh environment start or cold VM restart restores the approved stack. Service controls never remove a container, image or volume.

## Choose a runtime

On a Mac with Apple silicon, open **Show Cradle → Projects → Settings**. New managers open Settings when the runtime is missing.

1. Choose **Set up dmx** for the free download or **Use local archive** for an existing copy of [dmx 0.5.0 for Apple silicon](https://github.com/cothis/dmx/releases/tag/v0.5.0). For local setup, put `dmx-0.5.0-darwin-arm64.tar.gz` and `dmx-guest-0.5.0.tar.gz` in one folder and select the first file. Review the download sources. **Cancel** leaves the cache unchanged.
2. Confirm installation. If needed, Cradle downloads the [Docker command line client](https://download.docker.com/mac/static/stable/aarch64/) and mkcert 1.4.4 into this manager’s private cache. Cradle verifies the download, unpacks dmx once for this version, checks the CLI’s Apple signature and the guest files, then tests Docker in a temporary VM. **Check readiness** repeats the test using the installed files.
3. Check the private socket address and the Docker version from the last successful test. **Other local contexts** lists detected local Docker sockets for reference. Cradle requires an isolated dmx VM and keeps existing Docker contexts and services untouched.
4. On the host, approve **Set up HTTPS** separately if needed. Each linked Cradle build has its own runtime cache. The primary installation controls HTTPS trust and client connections.

Each manager keeps its own dmx installation separate from your VM disk. Each start verifies the installed CLI and guest files. Cradle keeps both archives for offline repair. If the installed files are damaged while the engine is running, stop the engine before repairing them with **Check readiness**.

For offline use, run each environment once while connected so that images and dependencies are cached. A new image, changed dependency or network-dependent application can still require connectivity.

## Resource limits

Choose **Edit host limits** from **Containers** or open **Projects → Settings → Resource limits** in the Cradle build that owns the environments. Each manager saves its own settings. If memory may be tight for an environment, its **Review limits** button opens this panel. Expand the environment’s activity details to see which services need memory and whether the plan includes temporary build space.

| Setting | Default | Allowed values |
|---|---:|---|
| Engine CPUs | 5 | 1 through the number of logical CPUs available on the Mac |
| Engine memory | 7,168 MiB | 4,096 MiB up to three quarters of the Mac’s memory, or 16,384 MiB if that is more |
| Workload budget | 5,120 MiB | 256 MiB up to engine memory minus 2,048 MiB |
| Active environments | 4 | 1–16 |

Changes to the budget and environment count affect new starts. Existing environments keep running. The engine takes its CPUs and memory when it starts, so changing either restarts a running engine. Cradle lists the environments that will stop and asks first. After you choose **Restart engine**, it stops them, applies the new size to the existing disk and starts them again with the same links, pins and leases.

The budget never refuses a start. If one looks likely to go over it, Cradle first puts idle environments to sleep, then starts and leaves a note. If memory does run out, Linux can stop a service in any running environment.

If the budget was at its maximum, it follows the new ceiling. For example, an 8,192 MiB engine permits 6,144 MiB of workloads. A custom budget stays as entered. Reduce it if it exceeds the new maximum. **Start** is always available. Critical macOS memory pressure and the number of active environments can still stop a start, and Cradle then says why.

## Choose where data is stored

Open **Projects → Settings → Storage** to see where Cradle keeps its engine disk, how much it uses and what is free on that drive. The disk holds images, volumes, databases and everything else that your environments create. Git worktrees are your project's own folders. Cradle never creates or moves them.

Choose **Change…** and pick a drive or a folder. Cradle creates a folder named `Cradle` in it. The drive has to be formatted as APFS and have room for the data. After you confirm, Cradle stops the running environments, copies the disk and starts the same environments again, with their links, pins and leases. The panel shows the progress, and **Cancel move** keeps everything where it was. **Use default folder** moves the data back.

The old copy stays until you choose **Delete old copy…**. Check that your environments work first. Cradle won't move the data again while an old copy exists.

Keep an external drive connected while environments run. If it isn't connected, Cradle refuses to start an environment and names the drive, and never starts an empty engine instead. If the drive is unplugged while environments run, their services stop as in a power failure. Cradle restores them from the disk once the drive is back. Quit Cradle before you eject the drive.

macOS may ask whether Cradle can use files on a removable volume. If you refused, allow it under **System Settings → Privacy & Security → Files and Folders**.

Settings, approvals, certificates and downloaded tools stay in `~/Library/Application Support/Cradle`. The [storage test](../tools/test-storage-location.py) moves a disposable engine to a disk image, unplugs it at different moments and moves it back.

## Move a project to another folder or drive

A project keeps its environments, data and addresses when its Git folder moves, as long as you tell Cradle where it went. Open the installed version of Cradle at least once before you move, so that it can record what the project looks like. Then follow these steps.

1. Put the project's environments to sleep.
2. Copy or move the main folder and its linked worktrees with everything in them, including the hidden `.git` folder. `ditto`, `rsync -a` and Finder all work. A new clone doesn't, because it lacks the local history that Cradle checks.
3. Rename or remove the old folder. You can leave a symbolic link at the old path that points to the new one.
4. Tell Git where the worktrees are now. Name each new worktree path. Without the paths, Git changes nothing while a link at the old location still works.

   ```sh
   git -C /Volumes/Work/shop worktree repair /Volumes/Work/shop-returns
   ```

5. In **Projects → Environments → Leftovers**, choose **Find moved project…** on any of its worktrees. Pick the main folder in its new place, unless a link already leads there. Compare the old and new paths and choose **Move Project**.

Cradle moves no files. It checks that the new folder has the Git history it last saw, that every configured worktree came along and that no other project uses the folder. If something doesn't match, it changes nothing and says what to do. For a worktree that you no longer need, choose **Clean up** first.

| Cradle says | What to do |
| --- | --- |
| The project is still in the old folder | Rename or remove the old folder, or disconnect its drive. Two copies can't use the same environments. |
| The Git history doesn't match | Choose the folder you moved. If you committed after copying, copy again. |
| Git still has an old worktree location | Run the `git worktree repair` command from the message. |
| There is no record that proves it's the same project | Put the project back at the old path, open Cradle there once, then move it again. |

If a link stays at the old path, agents and terminals that still use that path reach the moved project. A copy that you keep, or a new repository at the old path, counts as a separate project with its own data.

Projects can stay on an external drive. When the drive isn't connected, its worktrees appear under **Leftovers** and come back when you connect it. The project needs the same path each time, so keep the drive's name.

The [move test](../tools/test-project-move.py) moves a disposable project with a database to a disk image and connects that image again.

## Cancel a startup

In **Projects**, choose **Cancel start…** on an environment you started from the desktop. Confirm the manager and checkout. **Keep starting** dismisses the dialog. Cancellation is available during provisioning for a sole desktop start, before Cradle records its live binding. Agent and browser starts, joined jobs and active holds stay protected.

Cradle finishes the current engine operation, checks the recorded container and network identities, and removes only the pending startup’s resources. Other environments, persistent data and the worktree settings stay in place. A stale confirmation cannot cancel a later start. Closing a client or releasing a lease does not cancel a job.

If ownership is uncertain, Cradle pins the checkout and pauses new starts on that manager. It preserves the VM and provisioning record for verification on restart. The [disposable cancellation test](../tools/test-start-recovery.py) covers both outcomes with `--cancellation`.

## Follow a start

While an environment starts, its address shows a start page. Choose **Show logs** there, or **Logs** on the worktree in Cradle, to follow image builds, downloads, each service’s output and Cradle’s own steps. Lines that look like errors stand out. A failed start keeps its log and reason until the next start.

The log can contain secrets that your app prints. It stays in memory and is cleared once the app is ready. Agents don’t get it from their tools, and the address gives it only to its own start page. It omits services shared by the whole Mac and clients of another project’s provider.

## Find a failure

Choose **Diagnose** on the checkout. The report lists services in dependency order, their callers’ dependencies and the first observed failure. A running process can still fail readiness. Choose **Retry … readiness** to repeat the approved health command for one private Compose service while the checkout is idle. This leaves its peers running.

Private log entries show only fixed categories such as a timeout or permission failure. The report omits shared logs and raw application text. If startup already rolled back its containers, the manager preserves the failed service and event summary. **Retry this checkout** starts that environment again from its approved configuration. Review recovery warnings before retrying an uncertain stop.

## Change service sharing

Under **Change service sharing**, select a shared service. Review the dependent callers, extra memory and the private services that will restart. A running checkout must be free of pins, reviews, active leases, jobs and requests. **Apply and restart environment** affects the selected checkout. Other environments keep their provider. On an inactive checkout, **Save placement** applies at the next start.

The manager checks the configuration, source snapshot and current service identities again. A stale review requires a new plan. If macOS reports critical memory pressure after the environment sleeps, it stays asleep until you start it again.

## Pin or quit

**Pin for…** protects an environment for 30 minutes, one hour or four hours. **Pin** protects it until **Unpin**. The environment shows the deadline and other holds separately. Expiry never removes another hold.

Choose **Quit Cradle** to stop all environments in this installation and close the app. Cradle ends pins, reviews and agent leases, stops shared services and closes the temporary sandbox. Saved volumes and project settings stay on disk. To leave environments running, close the window instead. Updates reopen the app without stopping your environments. Separate development builds have their own managers.

## Isolated verification

After building, run the following commands with both pinned archives in `dist/state/cache` as `dmx.tgz` and `dmx-guest-0.5.0.tar.gz`. The last three tests need existing local HTTPS trust and the Python dependencies for the [contract checks](../tools/test.py).

```sh
tools/serial python3 tools/test-runtime-setup.py dist/state/cache/dmx.tgz
tools/serial python3 tools/test-desktop-controls.py dist/state/cache/dmx.tgz --inventory
tools/serial python3 tools/test-offline-start.py dist/state/cache/dmx.tgz
tools/serial python3 tools/test-engine-memory.py
```

The [setup test](../tools/test-runtime-setup.py) uses temporary state and the installed system command line tools. The [controls test](../tools/test-desktop-controls.py) uses the disposable helper to verify live dashboard container ownership, includes a deliberately failing readiness command and checks the surviving environment after a private replacement. The [offline test](../tools/test-offline-start.py) preloads a Compose app, stops its manager and starts a new one under a macOS sandbox that denies external IP connections. It checks that a separate Docker context stays selected and its socket receives no connections.

The [engine memory test](../tools/test-engine-memory.py) uses disposable Compose checkouts. It checks the CPU count, compares the running dmx ceiling with Docker’s current memory, rejects a live resize, restarts on the same disk and checks cold and cached dependency costs. Leave at least 10 GiB free throughout the run, including room for VM startup files and downloaded images.

### Local evidence on 18 December 2026

- **Engine memory.** The running engine rejected a live resize. After shutdown, the same disposable Compose environment answered at its original HTTPS URL on the same disk. Lighter reported a ceiling of 6,144 MiB before and 8,192 MiB after the resize.

- **Setup.** The installer rejected a missing approval, loaded the local archive into temporary manager state and repeated the check from cache. Both disposable VMs reported Docker 28.3.3 and shut down. The setup test used existing system command line tools. A clean Mac still needs testing.
- **Diagnosis.** Two healthy Compose environments initially returned the same renderer identity. A third environment failed its web health check and rolled back. Diagnosis identified `web` and the rollback. The healthy checkout’s private readiness command passed when retried. The manager refused the same action on a shared renderer. A test log containing a secret marker returned only a redacted category.
- **Placement and quit.** A 30-minute pin blocked both a placement change and manager shutdown. After unpinning, a stale review still failed. The approved change restarted only the selected environment at the same URL with a new private renderer. The peer kept its original renderer and response. The native WebKit self-test separately exercised the quit dialog and confirmed that cancelling sent no stop command.
- **Offline startup.** A test Compose environment used a digest-pinned image and an existing trusted HTTPS authority. After preloading and shutting down the manager and VM, a new manager started under a child-only macOS sandbox. An outbound probe to a documentation address returned `EPERM` while loopback remained available. Both starts served HTTP 200 on the same URL. The fixture’s default Docker context file remained byte-for-byte identical and its independent engine socket received zero connections.

### Review a stale app plan

If a launch is refused after a plan, refresh **Environments** before asking the client to plan again. The checkout can show up to eight added, changed or removed source paths relative to the latest plan. Review any extra changes in Git. A changed Compose file or Dockerfile needs a new review. Other source edits don’t. A new file under a private placement rule must be reviewed and tracked in Git first. File contents and change hints stay out of client logs. The hint can be unavailable after a restart, for a missing manifest or when Cradle cannot safely read the directory.

For [agent registration](../contract/MCP.md#add-project), choose the real local checkout and app directories. A symlink to another checkout cannot stand in for the selected directory. An agent can target multiple approved checkouts under the same paired grant. Service names must match the selected checkout. A grant never authorizes desktop-only operations.

Run the following checks with the Python dependencies for the contract tests. They use disposable Git checkouts, managers and synthetic client grants.

```sh
tools/serial python3 tools/test-detached-inputs.py
tools/serial python3 tools/test-client-scope.py
```

The [client scope test](../tools/test-client-scope.py) refused root aliases, symlinked app and parent directories, unapproved targets, shared-service logs, mismatched service names, a raw command field, another grant’s plan and a plan for another checkout. Neither client grant could use desktop-only manager methods. Rotating one grant blocked that client and left its peer working. A symlink in place of a grant file was refused.
