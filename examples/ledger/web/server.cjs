const http = require('node:http');
const escape = value => value.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;');
http.createServer(async (req, res) => {
  if (req.url === '/health') return res.end('ready');
  try {
    if (req.url === '/invoice/42.pdf') {
      const file = await fetch('http://api:3000/invoice/42.pdf');
      if (!file.ok) throw Error('Document unavailable');
      return res.writeHead(200, {'content-type':'application/pdf'}).end(Buffer.from(await file.arrayBuffer()));
    }
    const [data, brand] = await Promise.all([fetch('http://api:3000/invoice/42'), fetch('http://assets/')]);
    if (!data.ok || !brand.ok) throw Error('Dependency unavailable');
    const invoice = await data.json();
    res.writeHead(200, {'content-type':'text/html; charset=utf-8'});
    res.end('<!doctype html><html><title>Invoice 42</title><style>body{background:#f4f3ee;color:#163835;font:18px system-ui;margin:9vh auto;max-width:620px}main{margin:16px;padding:8%;background:white;border-top:6px solid #287762}h1{font:48px Georgia}small{letter-spacing:2px;text-transform:uppercase}p{display:flex;justify-content:space-between;border-block:1px solid #d5ded8;padding:24px 0}footer{margin:38px 0}a{color:#226856}</style><main><small>'+
      escape(await brand.text())+'</small><h1>Invoice '+Number(invoice.number)+'</h1><p>Amount due <b>'+
      escape(invoice.total)+'</b></p><footer>'+escape(invoice.footer)+'</footer><a href="/invoice/42.pdf">Download PDF</a></main></html>');
  } catch { res.writeHead(503).end('Invoice unavailable'); }
}).listen(3000);
