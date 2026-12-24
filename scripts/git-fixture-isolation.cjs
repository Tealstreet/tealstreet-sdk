const { mkdtempSync, rmSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');

// An inherited GIT_DIR (worktrees, hooks, agent harnesses) makes git in a throwaway
// fixture operate on the caller's real repository; PR #3858's branch was overwritten
// that way. HOME and XDG_CONFIG_HOME move to a temp dir so no user config or hooks apply.
function isolateGitEnvironment() {
  for (const key of Object.keys(process.env)) if (key.startsWith('GIT_')) delete process.env[key];
  const home = mkdtempSync(join(tmpdir(), 'git-fixture-home-'));
  Object.assign(process.env, { HOME: home, XDG_CONFIG_HOME: home, GIT_CONFIG_NOSYSTEM: '1' });
  process.on('exit', () => rmSync(home, { recursive: true, force: true }));
}

module.exports = { isolateGitEnvironment };
