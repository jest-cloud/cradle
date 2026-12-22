// docker cp creates root-owned files. TanStack generates route files next to
// source, so copy the staged changes as the unprivileged container user.
import { copyFileSync, mkdirSync, readFileSync } from 'node:fs'
import { dirname } from 'node:path'

for (const path of JSON.parse(readFileSync('/tmp/.cradle-files', 'utf8'))) {
  mkdirSync(dirname(path), { recursive: true })
  copyFileSync('/tmp/' + path, path)
}
