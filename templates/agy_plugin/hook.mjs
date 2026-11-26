// Antigravity SessionStart hook for Papertiger: when a new session starts in a workspace
// that resolves to a Papertiger authority (directly, from a linked worktree, or via a
// repository route), inject that authority and top focus items once so the agent starts grounded.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';

const write = (value) => process.stdout.write(JSON.stringify(value));

function resolveBinary() {
  if (process.env.PAPERTIGER_BIN) {
    return process.env.PAPERTIGER_BIN;
  }
  const exe = process.platform === 'win32' ? 'papertiger.exe' : 'papertiger';
  const home = os.homedir();
  const candidates = [
    path.join(home, '.local', 'bin', exe),
    path.join(home, '.agents', 'skills', 'papertiger', 'bin', exe),
    path.join(home, '.gemini', 'skills', 'papertiger', 'bin', exe),
    path.join(home, '.claude', 'skills', 'papertiger', 'bin', exe),
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  }
  return 'papertiger';
}

function runPapertiger(bin, args, cwd) {
  return spawnSync(bin, args, {
    cwd,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 2500,
  });
}

let input = {};
try {
  input = JSON.parse(fs.readFileSync(0, 'utf8') || '{}');
} catch {
  // Ignore malformed input and return empty response.
}

if (input.hookEventName !== 'SessionStart') {
  write({});
  process.exit(0);
}

let cwd = input.cwd || (Array.isArray(input.workspacePaths) ? input.workspacePaths[0] : '') || '';
if (cwd.startsWith('file://')) {
  try {
    cwd = new URL(cwd).pathname;
    if (process.platform === 'win32' && /^\/[A-Za-z]:/.test(cwd)) {
      cwd = cwd.slice(1);
    }
  } catch {
    // Keep original string if URL parsing fails.
  }
}

if (!cwd || !fs.existsSync(cwd)) {
  write({});
  process.exit(0);
}

const bin = resolveBinary();
const route = runPapertiger(bin, ['route', 'show'], cwd);
if (route.error || route.status !== 0) {
  write({});
  process.exit(0);
}

const routeText = (route.stdout || '').trim();
const focus = runPapertiger(bin, ['focus', '--limit', '6'], cwd);
const focusText = !focus.error && focus.status === 0 ? (focus.stdout || '').trim() : '';

const parts = [
  'Papertiger planning context for this workspace (pass --model <your exact model id> on writes):',
  routeText,
];
if (focusText) {
  parts.push('', focusText);
}

write({
  injectSteps: [
    {
      systemMessage: {
        systemMessage: parts.join('\n'),
      },
    },
  ],
});
