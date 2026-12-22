# Data isolation for Compose environments

<a id="data-isolation-for-compose-previews"></a>

**Default behavior.** Two checkouts can reuse a database server while reading and writing different records. Cradle assigns each worktree its own MongoDB database and Redis prefix. Sleeping an environment keeps its records and queues. Waking it restores the same namespace.

## Connect an application

Use the [Ledger bindings](../examples/ledger/cradle.toml) and the [approved provider catalog](../examples/machine.toml) as a reference. An application must declare its providers in Compose `depends_on` and run privately when it receives credentials.

| Application binding | Behavior |
|---|---|
| `MONGO_URL = "{mongo.uri}"` | Connect as a dedicated user with `readWrite` in one database. Use the database from the URI. |
| `REDIS_URL = "{cache.uri}"` | Authenticate as the worktree’s Redis user. |
| `REDIS_PREFIX = "{cache.prefix}"` | Prepend this value to **every key, queue and Pub/Sub channel**. Redis rejects unscoped access. |

If a consumer cannot set a prefix or authenticate with a named ACL user, omit the prefix binding. Cradle runs a password-protected Redis instance for that checkout. The Redis command allowlist covers basic key operations, lists and Pub/Sub. Administrative commands, unrestricted key enumeration, scripts and flush commands are unavailable to application users.

The private manager provisions the database users before starting application containers. Keep its state directory private, including the adapter key. Keep the original data volumes and matching manager state together. Applications own their seed data and migrations.

## Share one dataset deliberately

1. Sleep both environments and release their holds. Choose two approved, unlinked checkouts of the same repository with matching data providers.
2. In **Projects → Environments**, open **Share data between checkouts**. Inspect the checkout paths and the applications that will access each provider.
3. Choose **Review access**. Approve the native confirmation only if both applications can safely write to the same data. Each consumer receives its own credentials for a new common dataset. Existing private records stay separate.
4. To return to private data, sleep both environments, choose **End shared access** and confirm. Cradle keeps the old common dataset. A later approval creates a new one.

Cradle disables automated checks while mutable data is shared. It cannot prevent trusted application code from changing records or running migrations at startup. Use private data for destructive tests. End shared access before changing a checkout’s approval or retiring it.

## Verification

Run `cargo test --workspace --locked --release` for policy and confirmation tests. The [isolated provider test](../apps/devstack-mcp/src/runtime/tenant_test.rs) also needs Lighter and access to the pinned provider images. Run it with `cargo test --workspace --locked --release scoped_compose_worktrees -- --ignored`. It creates two temporary Git worktrees and a disposable private VM. It starts from a normalized Compose recipe and does not require changes to personal desktop clients or HTTPS trust.

**18 December 2026.** The isolated run used the same invoice ID (42), Redis key (`invoice:42`), queue (`queue`) and Pub/Sub channel (`events`) in both namespaces. Each consumer retrieved its own values. MongoDB rejected peer reads and updates in both directions. Redis rejected access to peer keys, queue writes and channel publishes as well as unscoped operations, flushes, scripts and administrative commands. The second environment kept its data when the first stopped. The first retrieved its records and queue after both providers stopped and restarted.

The [desktop tests](../apps/cradle-build/ui/index.html) covered the consumer list, the active sharing warning and controls during a hold. [Manager tests](../apps/devstack-mcp/src/manager/sharing.rs) rejected changes with a live pin, from an agent, without confirmation or with a stale selection.

A second live run verified that the sleeping environment’s old credentials were denied while the other consumer stayed usable. The test then loaded a pair approval, verified common records and queues under distinct credentials, removed the approval and recovered the original private data. This exercise used the saved approval format. Native confirmation controls were tested separately.

**Interrupted startup.** The integrated provider test also created both accounts for a borrower, disconnected its network before binding and reopened the encrypted journal. Two rollback passes revoked only the borrower's credentials. The original checkout's binding remained valid and the borrower could start again. The journal records the account identity and exact provider ID. Recovery checks the provider against known live or retained bindings before revoking access.
