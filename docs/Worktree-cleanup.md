# Remove a project and keep its data

<a id="clean-up-a-preview"></a>

Use **Sleep** to stop running services while keeping your URL.

## From the dashboard

Projects configured with **Add project** follow Git. When Git removes a linked worktree, Cradle checks the repository, the old path and the worktree registration before taking down its private runtime and local address. A move that preserves the Git registration keeps the address. If the folder is merely unavailable, reconnect it. If you moved the project, [tell Cradle where it went](Desktop-controls.md#move-a-project-to-another-folder-or-drive). Cradle never removes your Git worktree.

To stop using a whole project, choose **Manage** on the main worktree, then **Remove project**. Review the folder and number of worktrees. Finish active jobs, close browser connections and release holds. If other projects use a server supplied by this project, first [make the service shared](Real-projects.md#share-a-server-across-projects) while it is running or disconnect those projects. A change to the selected membership invalidates the removal request. Refresh before retrying.

Removal stops private services and removes active project settings, routes and certificates. It keeps persistent data, Git files and user-maintained profiles. Cradle retains a recoverable copy of local project settings outside the active registry. If a removal is interrupted, use **Finish removal** where available.

For an explicit whole-project removal request, an agent can call `stack_remove` with the main worktree and `action: preview`. Check the affected count. Passing the returned project ID and revision with `action: remove` runs the same checks as the desktop. Disabling agent project changes disables removal too. Sleep and lease release never remove a project.

Older single-worktree registrations still have a **Clean up** action. It removes only that registration. The [agent workflow](../contract/MCP.md#ending-an-environment) for explicit single-worktree cleanup also checks for a clean merged branch.

## Retained data

Cleanup preserves persistent data. **Leftovers** lists each removed Compose environment that had named volumes, separately from active worktrees. Its volumes stay on the manager’s private engine. If the project [shares a service](Data-isolation.md), the data that this worktree had in it stays too.

Adding the same worktree again, in Cradle or through an agent, uses its original volumes and removes it from the list. A new checkout at the same path has a separate identity and starts with empty volumes. Cradle has no action to remove a retained volume or to run a shared service’s `remove` command for a finished worktree.
