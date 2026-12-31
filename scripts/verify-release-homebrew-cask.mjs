import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';

const failures = [];
const scriptPath = 'scripts/update-homebrew-cask.mjs';
const workflow = readFileSync('.github/workflows/release.yml', 'utf8');

const fixture = `cask "messenger-x" do
  arch arm: "aarch64", intel: "x64"

  version "1.5.12"
  sha256 arm:   "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         intel: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

  url "https://github.com/jimicze/fb-messenger-crossplatform/releases/download/v#{version}/Messenger.X_#{version}_#{arch}.dmg"
  name "Messenger X"
end
`;

const ARM = 'b25105e5222a33fa6ef7bacc31b688c3eef07bc9b298db94494dd35ba28fef8b';
const X64 = '587a527facd840220c921c2eb81989df1605ce89db63c5759ce7a0022418ec58';

const tmp = mkdtempSync(join(tmpdir(), 'cask-patch-'));
try {
  const caskPath = join(tmp, 'messenger-x.rb');
  writeFileSync(caskPath, fixture);
  execFileSync(process.execPath, [scriptPath, caskPath, '1.5.13', ARM, X64], { stdio: 'pipe' });
  const patched = readFileSync(caskPath, 'utf8');

  if (!patched.includes('version "1.5.13"')) {
    failures.push('patch script must update version');
  }
  if (!patched.includes(`arm:   "${ARM}"`)) {
    failures.push('patch script must update inline arm sha256 line');
  }
  if (!patched.includes(`intel: "${X64}"`)) {
    failures.push('patch script must update multiline intel sha256 line');
  }

  // Missing arm hash must fail loudly instead of silently keeping a stale checksum.
  const brokenPath = join(tmp, 'broken.rb');
  writeFileSync(brokenPath, fixture.replace(/sha256 arm:\s+"[^"]+",\n/, 'sha256\n'));
  const broken = spawnSync(process.execPath, [scriptPath, brokenPath, '1.5.13', ARM, X64], { encoding: 'utf8' });
  if (broken.status === 0) {
    failures.push('patch script must fail when arm checksum line is missing');
  }

  // Invalid/empty hash must be rejected.
  const invalid = spawnSync(process.execPath, [scriptPath, caskPath, '1.5.13', 'not-a-sha', X64], { encoding: 'utf8' });
  if (invalid.status === 0) {
    failures.push('patch script must reject non-64-hex sha256 values');
  }

  // Empty arm hash parsed from release digest must be rejected too.
  const empty = spawnSync(process.execPath, [scriptPath, caskPath, '1.5.13', '', X64], { encoding: 'utf8' });
  if (empty.status === 0) {
    failures.push('patch script must reject empty sha256 values');
  }
} finally {
  rmSync(tmp, { recursive: true, force: true });
}

const requiredSnippets = [
  {
    text: 'node "$GITHUB_WORKSPACE/scripts/update-homebrew-cask.mjs" Casks/messenger-x.rb "$VERSION" "$ARM_SHA" "$X64_SHA"',
    message: 'update-homebrew must patch the cask via scripts/update-homebrew-cask.mjs',
  },
];

const forbiddenSnippets = [
  {
    text: 'sed -i "s/^         arm:',
    message: 'broken arm sed pattern never matched the inline "sha256 arm:" line',
  },
  {
    text: 'sed -i "s/^         intel:',
    message: 'fragile intel sed pattern must be replaced by the patch script',
  },
];

for (const snippet of requiredSnippets) {
  if (!workflow.includes(snippet.text)) {
    failures.push(snippet.message);
  }
}
for (const snippet of forbiddenSnippets) {
  if (workflow.includes(snippet.text)) {
    failures.push(snippet.message);
  }
}

if (failures.length > 0) {
  console.error('Homebrew cask release workflow check failed:');
  for (const failure of failures) {
    console.error(`- ${failure}`);
  }
  process.exit(1);
}

console.log('Homebrew cask patch script updates both architectures and workflow uses it.');
