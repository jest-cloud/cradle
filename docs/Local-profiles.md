# Run a repository with a local Cradle profile

A local profile supplies Compose, optional service policy and build files from this Mac. Cradle still runs the selected checkout and follows its mounted files. No setup files need to be committed, copied or ignored in the repository.

## Set up a profile

From the installed app, ask its helper where this repository's profile belongs. Use an absolute checkout path. This prints the destination without enrolling or starting anything.

```sh
bridge=/Applications/Cradle.app/Contents/Helpers/devstack-mcp
folder="$("$bridge" --profile-path "$(git rev-parse --show-toplevel)")"
printf '%s\n' "$folder"
```

Prepare the files outside the repository. Copy the folder into that location with private permissions, then choose **Projects → Add project**. Select the main folder, check the services and data access, and choose **Save project**. For example, with a new profile in a separate directory named `my-profile`, run these commands from its parent using the same shell.

```sh
(umask 077
 mkdir -p "$(dirname "$folder")" &&
 mkdir "$folder" &&
 cp -R my-profile/. "$folder/" &&
 chmod -R go-rwx "$folder")
```

Each manager has its own profiles. Worktrees sharing the same Git repository use the same profile. A separate clone or a different repository of the same name has its own identity. While the folder exists, its `compose.yaml` and optional `cradle.toml` take precedence over checkout configuration. A missing or invalid profile file causes an error. The desktop policy editor saves to the profile. Service environment files, mount sources and build contexts still come from the checkout under the normal file rules.

## Change a profile

In **Projects → Worktrees**, choose **••• → Configure project** beside the repository name. **Show in Finder** opens the active profile even if it lives outside the checkout. Edit the service definitions and build files there. Select **Reload** and review the new services, then **Save project**. Worktrees using the same profile keep their addresses. A running environment must sleep before it can adopt new settings.

### Use a different profile in one worktree

For a worktree that needs a different set of services, place a complete profile under `worktrees/<environment_id>/` in the project profile folder. Use the environment ID from `stack_inspect`. Cradle reads that folder only for this checkout, including its own build files and local edits. Review it in **••• → Configure environment**. Removing the override folder restores the project profile for the next review. A profile change does not copy database contents.

## Relocated worktrees

An installed manager can also have a registered profile in `~/.cradle/profiles/<name>` and a linked Git worktree in `~/.cradle/worktrees/<name>`. Use `--profile-path` to find the active folder. A private relocation record ties the folder to the repository, with a matching `.repository` marker in the profile. Leave both in place. Repositories with the same display name cannot inherit each other’s profile.

Moving a worktree into this folder must keep the original Git administration directory and the same worktree directory, on the same filesystem. Cradle checks both identities and requires the old path to be absent. It then keeps the environment ID, hostname and private storage names. The new path still needs a desktop review. A manual copy, a symlink or a new Git worktree does not carry the original identity. Engine disks and environment state stay in Application Support.

To move a whole project to another folder or drive, [tell Cradle where it went](Desktop-controls.md#move-a-project-to-another-folder-or-drive). Its profile, project settings, environment IDs and hostnames stay the same. A project on an external drive also keeps them each time the drive connects.

## Build a service

A profile may contain just `compose.yaml`. To supply a Dockerfile too, put plain UTF-8 files directly under `build/`. Only builds that request a Dockerfile under `cradle-local/` receive those files. Cradle stages them in that reserved directory at the top of the selected context and applies the Dockerfile's ignore rules. This directory exists only in the staged copy. Use a context that does not already contain a folder with that name.

For example, use this `compose.yaml` for a checkout with a tracked `public/` folder.

```yaml
services:
  site:
    build:
      context: .
      dockerfile: cradle-local/site.Dockerfile
    ports: ["80"]
```

Put this in the profile's `build/site.Dockerfile`.

```dockerfile
FROM nginx:alpine
COPY public/ /usr/share/nginx/html/
COPY cradle-local/notice.txt /usr/share/nginx/html/notice.txt
```

Add `build/notice.txt` and limit the files using `build/site.Dockerfile.dockerignore`.

```text
*
!public/
!cradle-local/notice.txt
```

Build files have mode 0644. Invoke shell scripts with their interpreter. Keep credentials, data, links and unrelated files out of the build folder. Cradle allows up to 128 build files and 4 MiB of configuration and build files in total.

## Adjust a copied file

When an app has hardcoded development URLs, prefer service settings and a local proxy first. If a source adjustment is necessary, an optional `edits.json` applies ordered text replacements only to the selected files in staged builds and ordinary volume copies, including live updates. Paths are relative to the checkout. For example, a browser client can call the same HTTPS origin that served the page.

```json
{
  "src/client.ts": [
    {
      "find": "const base = 'http://localhost:3000';",
      "replace": "const base = window.location.origin;"
    }
  ]
}
```

Each search string must match exactly once at its step. If a source change invalidates a match, review the edit before starting again. Use tracked regular UTF-8 source files. Excluded files stay excluded. Dockerfiles, ignore rules and the separate live_reload allowlist cannot be edited this way. No local profile script runs on the Mac.

## Change or remove a profile

Sleep the affected environments first. Changes to the profile invalidate the earlier approval. Review the changes in Cradle before starting again. For a profile in the default location, move the entire profile folder outside the profiles directory to return to ordinary checkout discovery. A registered relocation must keep its profile and matching record together. Removing just the YAML file leaves an incomplete profile. The services and any database sharing still follow the approved configuration. Keep shared service definitions unchanged if you want to reuse the same data.

## Remove a shared service's startup check while keeping its volume

Older provider identities include the health check. When removing one from a local profile, save its normalized definition under the service name in `retired-healthchecks.json` beside `compose.yaml`. Change callers from `service_healthy` to `service_started` if the application handles readiness. For a former command with a three-second interval and five attempts, the file would contain

```json
{"store":{"test":["CMD","check"],"interval":"3s","retries":5}}
```

Keep the file with the profile. Cradle uses this input only to reproduce the original storage identity. It never runs the retired command. Check the provider identities before starting. Changes to the image, configuration, upstream providers or repository can still select different storage. A service with an active check or a provider owned by another project cannot use this option.
