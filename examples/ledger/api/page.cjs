// One-page sample input for the shared PDF merger. Both pages use fixed ASCII text.
module.exports = function page(title, footer) {
  const text = footer.replace(/[()\\]/g, '\\$&');
  const stream = 'BT /F 22 Tf 72 700 Td (' + title + ') Tj 0 -48 Td ($42.00) Tj 0 -140 Td (' + text + ') Tj ET\n';
  const objects = ['<< /Type /Catalog /Pages 2 0 R >>',
    '<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F 4 0 R >> >> /Contents 5 0 R >>',
    '<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>',
    '<< /Length ' + Buffer.byteLength(stream) + ' >>\nstream\n' + stream + 'endstream'];
  let data = '%PDF-1.4\n';
  const offsets = [];
  for (const item of objects) {
    offsets.push(String(Buffer.byteLength(data)).padStart(10,'0') + ' 00000 n \n');
    data += offsets.length + ' 0 obj\n' + item + '\nendobj\n';
  }
  return data + 'xref\n0 6\n0000000000 65535 f \n' + offsets.join('') +
    'trailer\n<< /Root 1 0 R /Size 6 >>\nstartxref\n' + Buffer.byteLength(data) + '\n%%EOF\n';
};
