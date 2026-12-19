// Node 22.18+ can load the exact TypeScript used by the engine.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { choose, retryTurn } from '../src/engine/queue-choice.ts';

const { JAVA = 'java', TLA2TOOLS } = process.env;
if (!process.argv[2] || !TLA2TOOLS) throw new Error('Set TLA2TOOLS and supply an output directory');
const out = resolve(process.argv[2]);
mkdirSync(out, { recursive: true });
const cwd = mkdtempSync(join(out, 'choice-'));
for (const name of ['ChoiceOracle.tla', 'QueueChoice.tla']) {
  copyFileSync(new URL(name, import.meta.url), join(cwd, name));
}
writeFileSync(join(cwd, 'ChoiceOracle.cfg'), 'INIT Init\nNEXT Next\n');
const run = spawnSync(JAVA, ['-XX:+UseParallelGC', '-Xmx2g', '-cp', resolve(TLA2TOOLS),
  'tlc2.TLC', '-workers', '16', '-noGenerateSpecTE', 'ChoiceOracle'], { cwd, encoding: 'utf8', maxBuffer: 8 << 20 });
if (run.error) throw run.error;
const log = join(cwd, 'oracle.log');
writeFileSync(log, run.stdout + run.stderr);
assert.equal(run.status, 0, 'TLC failed. See ' + log);

const ring = ['1', '2', '3', '4'];
const seen = new Set();
for (const row of readFileSync(log, 'utf8').split('\n')) {
  if (!/^<<"(fifo|ring)"/.test(row)) continue;
  const [kind, a, b, c, d] = JSON.parse(row.replaceAll('<<', '[').replaceAll('>>', ']'));
  if (kind === 'fifo') {
    const line = a.map((mask, i) => ({ i, resources: ['x', 'y'].filter((_, bit) => mask & (1 << bit)) }));
    const picked = choose(line, true, job => b[job.i] > 0, job => b[job.i] === 2);
    assert.equal(picked ? picked.i + 1 : 0, c, row);
    seen.add(JSON.stringify([kind, a, b]));
  } else {
    const next = retryTurn(ring, String(a), id => Number(id) === b || c[Number(id) - 1] === 1);
    assert.equal(Number(next), d, row);
    seen.add(JSON.stringify([kind, a, b, c]));
  }
}
assert.equal(seen.size, 4 ** 4 * 3 ** 4 + 4 * 4 * 2 ** 4, 'Incomplete oracle output in ' + log);
console.log(`Matched ${seen.size} distinct QueueChoice inputs. TLC output in ${log}`);
