// The proxy terminates TLS for HTML and WebSockets on the same host.
import { createServer, version } from 'vite'

const url = new URL(process.env.CRADLE_PREVIEW_URL)
const socket = { protocol: 'wss', host: url.hostname, clientPort: Number(url.port || 443) }
const server = await createServer({
  server: {
    host: '0.0.0.0',
    port: 3021,
    strictPort: true,
    allowedHosts: [url.hostname],
    origin: url.origin,
    [parseInt(version, 10) >= 8 ? 'ws' : 'hmr']: socket,
  },
})
await server.listen()
