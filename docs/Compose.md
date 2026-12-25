# Compose files in Cradle

Cradle runs the services in your project's Compose file, whatever they are. It has no list of supported languages, frameworks or databases. If a service runs in a Linux container on Apple silicon, Cradle can run it.

Put the file at the root of the Git repository as `compose.yaml`, `compose.yml`, `docker-compose.yml` or `docker-compose.yaml`. Every worktree gets its own copy of the services, its own data and its own HTTPS address. The file keeps working with `docker compose up`.

## A small example

```yaml
services:
  web:
    build: .
    ports: ["8000:8000"]
    volumes: [".:/app"]
    environment:
      DATABASE_URL: postgres://postgres:dev@db/app
    depends_on:
      db: {condition: service_healthy}
  db:
    image: postgres:17-alpine
    environment: {POSTGRES_PASSWORD: dev}
    volumes: ["data:/var/lib/postgresql/data"]
    healthcheck: {test: pg_isready -U postgres, interval: 2s, retries: 30}
volumes:
  data:
```

Cradle opens `web`, because it publishes a port and nothing else depends on it. If several services could be the one people open, Cradle asks you to mark one.

```yaml
services:
  web:
    x-cradle: {open: true}
```

`x-cradle` is an extension field, so Docker Compose ignores it. It also [shares a service between worktrees](Data-isolation.md).

## The app you open

- It must listen on `0.0.0.0`, not `127.0.0.1`, on the port in the file.
- It must accept the address that Cradle gives it, such as `shop-main-7h2x.localhost`. Some frameworks refuse names they don't know. Add `.localhost` to their list of allowed hosts.
- The first start can take a few minutes while the app installs packages. Cradle waits for up to 15 minutes, as long as the service keeps running.

## Edit code while it runs

Mount the source folder under `volumes`, as `web` does above. The private VM never sees your Mac's disk. Cradle copies the folder in and sends each edit within a few seconds.

- Only files that Git tracks, or would offer to add, are copied. Cradle skips ignored files and names that usually hold secrets, such as `.env`, `*.pem` and `*.key`.
- If the Compose file mounts one file that isn’t copied, Cradle asks you to list it under `secrets` or `configs` instead. A mounted folder that doesn’t exist yet starts empty.
- Files that the container writes stay in the container. They never come back to your checkout.
- A mounted folder can hold up to 20,000 files and 512 MiB.

A build can use up to 20,000 files and 512 MiB, not counting what `.dockerignore` leaves out. In a large repository, put the rules for one image next to its Dockerfile, such as `web.Dockerfile.dockerignore`.

On Start, Cradle reuses a worktree’s local image when its image ID, staged files and build options match the last successful build. Missing or changed images go through BuildKit, up to four at a time. Every image is ready before the first container starts, as in Compose. Cradle then starts independent services in groups of up to three and respects dependency conditions. A one-time job runs separately.

For hot reload, keep the files needed to install dependencies in the build context, mount the source and run the app’s watcher. Use the Dockerfile’s ignore file to exclude mounted source that the build never reads. Include any dependency manifests the Dockerfile copies.

A service with only a `build` gets new code from a new build. When its files change, Cradle says that the app still runs the older build. Sleep and start the environment to rebuild it. An agent does the same by planning and starting again.

## Settings and secrets

`${NAME}` takes its value from the `.env` file next to the Compose file, or from a default such as `${NAME:-value}`. `env_file`, `secrets` and `configs` work too. Cradle never reads your shell's variables.

New worktrees rarely have the files that Git ignores. If one is missing, Cradle uses the file from the repository's main checkout.

**What Cradle keeps.** The review shows the names of the settings and files, never their values. Cradle reads the values at each start and passes them only to the services that ask for them. It doesn't save them in its own records, log them or show them to agents. The private VM holds them for as long as the container exists.

**What to use.** Your services can read these values, use the internet and connect to servers on your Mac through `host.docker.internal`. Use development credentials and run only code you trust. Images, ports and folders decide what you approve, so a value used in one of those does appear in the review.

Use **Add project** in Cradle or explicitly ask a connected agent to add the project. Matching worktrees can use the same setting names and files. Worktree-only setup cannot grant access to new settings.

## Migrations and other one-time services

A service runs to the end before another starts when that one says so.

```yaml
services:
  web:
    depends_on:
      migrate: {condition: service_completed_successfully}
  migrate:
    build: .
    command: ./migrate.sh
```

Like Compose, Cradle runs it again at each start. If it ends with an error, the start fails.

## What each field does

| Fields | In Cradle |
| --- | --- |
| `image`, `build`, `command`, `entrypoint`, `environment`, `env_file`, `working_dir`, `user`, `depends_on`, `healthcheck`, `secrets`, `configs`, `shm_size`, `tmpfs`, `ulimits` | Work as in Compose. Builds use BuildKit. A rebuild replaces the image, and Cradle removes the old one after the start. |
| `healthcheck` times | Your interval, retries and start period decide how long a service may take to become healthy. A start waits up to 15 minutes in all. Add `x-cradle-health-timeout-seconds: 30` at the top level to limit each health check to 30 seconds including retries. This accepts 1 through 900 seconds and preserves existing provider and storage identities. |
| `volumes` | Named volumes are private to the worktree and survive sleep. Folders and files from the checkout are copied in. |
| `ports` | Cradle gives one service an HTTPS address. Other services reach each other by name. Your Mac can't connect to them directly. |
| `mem_limit`, `deploy.resources.limits.memory` | Set the most memory a service may use. The default is 2 GiB. |
| `profiles` | Services that belong to a profile stay off, except the empty profile `""`. |
| `cap_add` | `SYS_NICE`, `IPC_LOCK` and `SYS_PTRACE` work, because they stay inside the container. |
| `networks`, `restart`, `container_name`, `hostname`, `labels`, `logging`, `platform` for arm64, and limits on CPU use | Ignored. Cradle connects, names, starts and stops the services itself. |
| `develop` | Ignored. Mount the source folder instead. |

The review lists what works differently for your project. Cradle refuses a field it doesn't know, and says which one.

## What Cradle refuses

These give a container access to your Mac or to the whole VM.

- Folders outside the checkout, including your home folder and the Docker socket
- `privileged`, `devices`, `network_mode`, `pid`, `ipc` and other added system access
- External volumes, and volumes with driver options

These don't work yet.

- `extends`, `include` and `volumes_from`
- Secrets for a build, and `RUN --mount` with `type=secret` or `type=ssh`
- A Dockerfile outside its build folder
- Images that exist only for Intel processors

## Check it against real projects

[A test](../tools/test-public-projects.py) reads the 39 projects in Docker's [awesome-compose](https://github.com/docker/awesome-compose) collection as they were published. Cradle accepts 27. Nine others ask for access to the Mac or for another kind of processor. The last three publish several ports and need `open: true` on one service.

Run it with `python3 tools/test-public-projects.py` after building. Add `--start flask` to run one of them, or `--start` alone to run them all.
