# Syncing with upstream

Upstream is the `origin` remote (TurtIeSocks/zendriver-rs); the fork pushes to `gh`. The fork branched at `5b3e94986`.

Reviewed so far: upstream's `main` through `26c4f09c2` (2026-11-08), whose applicable changes the fork reimplemented on 2026-11-14 (README.md's "About this fork" lists them), and `a7dc100ee23c` on the unmerged `chore/sync-gpu-catalogue` branch (taken on 2026-12-16, then reverted: see TODO.md's "The GPU catalogue can't take a sync yet"). Next time, start from `git log 26c4f09c2..origin/main` and `git for-each-ref --sort=-committerdate refs/remotes/origin`.

The fork's commit bodies name the upstream commit they take from ("This is upstream's 7707ab003", "The idea is from upstream's c4714f982"), so `git log --grep "upstream's"` finds them.

Upstream's unmerged branches, as of 2026-12-16:

- `fix/audit-correctness-sweep` is superseded: upstream re-cut it into PRs (#150–#158) that reached `main` before the fork branched; spot checks found its later fixes in the fork too.
- `feat/launch-path-validation` (`de52e03fa`, 2026-08) isn't in `main` or the fork. It makes the launch path reject or keep what the caller asked for instead of correcting it quietly: an invalid `proxy()` URL (the fork warns and launches DIRECT), `.sandbox(true)` against the `CI` sniff, clamped `cpu_count` / `memory_gb`, a major-only `chrome_version` (TODO.md has that one), and `CHROME_BIN` beating an explicit channel.
- `experiment/windows-full-suite` is a CI experiment; `fix/clippy-1.99-double-must-use` is an async-trait bump that the fork's lockfile already has.

`chore/sync-gpu-catalogue` is regenerated monthly by `.github/workflows/sync-gpu-catalogue.yml`, which doesn't run on the fork, and upstream hasn't reviewed it (the workflow fails to open its PR). Before taking one, fix the generator (TODO.md); then check that `cargo run -p gpu-catalogue-gen` and `cargo fmt` with its pins reproduce the catalogue byte for byte.
