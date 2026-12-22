"use client"
import { greeting } from "@fixture/contracts"
import { useState } from "react"

// The random value survives Fast Refresh and changes on a full reload.
export function Live() {
  const [loaded, setLoaded] = useState("")
  return (
    <button id="live" data-project={process.env.NEXT_PUBLIC_SUPABASE_URL} data-publishable={process.env.NEXT_PUBLIC_SUPABASE_ANON_KEY} onClick={() => setLoaded(crypto.randomUUID())}>
      {greeting} {loaded}
    </button>
  )
}
