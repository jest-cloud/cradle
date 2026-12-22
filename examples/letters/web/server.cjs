const http = require('node:http');
http.createServer(async (req,res) => {
  if (req.url === '/health') return res.end('ready');
  try {
    const target = await fetch(process.env.PDF_URL + '/health', {signal:AbortSignal.timeout(4000)});
    if (!target.ok || target.headers.has('x-invoice-footer')) throw Error('Unexpected variant');
    res.writeHead(200, {'content-type':'text/html; charset=utf-8'});
    res.end('<!DOCTYPE html><html><title>Letters</title><main style="font:18px system-ui;margin:12% auto;max-width:480px;color:#153c35"><h1>Letters</h1><p>Shared PDF renderer is ready.</p></main></html>');
  } catch { res.writeHead(503).end('Renderer unavailable'); }
}).listen(3000);
