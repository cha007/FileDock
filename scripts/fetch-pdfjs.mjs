import fs from 'node:fs/promises';
import path from 'node:path';

// pdf.js renders PDF pages inside the webview. The legacy build is used so the
// bundle keeps working on older WebView2 / Safari cores.
const VERSION = '4.10.38';
const BASE = `https://cdn.jsdelivr.net/npm/pdfjs-dist@${VERSION}/`;
const OUT = path.join(process.cwd(), 'public', 'vendor', 'pdfjs');

const files = [
  'legacy/build/pdf.min.mjs',
  'legacy/build/pdf.worker.min.mjs',
  'LICENSE',
];

// Character maps for CJK PDFs whose fonts are not embedded (Adobe-GB1 and
// friends). Fetched from the package listing so the set stays complete.
try {
  const res = await fetch(`https://data.jsdelivr.com/v1/packages/npm/pdfjs-dist@${VERSION}?structure=flat`);
  if (res.ok) {
    const listing = await res.json();
    for (const file of listing.files || []) {
      if (/^\/cmaps\/[^/]+\.bcmap$/.test(file.name)) files.push(file.name.slice(1));
    }
  } else {
    console.warn(`  ! cmap listing unavailable (${res.status})`);
  }
} catch (err) {
  console.warn(`  ! cmap listing failed: ${err.message}`);
}

let ok = 0;
for (const rel of files) {
  try {
    const res = await fetch(BASE + rel);
    if (!res.ok) {
      console.warn(`  ! skip ${rel} (${res.status})`);
      continue;
    }
    const buf = Buffer.from(await res.arrayBuffer());
    const dest = path.join(OUT, rel);
    await fs.mkdir(path.dirname(dest), { recursive: true });
    await fs.writeFile(dest, buf);
    ok++;
  } catch (err) {
    console.warn(`  ! fail ${rel}: ${err.message}`);
  }
}
console.log(`pdf.js ${VERSION}: ${ok}/${files.length} files -> public/vendor/pdfjs`);
