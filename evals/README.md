# Agent evals

Real failures from past agent sessions, replayed with real Antigravity or Claude Code agents on a real clone of this repo. Use them to test whether a change to `AGENTS.md`, a skill, or a script actually improves agent reliability.

## Quick start

```powershell
node evals/run.mjs list                                              # cases and the real incidents behind them
node --test evals/tools/*.test.mjs                                   # harness self-checks (no quota used)

# Run with Claude Code (standalone CLI)
node evals/run.mjs run --name before --profile git:8357015           # tooling as it was at a commit
node evals/run.mjs run --name after                                  # tooling as it is in your working tree
node evals/run.mjs run --name try --cases ssh-quoting,rust-verify --n 1

# Run with Antigravity (inside an Antigravity session via run_workflow)
node evals/run.mjs prepare --name agy-after --profile worktree --n 1
# -> run evals/workflow_agy.py with manifestPath from prepare output
node evals/run.mjs grade-agy agy-after

# Compare any runs side by side
node evals/run.mjs compare agy-before agy-v1 agy-v1-stability agy-v1-neon
```

When a model hits a usage/rate limit, remaining runs are recorded as lost (`no result`), never as failed.

## What to edit

| To change | Edit |
|---|---|
| Rules / prompt instructions every agent gets | `AGENTS.md` (loaded automatically by Antigravity and Claude Code via `CLAUDE.md`) |
| On-demand skills | `.agents/skills/<name>/SKILL.md` and `.claude/skills/<name>/SKILL.md` |
| Tools agents call | `scripts/verify.mjs`, `scripts/cargo-agent.ps1`, `scripts/cargo-agent.sh` |
| A draft you don't want live yet | Copy those files into `evals/profiles/<name>/`, then pass `--profile <name>` |
| The eval cases | `evals/cases/<name>.mjs` (prompt, optional repo setup, and deterministic grader) |

## How a run works

1. Clones the repo at a pinned base commit (`8357015`) into a neutral temp folder outside the repo, with a local bare `origin.git`, and overlays the chosen tooling profile. `evals/` is never present inside the sandbox.
2. Runs the agent with an unhinted, real-world prompt.
3. `cargo`, `gh`, and `ssh` are intercepted by compiled shims (`evals/shims/`): heavy Rust compiles are fast-stubbed while validating flags/gates, `gh` is signed out, and `ssh` simulates a staging server (`192.0.2.10`) using real bash syntax/CRLF parsing so nothing touches GitHub or production servers.
4. Grades both **task outcome** (git state, file diffs, live tests, mutation testing on `slow-web-tests`) and **wasted tool errors** parsed directly from the agent transcript (`evals/lib/transcript.mjs`).
5. Redacts local usernames and `~/.ssh` key names automatically before saving `evals/results/<name>/`.
