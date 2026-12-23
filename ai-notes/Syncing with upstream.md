# Syncing with upstream

Upstream is the `origin` remote (TurtIeSocks/zendriver-rs); the fork pushes to `gh` (ludios/zendriver-rs). The fork branched at `5b3e94986693`.

Reviewed so far: upstream's `main` through `26c4f09c268a` (2026-11-08), whose applicable changes the fork reimplemented on 2026-11-14, and `a7dc100ee23c` on the unmerged `chore/sync-gpu-catalogue` branch (taken on 2026-12-16, then reverted: see TODO.md's "The GPU catalogue can't take a sync yet"). Next time, start from `git log 26c4f09c268a..origin/main` and `git for-each-ref --sort=-committerdate refs/remotes/origin`.

README.md's "About this fork" names three of the reimplemented changes. The fork's commit bodies name the upstream commit they take from ("This is upstream's …", "The idea is from upstream's …"), so `git log --grep "upstream's"` finds them.

Upstream's unmerged branches, as of 2026-12-16:

- `fix/audit-correctness-sweep` is superseded: upstream re-cut it into PRs (#150–#158) that reached `main` before the fork branched; spot checks found its later fixes in the fork too.
- `feat/launch-path-validation` (`de52e03faf40`, 2026-08) makes the launch path reject or keep what the caller asked for, instead of correcting it quietly. On 2026-12-16 the fork took its invalid `proxy()` URL, its verbatim `cpu_count` / `memory_gb`, and (in the user's stricter form) its `chrome_full_version`; the user asked for more information before deciding on its other two parts: `.sandbox(true)` against the `CI` sniff, and `CHROME_BIN` beating an explicit channel.
- `experiment/windows-full-suite` is a CI experiment; `fix/clippy-1.99-double-must-use` is an async-trait bump that the fork's lockfile already has.

The fork deleted its GitHub Actions workflows and its release-plz setup on 2026-12-23, because nobody used them; don't take upstream's changes to them.

Upstream's `.github/workflows/sync-gpu-catalogue.yml` runs monthly. Its runs fail to open their PR, so upstream hasn't reviewed one; the fork's copy, while it existed, opened ludios/zendriver-rs PR #1 (2026-11-01). Before taking a sync, fix the generator (TODO.md); then check that `cargo run -p gpu-catalogue-gen` with the sync's pins, followed by `cargo fmt`, reproduces its catalogue byte for byte.
