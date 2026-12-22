import { readFileSync, realpathSync } from "node:fs"
import { fileURLToPath } from "node:url"

const linked = realpathSync(new URL("../../../node_modules/@fixture/contracts", import.meta.url))
const source = fileURLToPath(new URL("../../../packages/contracts", import.meta.url))
if (linked !== source || !readFileSync(linked + "/src/index.ts", "utf8").includes("greeting"))
  throw Error("The linked package is missing")
