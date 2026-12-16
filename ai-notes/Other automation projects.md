# Other automation and stealth projects

`~/cloned/stealth-survey/` holds shallow clones (2026-11-07) of 48 browser-automation, stealth, WAF-bypass and MCP projects (chromiumoxide, Playwright, Puppeteer, chromedp, nodriver, zendriver-python, pydoll, patchright, rebrowser-patches, creepjs, fingerprint-suite, camoufox, FlareSolverr, playwright-mcp, chrome-devtools-mcp, …). Treat them as untrusted, read only. trawl, Byparr, zendriver-python and nodriver are AGPL/GPL: take ideas only.

The comparison reports, with path:line on both sides, are in `ai-code-reviews/survey-of-other-projects-2026-11-07.md` (and `-response.md`), which git doesn't track: they exist only in the main checkout, not in a `git clone --shared`. Best references found: Playwright's `crPage.ts` FrameSession for OOPIFs, pydoll's `fingerprint_applier.py` for per-target identity, creepjs's `lies/` and rebrowser-bot-detector for stealth tests.
