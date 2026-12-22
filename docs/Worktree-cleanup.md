# Clean up an environment

<a id="clean-up-a-preview"></a>

Use **Sleep** when you expect to open the same URL again. Use **Retire environment** when the environment is finished. Retirement removes Cradle’s approval, routing and leaf certificate for one environment. It leaves the Git worktree, branch, images, shared services and persistent volumes alone.

## From the dashboard

1. Choose **Projects → Environments** and check the owning manager, branch and folder. Choose **All projects** to see missing or replaced checkouts under **Leftovers**. The original Git identity distinguishes an old environment from a new checkout at the same path.
2. Close any connections to the environment. Finish checks, release leases, and end your review hold or pin when appropriate. Unlink dependencies from any consumers before retiring their source.
3. Choose **Retire environment**, review the exact checkout and confirm. The manager blocks new work, verifies ownership, stops the private services and removes the route. If verification fails, review the manager and restart it after resolving the issue. Another checkout can continue running.

The [agent workflow](../contract/MCP.md#ending-an-environment) also checks for a clean merged branch. A desktop decision can retire an environment for a deleted checkout without trying to modify its replacement. Agent cleanup never authorizes a Git merge, worktree removal or branch deletion.

## Retained data

Retirement never deletes data. **Leftovers** lists each retired Compose environment that had named volumes, separately from live approvals. Its volumes stay on the manager’s private engine. If the project [shares a service](Data-isolation.md), the data that this worktree had in it stays too.

Approving the same checkout again, in Cradle or through an agent, uses its original volumes and removes it from the list. A new checkout at the same path has a separate identity and starts with empty volumes. Cradle has no action to remove a retained volume or to run a shared service’s `remove` command for a finished worktree.
