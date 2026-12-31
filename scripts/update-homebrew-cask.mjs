import { readFileSync, writeFileSync } from 'node:fs';

const [caskPath, version, armSha, intelSha] = process.argv.slice(2);

function fail(message) {
  console.error(`update-homebrew-cask: ${message}`);
  process.exit(1);
}

if (!caskPath || !version || !armSha || !intelSha) {
  fail('usage: update-homebrew-cask.mjs <cask.rb> <version> <armSha> <intelSha>');
}

const shaPattern = /^[0-9a-f]{64}$/i;
if (!shaPattern.test(armSha)) fail(`invalid arm sha256: "${armSha}"`);
if (!shaPattern.test(intelSha)) fail(`invalid intel sha256: "${intelSha}"`);
if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(version)) fail(`invalid version: "${version}"`);

let content = readFileSync(caskPath, 'utf8');

function replaceExactlyOnce(label, pattern, replacement) {
  const globalPattern = new RegExp(pattern.source, pattern.flags.includes('g') ? pattern.flags : `${pattern.flags}g`);
  const matches = content.match(globalPattern);
  if (!matches || matches.length !== 1) {
    fail(`expected exactly one ${label} occurrence, found ${matches ? matches.length : 0}`);
  }
  content = content.replace(pattern, replacement);
}

replaceExactlyOnce('version', /^(\s*version\s+)"[^"]*"/m, `$1"${version}"`);
replaceExactlyOnce('arm sha256', /\barm:\s*"[0-9a-fA-F]*"/, `arm:   "${armSha}"`);
replaceExactlyOnce('intel sha256', /\bintel:\s*"[0-9a-fA-F]*"/, `intel: "${intelSha}"`);

writeFileSync(caskPath, content);
