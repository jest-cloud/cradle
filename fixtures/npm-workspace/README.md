# npm workspace fixture

A small monorepo for testing Cradle's workspace support. `apps/web` is the Next.js app. It imports TypeScript source from `packages/contracts`. `apps/native` stands in for a second app with another React version, so npm records some packages under its own folder. `packages/unused` is in the lockfile and nothing imports it.

`apps/web/cradle.toml` names two settings. The values belong in an ignored `apps/web/.env.cradle`, which [the live test](../../tools/test-workspace.py) creates in a temporary copy.

Run `npm install --package-lock-only --ignore-scripts` here after changing a manifest.
