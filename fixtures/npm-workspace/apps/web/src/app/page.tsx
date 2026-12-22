import { greeting } from "@fixture/contracts"
import { Live } from "./live"

export default function Page() {
  return (
    <main>
      <h1>App edit 0</h1>
      <p>{greeting}</p>
      <Live />
    </main>
  )
}
