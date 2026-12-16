# Commit reviews

`rejoin review-commits <sha>` (see AGENTS.md) runs five reviewers and prints about 60 KB. Never `tail` its output: a `tail -c 30000` once silently dropped three of the reviews. Redirect the whole output to a file, then list the reviews with `rg -n '^=== ' FILE`. Each review is also saved in the file that its `===` line names, under `~/.ai-code-reviews/` (the Codex reviewers' directories carry their focus, e.g. `gpt-6.2-sol+approach`).
