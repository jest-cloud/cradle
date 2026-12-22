const http = require('node:http');
const page = require('./page.cjs');
const renderer = process.env.PDF_URL;
const invoice = { number: 42, total: '$42.00', footer: 'Thank you for your business' };

http.createServer(async (req, res) => {
  try {
    if (req.url === '/health') return res.end('ready');
    if (!['/invoice/42', '/invoice/42.pdf'].includes(req.url)) {
      return res.writeHead(404).end();
    }
    const status = await fetch(renderer + '/health', {signal: AbortSignal.timeout(5000)});
    if (!status.ok) throw Error('PDF service unavailable');
    const footer = status.headers.get('x-invoice-footer') || invoice.footer;
    if (req.url === '/invoice/42') {
      return res.writeHead(200, {'content-type':'application/json'}).end(JSON.stringify({...invoice, footer}));
    }
    const body = new FormData();
    // Keep the small shared provider within its 128 MiB budget. Combine
    // the invoice and payment slip without starting a browser per request.
    for (const [name, title] of [['1-invoice', 'Invoice 42'], ['2-slip', 'Payment slip']]) {
      const file = new Blob([page(title, invoice.footer)], {type:'application/pdf'});
      body.append('files', file, name + '.pdf');
    }
    const pdf = await fetch(renderer + '/forms/pdfengines/merge', {
      method:'POST', body, signal:AbortSignal.timeout(40000)
    });
    if (!pdf.ok) throw Error('Conversion failed');
    res.writeHead(200, {'content-type':'application/pdf'}).end(Buffer.from(await pdf.arrayBuffer()));
  } catch {
    res.writeHead(503).end('PDF renderer unavailable');
  }
}).listen(3000);
