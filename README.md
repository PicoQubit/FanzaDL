# FanzaDL

```
  _____                    ____  _
 |  ___|_ _ _ __  ______ _|  _ \| |
 | |_ / _` | '_ \|_  / `_ | | | | |
 |  _| (_| | | | |/ / (_| | |_| | |___
 |_|  \__,_|_| |_/___\__,_|____/|_____|
```

CLI + interactive TUI for browsing your purchased DMM library and downloading/streaming it: DASH streams with ClearKey keys and `.dcv`→`.mp4` downloads via the Web GraphQL API, plus `.wsdcf` streams/downloads via the VR app APIs. Running `fanzadl` with no arguments in a terminal opens the TUI.

## Quick start

```sh
fanzadl                          # interactive TUI (no arguments; terminal only)
fanzadl auth login               # log in once (prompted for email/password)
fanzadl library list             # see what you own
fanzadl web download get crnx00159 -o ~/Videos
fanzadl web stream get crnx00159 # stream link + keys
```

## Guide

**Auth.** `auth login|status|refresh|logout`. Login (flags `-e/--email` alias `--username`, `-p/--password`, or env `FANZADL_EMAIL`/`FANZADL_PASSWORD`; omit the password in a terminal to get a masked prompt) stores a ~14-day session in `auth.json` under the OS app-data dir + `FanzaDL/` (`~/.local/share/FanzaDL/` on Linux), created `0600` on Unix. Override with `--data-dir`/`FANZADL_DATA_DIR`. Expired tokens refresh automatically (Level-2 exchange, then full refresh); a notice goes to stderr. `auth refresh` forces both levels + a new session id; `auth logout` deletes `auth.json`.

**Library.** `library list [-t all|vr|2d] [--all] [--limit N] [--page N] [--order new|old]` (defaults: first page of 10, or 100/page with `--all`, where `--page` is ignored). `library get <CONTENT_ID> [-t …]` shows runtime/resolutions/parts/sizes; `-t all` auto-detects VR then 2D.

**Download (Web API, the common case).** `web download get <ID>` downloads the encrypted `.dcv`, fetches ClearKey keys from the matching stream, and decrypts on the fly to `.mp4`:

```sh
fanzadl web download get crnx00159 -p 1,3-5 -q 4k -o ~/Videos
fanzadl web download get juvr00217 -t vr -q lowest
fanzadl web download batch crnx00159,juvr00217 -o ~/Videos   # comma- and/or space-separated
fanzadl web download batch --all --skip-existing            # whole library, resumable
```

Key flags: `-p/--parts` (default `*` = all), `-q/--quality` (default `highest`), `-t/--type`, `-d/--device`, `-o/--output-dir` (default `.`), `--keep-dcv` (also keep the encrypted `.dcv`), `--skip-existing` (skip parts whose non-empty output exists). Output is named from the server's filename, else `{content_id}[_partN].dcv` → same name as `.mp4`, written via a `.part` temp file renamed on success.

**Streams.** `web stream get|batch` prints authenticated DASH URLs plus tab-separated `KID:KEY` pairs (treat both as secrets; they expire). Modes: plain (default), `--csv` (`content,part,url,keys`), `--json` (structured, incl. `keys_error`). Stream-only options: `-d/--device`, `--audio-codec aac|ac_3`, `--video-codec avc|vp9`, `--bpc 8|10`; web stream quality also accepts `auto`.

**VR (.wsdcf).** `vr stream get|batch` mirrors web stream (qualities `8k,high,normal,lite`; CSV has no keys column). `vr download get|batch` is VR-only and decrypts `.wsdcf`→`.mp4`. Local files: `vr download info FILE`, `vr download decrypt FILE [-k KEY] [-o DIR]`: key is base64 `<KeyValue>`, 32-char hex, or omitted to auto-fetch via Rights-Issuer; output defaults to the input's directory.

**Interactive TUI.** No subcommand in a terminal opens menus (Library / Web / VR / Auth). Type to filter; `Esc` cancels a step or goes back, `Ctrl+C` quits. Without a TTY, bare `fanzadl` errors, so scripts must pass a subcommand.

## Automation (CLI)

Global flags (valid before *or* after the subcommand): `--data-dir <DIR>` (`FANZADL_DATA_DIR`), `--json`, `-h/--help`, `-V/--version`.

```text
library list|get        auth login|status|refresh|logout
web   stream get|batch  web   download get|batch
vr    stream get|batch  vr    download get|batch|info|decrypt
```

- **Parts:** `-p` takes `*`/empty (all), `1`, `1-3`, `1,3-5`; whitespace allowed, duplicates removed.
- **Batch IDs:** comma/space separated, deduplicated in order. `--all`, or a *single* argument `*`/`all`, selects the whole library (filtered by `-t`). No IDs and no `--all` is an error.
- **Quality:** `highest`/`lowest` (aliases `max`/`best`, `min`/`worst`) or a specific name, validated against the video's available list (the error enumerates it). Web download has no `auto`; web stream does. `-d/--device` accepts `PLAY_DEVICE_PC_VR` or short `pcVR` (defaults: PC for 2D, PC_VR for VR).
- **Streams:** stdout = payload (JSON/URLs/CSV); stderr = spinners, warnings, refresh notices, so stdout is safe to pipe in every mode.
- **Exit codes:** single-item failures exit non-zero with *no* JSON. Batch commands print their JSON (`{"items":[…],"errors":[…]}`) first, continue past per-item failures, then exit non-zero if any item failed.
- **Particularities:** `--json`+`--csv` is an error (enforced by both clap and a runtime check, since a leading global `--json` escapes clap). `--skip-existing` still fetches a signed URL first, skips only non-empty outputs, and with `--keep-dcv` requires *both* files. Web-download decryption failures are non-fatal: the `.dcv` is kept and the reason is in `decryption.decrypt_error`. Empty `--all` batches print an empty JSON batch / CSV header / nothing (streams) or `No (VR )?videos selected.` (downloads), exit 0. Passwords aren't trimmed; an empty `-k ''` auto-fetches the key. In a TTY, `info`/`decrypt` without a file prompt (even with `--json`); headless they error.

## FAQ

**Not logged in / session expired?** Run `fanzadl auth login`. Refresh is automatic, but a dead refresh token means logging in again; `auth status` shows what's stored where.

**HTTP 404 on downloads?** DMM's servers reject VPN connections that way, so disconnect the VPN and retry.

**“Quality … not available”?** Names are per-video; the error lists what's available. Use `-q highest`/`lowest` if unsure.

**Video not found?** It must be purchased. Check `library list --all` for the exact ID, and try `-t vr`/`-t 2d` explicitly.

**Got an encrypted** `.dcv` **instead of** `.mp4`**?** No ClearKey stream covered its KIDs (or decryption failed), so the file is kept on purpose; see `decrypt_error` in `--json` output. Re-running with `--keep-dcv` keeps it even on success.

**Stream link stopped working?** URLs are authenticated and short-lived, so fetch a fresh one; don't share URLs or `KID:KEY` pairs.

## Development

`cargo build --release`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`. CI (`.github/workflows/ci.yml`) runs fmt/clippy/test on Linux/Windows/macOS; pushing a `vX.Y.Z` tag matching `Cargo.toml` runs the release workflow (5 platform binaries + `sha256sums.txt`).
