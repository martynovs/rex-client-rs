#!/usr/bin/env node
/** Stable rustfmt plus readable spacing between Rust items and field attributes. */
import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, relative, resolve } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

export const root = dirname(dirname(fileURLToPath(import.meta.url)));

const item = /^(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|extern(?:\s+"[^"]*")?)\s+)*(?:fn|impl|struct|enum|trait|type|const|static|mod)\b/;

export function run(command, args, options = {}) {
  const result = spawnSync(command, args, { cwd: root, stdio: 'inherit', ...options });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`${command} exited with ${result.status ?? result.signal}`);
}

export function spaceItems(source) {
  const lines = source.split(/\r?\n/);
  if (lines.at(-1) === '') lines.pop();

  const result = [];
  for (const line of lines) {
    const text = line.trimStart();
    const startsItem = item.test(text) || text.startsWith('#[') || text.startsWith('//');
    if (startsItem && result.length && result.at(-1).trim()) {
      const previous = result.at(-1);
      const previousText = previous.trimStart();
      const sameIndent = previous.length - previousText.length === line.length - text.length;
      const endsItem = previousText === '}' || previousText === '};' || (
        (item.test(previousText) || previousText.startsWith('use ') || previousText.startsWith('pub use '))
        && /[;}]$/.test(previousText)
      );
      const fieldBeforeAttribute = text.startsWith('#[') && previousText.endsWith(',');
      if (sameIndent && (endsItem || fieldBeforeAttribute)) result.push('');
    }
    result.push(line);
  }
  return `${result.join('\n')}\n`;
}

export function formatFile(path, { check = false } = {}) {
  run('rustfmt', ['--edition', '2024', ...(check ? ['--check'] : []), path]);
  const before = readFileSync(path, 'utf8');
  const after = spaceItems(before);
  if (before === after) return true;
  if (check) {
    console.error(`Needs item spacing: ${relative(root, path)}`);
    return false;
  }
  writeFileSync(path, after);
  return true;
}

function rustFiles(directory) {
  return readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    if (['target', '.git', 'node_modules', 'tmp'].includes(entry.name)) return [];
    const path = join(directory, entry.name);
    if (entry.isDirectory()) return rustFiles(path);
    return entry.isFile() && entry.name.endsWith('.rs') ? [path] : [];
  });
}

export function main(args = process.argv.slice(2)) {
  if (args.some((arg) => arg !== '--check')) throw new Error('Usage: node tools/format.mjs [--check]');
  const check = args.includes('--check');
  run('cargo', ['fmt', '--manifest-path', join(root, 'Cargo.toml'), '--all', ...(check ? ['--', '--check'] : [])]);

  let valid = true;
  for (const path of rustFiles(root).sort()) {
    if (path === join(root, 'generated', 'api.rs')) {
      valid = formatFile(path, { check }) && valid;
      continue;
    }
    const before = readFileSync(path, 'utf8');
    const after = spaceItems(before);
    if (before !== after) {
      if (check) {
        console.error(`Needs item spacing: ${relative(root, path)}`);
        valid = false;
      } else {
        writeFileSync(path, after);
      }
    }
  }
  return valid ? 0 : 1;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    process.exitCode = main();
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
