#!/usr/bin/env node
/** Regenerate the inspectable API, or check that it matches the pinned schema. */
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { formatFile, root, run } from './format.mjs';

const args = process.argv.slice(2);
if (args.some((arg) => arg !== '--check')) {
  console.error('Usage: node tools/codegen.mjs [--check]');
  process.exit(1);
}

const check = args.includes('--check');
const temporary = mkdtempSync(join(tmpdir(), 'rex-client-codegen-'));
try {
  const source = join(temporary, 'api.rs');
  run('cargo', ['run', '--locked', '--quiet', '-p', 'rex-schema', '--', 'generate', join(root, 'schema', 'snapshot.json'), source], { stdio: ['ignore', 'ignore', 'inherit'] });
  formatFile(source);

  let valid = true;
  for (const name of ['api.rs', 'api.rs.manifest.json']) {
    const actual = readFileSync(join(temporary, name));
    const destination = join(root, 'generated', name);
    if (check) {
      let expected;
      try { expected = readFileSync(destination); } catch { expected = Buffer.alloc(0); }
      if (!expected.equals(actual)) {
        console.error(`Outdated generated/${name}; run just generate`);
        valid = false;
      }
    } else {
      mkdirSync(join(root, 'generated'), { recursive: true });
      writeFileSync(destination, actual);
    }
  }
  if (!valid) process.exitCode = 1;
  else console.log(check ? 'Generated API is up to date.' : 'Generated API updated.');
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
} finally {
  rmSync(temporary, { recursive: true, force: true });
}
