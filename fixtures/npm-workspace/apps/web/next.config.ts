import type { NextConfig } from "next"

const config: NextConfig = {
  // The package ships TypeScript source.
  transpilePackages: ["@fixture/contracts"]
}

export default config
