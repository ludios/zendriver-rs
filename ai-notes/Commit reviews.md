# Commit reviews

`review-commits <sha>` runs five reviewers and prints about 60 KB. Never `tail` its output: a `tail -c 30000` once silently dropped three of the reviews. Save the whole output to a file and list the reviews with `rg -n '^=== ' FILE`; each review is also saved under `~/.ai-code-reviews/{model}/{full sha}`.
