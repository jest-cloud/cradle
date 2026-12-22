import { createHash } from "node:crypto"

export const dynamic = "force-dynamic"

// A digest proves the value arrived without returning it.
export function GET() {
  const key = process.env.SUPABASE_SERVICE_ROLE_KEY
  return Response.json({
    url: process.env.NEXT_PUBLIC_SUPABASE_URL ?? null,
    key: key ? createHash("sha256").update(key).digest("hex") : null,
    other: process.env.DEMO_UNDECLARED ?? null
  })
}
