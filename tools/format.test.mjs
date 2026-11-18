import assert from 'node:assert/strict';
import test from 'node:test';
import { spaceItems } from './format.mjs';

test('separates imports and adjacent functions', () => {
  const before = 'use std::fs;\nfn read() {}\nfn write() {}\n';
  const after = 'use std::fs;\n\nfn read() {}\n\nfn write() {}\n';
  assert.equal(spaceItems(before), after);
});

test('separates field attributes without detaching them', () => {
  const before = 'struct Request {\n    pub blocked: bool,\n    #[serde(rename = "exclusive")]\n    pub exclusive: bool,\n}\n';
  const after = 'struct Request {\n    pub blocked: bool,\n\n    #[serde(rename = "exclusive")]\n    pub exclusive: bool,\n}\n';
  assert.equal(spaceItems(before), after);
});

test('keeps function attributes attached', () => {
  const source = 'fn first() {}\n\n#[test]\nfn second() {}\n';
  assert.equal(spaceItems(source), source);
});

test('formatting is idempotent', () => {
  const source = 'struct Item;\nimpl Item {\n    fn a() {}\n    fn b() {}\n}\n';
  assert.equal(spaceItems(spaceItems(source)), spaceItems(source));
});
