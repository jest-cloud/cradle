# Share services between worktrees and projects

<a id="data-isolation-for-compose-previews"></a>

Every worktree gets private services by default. Each has its own database server, its own data and its own cache.

Only run code you trust. Private services keep development data separate by default, but containers have network access. They can reach servers on your Mac through `host.docker.internal`, even servers listening on `127.0.0.1`. Protect those servers with authentication and use development credentials.

A database server for each worktree uses memory. If your project can keep several sets of data in one server, it can share that server and give each worktree a separate database. Your Compose file says how, because only the project knows what its services do. Cradle runs the commands without knowing what they mean.

## Give each worktree its own data

```yaml
services:
  web:
    build: .
    ports: ["8000:8000"]
    environment:
      DATABASE_URL: postgres://postgres:dev@db/${CRADLE_NAME:-app}
    depends_on: [db]
  db:
    image: postgres:17-alpine
    environment: {POSTGRES_PASSWORD: dev}
    volumes: ["data:/var/lib/postgresql/data"]
    healthcheck: {test: pg_isready -U postgres, interval: 1s, retries: 30}
    x-cradle:
      share: project
      setup: createdb -U postgres "$CRADLE_NAME"
      remove: dropdb -U postgres --if-exists "$CRADLE_NAME"
volumes:
  data:
```

| Field | What it does |
| --- | --- |
| `share: project` | All worktrees of this repository with the same definition use one copy of the service. |
| `setup` | Cradle runs this inside the shared service once for each worktree, after its health check passes. |
| `remove` | Undoes `setup`. If a setup is interrupted, Cradle runs this before it tries again. |
| `${CRADLE_NAME}` | A name that belongs to this worktree. Use it wherever the project needs to tell worktrees apart. |

With the default in `${CRADLE_NAME:-app}`, the same file works with `docker compose up`.

This works for any service that can hold more than one set of data. It could be a database on a server, a virtual host on a message broker, a namespace, a bucket or an index. A cache often needs no `setup`. Put the name in front of each key instead, as [Ledger](../examples/ledger/compose.yaml) does with `CACHE_PREFIX`.

## What the project sharing review tells you

Before the first start, Cradle shows each shared service with the exact `setup` and `remove` commands, and one of these.

- **The project gives each worktree its own data.** There is a `setup` command.
- **The project uses each worktree's own name.** A service that connects to the shared one uses `CRADLE_NAME`. Cradle can't check that it keeps data apart.
- **Every worktree reads and writes the same data.** Nothing separates them. One branch can change or delete what another needs.

Configure sharing once with **Add project**. Matching worktrees inherit these settings.

## Use an existing provider from another repository

Use this when two trusted projects on **one manager** need the same server process with different data. Start the owning checkout first. Leave its `share: project` service, image, volume names, initialization and health check unchanged. The project name is the part before the first dot in the qualified service name. For example, a configured project named `library` owns `store`.

When the original provider has no setup command, you can select **Suggest to other projects** in its service settings. For a web application that already uses `${CRADLE_NAME}` and manages its own isolation, choose **Add service** in the second project and select the exact source. [See the dependency controls](Real-projects.md#add-a-dependency). For multiple callers, a setup command, or a dependency that needs to wait for a healthy server, configure a Compose alias instead.

In the second project, declare an alias for that service. This example uses an authenticated MongoDB server.

```yaml
services:
  api:
    build: .
    ports: ["8000:8000"]
    depends_on:
      db: {condition: service_healthy}
    environment:
      DATABASE: ${CRADLE_NAME}
      DATABASE_URL: ${APP_DATABASE_URL}
  db:
    image: mongo:8
    x-cradle:
      share: existing
      from: library.store
      isolation: external
```

Use **Add project** for the consumer in Cradle or explicitly ask your connected agent to add the project. Both paths validate the same provider definitions. Verify the source, provider key and worktree name. Both projects can reach the same server over their own networks. Connect only projects you trust together.

**External isolation.** Use `isolation: external` when the owner uses fixed data across its worktrees and your project manages its own access. The owner must have no per-worktree setup command. Your application or coding agent must arrange separate database access before use. For MongoDB, give the app a user with read and write access only to its database, using the database name shown in Cradle. Supply `APP_DATABASE_URL` through your usual runtime settings, using the `db` hostname and the correct authentication database. Keep administrator credentials out of the consumer.

Cradle does not create users, grant permissions, generate passwords or insert authenticated connection strings. A worktree name alone cannot restrict access. Sleep and cleanup leave existing accounts and data in place.

For owners that already separate worktrees with `setup` or `CRADLE_NAME`, omit `isolation`. Each direct caller must be private, list the alias in `depends_on` and use `${CRADLE_NAME}` in its environment. Check any project setup and recovery commands before use.

| Service | When to reuse it |
| --- | --- |
| Redis | Only if the owner already shares the service and every client separates keys, queues and Pub/Sub channels. A prefix cannot prevent global commands. Keep it private for clients that flush the server or lack prefix support. Cradle does not install [Redis ACLs](https://redis.io/docs/latest/operate/oss_and_stack/management/security/acl/). |
| Temporal development server | Use an owner with a reviewed command that provisions a [namespace](https://docs.temporal.io/namespaces) for each checkout. Store the server database on a persistent volume with `--db-filename` so the namespace outlasts a restart. Configure every worker, client and schedule to use that namespace. Timers can keep running while a consumer sleeps. Keep a default-namespace-only server private. |

**Compatibility and lifecycle**

- The alias accepts only the same image reference and `x-cradle`. Use a standalone project provider with no dependencies, build, HTTP readiness probe or host settings in its health check. Keep the alias out of `cradle.toml`. A private service cannot be borrowed. Changing one to `share: project` creates a separate storage identity.
- Cradle pins the reviewed provider key. Matching tags alone grant nothing. It refuses missing or ambiguous owners, incompatible aliases and private overrides. The owner can sleep while a consumer runs. After the last consumer sleeps the usual five-minute grace applies. A borrower can wake the kept container only if its image, settings and storage still match. If the owner’s definition changes under the same key, such as a new memory estimate or a retired health check, a consumer won’t start until you review it. Choose **••• → Configure project** and save, or **Configure environment** for a linked worktree. If another verification fails, start the owner first.
- Before removing a project that supplies another project, [make its running provider shared](Real-projects.md#share-a-server-across-projects) or disconnect the borrowing projects. The machine catalog stays unchanged. Docker Compose itself ignores `x-cradle` and would start another server.

## Limits

- **Sharing is for worktrees that trust each other.** They use the same server, often with the same password. Cradle doesn't stop one worktree's code from opening another's database.
- **Migrations stay separate only if the data does.** A command that affects the whole server affects every worktree.
- **A changed project definition is a new service.** If a branch changes the image, settings or commands of a shared service, it gets its own copy with new data. The old one stays.
- **Shared data stays after a worktree is gone.** Cleaning up a worktree’s settings does not run `remove`. See [cleanup and retained data](Worktree-cleanup.md).
- The service that people open is always private.

Leave out `x-cradle`, or use `share: worktree`, to go back to private copies.

## Verification

After a local build with trusted local HTTPS and the [test dependencies](../tools/requirements.txt), run `python3 tools/test-existing-provider.py --review-only`. It creates two disposable Git repositories on a separate manager, uses the agent’s Add project workflow, checks that all three provider keys match and verifies that discovery alone grants no connection and that an existing connection cannot fall back to a private copy. It starts no VM.

With both dmx archives cached, omit `--review-only` to exercise the servers in a disposable VM. The [test recipe](../tools/test-existing-provider.py) shows the Redis key prefix and the Temporal namespace setup. It checks that the consumer keeps all three container IDs, can only use its own MongoDB database, and keeps its data across owner sleep, a manager restart and a consumer-first wake. It then promotes all three providers, removes the original project, takes its source folder offline and wakes the consumer after another manager restart. The test re-adds the original project, disconnects the consumer and checks the original data.

With Go 1.24 or later on Apple silicon, add `--with-worker` to build a disposable [Temporal worker](../tools/fixtures/temporal-worker.go). Each project uses the same schedule ID and queue name in a different namespace. The test triggers each paused schedule and reads its own workflow result before and after restart. This checks namespace routing and storage. It does not test a continuously running scheduler. Sleeping a development server suspends background work. Use a separate server when your app cannot set a namespace for every client and worker, or needs uninterrupted scheduling.

[The live test](../tools/test-any-stack.py) runs unrelated stacks in a private manager. With `--only shared`, two worktrees share one PostgreSQL server. Each counts its own visits, both keep their count through sleep, and a lost setup record never leads to deleted data.
