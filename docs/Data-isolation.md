# Share services between worktrees and projects

<a id="data-isolation-for-compose-previews"></a>

Every worktree gets private services by default. Each has its own database server, its own data and its own cache. Nothing one branch does can reach another.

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

You approve the first use of sharing in a repository. After that, agents can add other worktrees with exactly the same setup.

## Use an existing provider from another repository

Use this when two trusted projects on **one manager** need the same server process with different data. Start the owning checkout first. Leave its `share: project` service, image, volume names, initialization and health check unchanged. The project name is the part before the first dot in the qualified service name. For example, an approved project named `library` owns `store`.

In the second checkout, declare an alias for that service. This example uses an authenticated MongoDB server.

```yaml
services:
  api:
    build: .
    ports: ["8000:8000"]
    depends_on:
      db: {condition: service_healthy}
    environment:
      DATABASE: ${CRADLE_NAME}
  db:
    image: mongo:8
    x-cradle:
      share: existing
      from: library.store
      mongo_uri: DATABASE_URL
```

Choose **Projects → Add checkout** for the consumer. Review the source, provider key, database name and services receiving the login. Each borrowing checkout needs desktop approval. A repository or agent cannot grant itself access. Both projects can reach the same server over their own networks. Only approve code and images you trust together.

**MongoDB access.** The owner can use fixed database names across its own worktrees. The official MongoDB image needs authentication enabled, a working `mongosh`, port 27017 and the original `MONGO_INITDB_ROOT_USERNAME` and `MONGO_INITDB_ROOT_PASSWORD` in the server container. Use an owner health check that waits for initialization to finish. This mode cannot run an owner's per-worktree `setup`.

- Cradle uses the administrator login inside the server to create one user with [readWrite](https://www.mongodb.com/docs/manual/reference/built-in-roles/) on the checkout's database. It checks the login and roles on wake. A pre-existing database without the matching account, a wrong password or unexpected permissions blocks access. Cradle never resets the password or takes over existing records.
- `mongo_uri` names an environment variable. Leave it out of `environment` and `env_file`. Each private service listing `db` in `depends_on` receives the complete URI with the database, `authSource` and `directConnection=true`. Use `${CRADLE_NAME}` if the application also takes a separate database name. Never supply the administrator credentials to the consumer.
- Sleep and retirement retain the records and scoped user. Keep the manager's private `mongo.key` with its original engine storage. A new checkout gets a separate identity. Retirement does not revoke a credential that someone copied out of the private service.

**Other providers.** Omit `mongo_uri` for an owner that already separates worktrees with `setup` or `CRADLE_NAME`. Each direct caller must be private, list the alias in `depends_on` and use `${CRADLE_NAME}` in its environment. The review shows the owner's setup and interruption recovery commands when present. The application must actually use the name. This generic mechanism cannot enforce access controls.

| Service | When to reuse it |
| --- | --- |
| Redis | Only if the owner already shares the service and every client separates keys, queues and Pub/Sub channels. A prefix cannot prevent global commands. Keep it private for clients that flush the server or lack prefix support. Cradle does not install [Redis ACLs](https://redis.io/docs/latest/operate/oss_and_stack/management/security/acl/). |
| Temporal development server | Use an owner with a reviewed command that provisions a [namespace](https://docs.temporal.io/namespaces) for each checkout. Store the server database on a persistent volume with `--db-filename` so the namespace outlasts a restart. Configure every worker, client and schedule to use that namespace. Timers can keep running while a consumer sleeps. Keep a default-namespace-only server private. |

**Compatibility and lifecycle**

- The alias accepts only the same image reference and `x-cradle`. Use a standalone project provider with no dependencies, build, HTTP readiness probe or host settings in its health check. Keep the alias out of `cradle.toml`. A private service cannot be borrowed. Changing one to `share: project` creates a separate storage identity.
- Cradle pins the reviewed provider key. Matching tags alone grant nothing. It refuses missing or ambiguous owners, incompatible aliases and private overrides. The owner can sleep while a consumer runs. After the last consumer sleeps the usual five-minute grace applies. A borrower can wake the kept container only if its image, settings and storage still match. If verification fails, start the owner and review the consumer again.
- Remove or retire the borrowing checkouts before replacing or retiring the last approval for that provider. The machine catalog stays unchanged. Docker Compose itself ignores `x-cradle` and would start another server.

## Limits

- **Sharing is for worktrees that trust each other.** They use the same server, often with the same password. Cradle doesn't stop one worktree's code from opening another's database.
- **Migrations stay separate only if the data does.** A command that affects the whole server affects every worktree.
- **A changed project definition is a new service.** If a branch changes the image, settings or commands of a shared service, it gets its own copy with new data. The old one stays.
- **Shared data stays after a worktree is gone.** Retiring an environment doesn't run `remove`. See [cleanup and retained data](Worktree-cleanup.md).
- The service that people open is always private.

Leave out `x-cradle`, or use `share: worktree`, to go back to private copies.

## Verification

After a local build with trusted local HTTPS and the [test dependencies](../tools/requirements.txt), run `python3 tools/test-existing-provider.py --review-only`. It creates two disposable Git repositories on a separate manager, checks that all three provider keys match and verifies that an agent cannot grant access or request private copies. It starts no VM.

With a cached Lighter archive, omit `--review-only` to exercise the servers in a disposable VM. The [test recipe](../tools/test-existing-provider.py) shows the Redis key prefix and the Temporal namespace setup. It checks that the consumer keeps all three container IDs, can only use its own MongoDB database, and keeps its data across owner sleep, a manager restart and a consumer-first wake. It then retires the consumer and checks the original data.

[The live test](../tools/test-any-stack.py) runs unrelated stacks in a private manager. With `--only shared`, two worktrees share one PostgreSQL server. Each counts its own visits, both keep their count through sleep, and a lost setup record never leads to deleted data.
