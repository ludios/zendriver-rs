# Checking the Cloudflare bypass against a live challenge

From this machine, Cloudflare served its full-page "Just a moment..." challenge on every Stack Exchange site (as of 2026-11-14), so `https://unix.stackexchange.com/questions/26548/write-all-tmux-scrollback-to-a-file` is a reliable live target for `Tab::cloudflare().wait_for_clearance(..)`.

- Run headed Chrome on a private Xvfb (`Xvfb :97 -screen 0 1920x1080x24 -nolisten tcp &`, then `DISPLAY=:97`), with a fresh `user_data_dir` per run, or a `cf_clearance` cookie skips the challenge.
- Build the scratch program as an example in a `git clone --shared` copy, never in the shared tree: an example that calls `tab.cloudflare()` breaks default-feature `cargo clippy --all-targets` for every session.
- Read `document.title` with `tab.evaluate`, not `Tab::title`: that asks the browser (`Target.getTargetInfo`), whose copy lags a navigation.
- A pass must end on the guarded page's title. A replacement document can be Cloudflare's "precursor_interstitial" page, or a fresh challenge after a rejected click.
- Keep runs few; about 20 runs on 2026-11-14 didn't make the IP's treatment worse.
