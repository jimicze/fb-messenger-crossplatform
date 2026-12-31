import { readFileSync } from 'node:fs';

const workflow = readFileSync('.github/workflows/release.yml', 'utf8');
const failures = [];

const requiredSnippets = [
  {
    text: '$generatedManifestDir = Join-Path $manifestDir "manifests\\j\\jimicze\\MessengerX\\$VERSION"',
    message: 'winget workflow must use wingetcreate output path under winget-manifests\\manifests',
  },
  {
    text: '$localePath = Join-Path $generatedManifestDir "jimicze.MessengerX.locale.en-US.yaml"',
    message: 'locale manifest path must be derived from generatedManifestDir',
  },
  {
    text: "$ErrorActionPreference = 'Stop'",
    message: 'winget step must stop on PowerShell errors so failures are not silently ignored',
  },
  {
    text: 'if ($LASTEXITCODE -ne 0) {',
    message: 'winget step must check wingetcreate native exit code (submit failure was previously swallowed)',
  },
  {
    text: 'wingetcreate.exe update jimicze.MessengerX',
    message: 'winget workflow must still generate manifests with wingetcreate update',
  },
  {
    text: 'path    = "manifests/j/jimicze/MessengerX/$VERSION/$($file.Name)"',
    message: 'manifest files must be uploaded into the upstream manifests/j/jimicze/MessengerX/<version> path',
  },
  {
    text: 'https://api.github.com/repos/$forkRepo/git/trees',
    message: 'winget submit must create a git tree in the fork via GitHub API',
  },
  {
    text: 'https://api.github.com/repos/$forkRepo/git/refs',
    message: 'winget submit must create a branch ref in the fork via GitHub API',
  },
  {
    text: 'https://api.github.com/repos/$upstreamRepo/pulls',
    message: 'winget submit must open the PR against microsoft/winget-pkgs via GitHub API',
  },
];

const forbiddenSnippets = [
  {
    text: '$manifestDir\\j\\jimicze\\MessengerX\\$VERSION',
    message: 'winget workflow must not use the pre-wingetcreate path missing the manifests segment',
  },
  {
    text: '.\\wingetcreate.exe submit',
    message: 'winget submit must not use wingetcreate submit (it force-syncs the fork via merge-upstream, which fails without workflow-scoped PAT)',
  },
  {
    text: 'winget-pkgs/merge-upstream',
    message: 'winget workflow must not depend on syncing the fork branch with merge-upstream',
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
  console.error('release.yml winget manifest path check failed:');
  for (const failure of failures) {
    console.error(`- ${failure}`);
  }
  process.exit(1);
}

console.log('release.yml winget submit uses generated manifests and upstream-based API PR creation.');
