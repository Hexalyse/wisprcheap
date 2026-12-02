# WisprCheap sync server 0.2.3

- Update `url` to 2.5.9 for RUSTSEC-2026-0592 (stack overflow in `Url::origin()` on nested `blob:` URLs), and refresh dependencies within their semver ranges.
- Replace the unmaintained `chrono` and `chrono-tz` crates (RUSTSEC-2026-0543, RUSTSEC-2026-0555) with `jiff`. Time zone data stays bundled in the binary, every previously accepted time zone name remains valid, and client timestamps are still validated as strict RFC 3339 and stored as UTC with milliseconds.

The sync protocol and database formats remain compatible.

Docker image: `ghcr.io/hexalyse/wisprcheap-server:0.2.3` (amd64 and arm64).
