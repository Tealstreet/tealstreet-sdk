"""Process environment for tests that build throwaway git repositories.

An inherited GIT_DIR (worktrees, hooks, agent harnesses) makes `git -C <tmp>`
operate on the caller's real repository; PR #3858's branch was overwritten that
way. HOME and XDG_CONFIG_HOME point at the fixture so no user config or hooks apply.
"""
import os


def isolated_git_env(home):
    env = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(home), GIT_CONFIG_NOSYSTEM='1')
    return env
