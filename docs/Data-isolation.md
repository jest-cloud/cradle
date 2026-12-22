# Share services between worktrees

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

## What the review tells you

Before the first start, Cradle shows each shared service with the exact `setup` and `remove` commands, and one of these.

- **The project gives each worktree its own data.** There is a `setup` command.
- **The project uses each worktree's own name.** A service that connects to the shared one uses `CRADLE_NAME`. Cradle can't check that it keeps data apart.
- **Every worktree reads and writes the same data.** Nothing separates them. One branch can change or delete what another needs.

You approve the first use of sharing in a repository. After that, agents can add other worktrees with exactly the same setup.

## Limits

- **Sharing is for worktrees that trust each other.** They use the same server, often with the same password. Cradle doesn't stop one worktree's code from opening another's database.
- **Migrations stay separate only if the data does.** A command that affects the whole server affects every worktree.
- **A changed definition is a new service.** If a branch changes the image, settings or commands of a shared service, it gets its own copy with new data. The old one stays.
- **Shared data stays after a worktree is gone.** Retiring an environment doesn't run `remove`. See [cleanup and retained data](Worktree-cleanup.md).
- The service that people open is always private.

Leave out `x-cradle`, or use `share: worktree`, to go back to private copies.

## Verification

[The live test](../tools/test-any-stack.py) runs unrelated stacks in a private manager. With `--only shared`, two worktrees share one PostgreSQL server. Each counts its own visits, both keep their count through sleep, and a lost setup record never leads to deleted data.
