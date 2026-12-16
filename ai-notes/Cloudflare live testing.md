# Checking the Cloudflare bypass against a live challenge

From this machine, Cloudflare served its full-page "Just a moment..." challenge on every Stack Exchange site (as of 2026-11-14), so `https://unix.stackexchange.com/questions/26548/write-all-tmux-scrollback-to-a-file` is a reliable live target for `Tab::cloudflare().wait_for_clearance(..)`.

- Run headed Chrome on an Xvfb of its own (`xvfb-run` isn't installed): `f=$(mktemp); Xvfb -displayfd 3 -screen 0 1920x1080x24 -nolisten tcp 3>$f &` picks a free display and writes its number to `$f` once it's ready; wait until `$f` isn't empty, `export DISPLAY=:$(cat $f)` in the shell that runs the program, and kill the server afterwards. Give each run a fresh `user_data_dir`: a profile from an earlier run holds a `cf_clearance` cookie, which skips the challenge.
- Build the scratch program as an example in a `git clone --shared` copy, never in the shared tree: an example that calls `tab.cloudflare()` can break the clippy runs of other sessions that build without the `cloudflare` feature.
- Read `document.title` with `tab.evaluate`, not with `Tab::title`, which asks the browser (`Target.getTargetInfo`), whose copy lags a navigation.
- A pass must end on the guarded page's title. A replacement document can be Cloudflare's "precursor_interstitial" page, or a fresh challenge after a rejected click.
- Keep runs few; about 20 runs on 2026-11-14 didn't make the IP's treatment worse.
