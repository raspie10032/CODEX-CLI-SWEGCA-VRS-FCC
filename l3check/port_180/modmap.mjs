// prints {key:[start,end]} of every webpack module in a chunk file (bodies are not executed)
import fs from 'node:fs';
const file = process.argv[2];
const src = fs.readFileSync(file, 'utf8');
const tmp = `/tmp/modmap-${process.pid}.mjs`;
fs.writeFileSync(tmp, src);
const m = await import('file://' + tmp);
fs.unlinkSync(tmp);
const out = {};
for (const [k, fn] of Object.entries(m.__webpack_modules__)) {
  const t = fn.toString();
  const i = src.indexOf(t);
  if (i < 0 || src.indexOf(t, i + 1) >= 0) { out[k] = null; continue; }
  out[k] = [i, i + t.length];
}
process.stdout.write(JSON.stringify(out));
