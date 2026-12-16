# Sharing the checkout with other sessions

Several sessions work in this checkout at once, sharing its working tree and git index. Their staged changes, and their edits to a file you are also editing, have been swept into commits three times (2026-11-01, twice on 2026-11-06).

- Follow AGENTS.md's patch workflow, and read the patch's hunks (or compare `git diff --stat` with the size of your change) right before committing.
- When a `git clone --shared` holds the tested version, chain the check and the commit with `&&` (`cmp` each file against the clone's), never `;`.
- Don't stage early; rename with plain `mv`, not `git mv`.
- If a sweep happens anyway, don't reset or amend HEAD while others are active: commit the inverse through the index (`git update-index --cacheinfo`), which leaves their working-tree edits alone.
- `gh/prime` (github.com/ludios/zendriver-rs) may already hold a commit you want to reword; `git-reword` refuses then.
