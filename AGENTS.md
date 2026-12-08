# Agent rules for this repo

These rules apply to every author: any coding agent, whatever tool runs it, and humans.

- Work on a branch and open a PR. Never push to the default branch.
- Commits use each author's normal git identity. Who may author or commit is listed in `.github/repo-gates.json`.
- Upstream repos Tim does not own do not run these gates. Contributions there follow each project's own guidelines.
- Before every push: format, lint with warnings as errors, and all tests green on that exact head, rebased on current main.
- Fill every section of the PR template with real content. Evidence must name the current head SHA. The house-rules check reads the PR body.
- No em dashes in prose.
- No code comments unless they carry a fact the code cannot: platform or hardware quirks, upstream bug links, `// SAFETY:` on Rust unsafe, license headers, Rust doc comments.
- Claims about hardware are tagged MEASURED (with the command) or UNVERIFIED.
- Do not merge. The owner squash-merges.

## omamix

- Stay hardware agnostic. Do not put device or host names in code. Device roles come from PipeWire properties. `scripts/check-agnostic.sh` enforces this in CI.
- Never change the system default sink or source, Easy Effects, Hyprland binds, or WirePlumber/PipeWire config from an agent session.