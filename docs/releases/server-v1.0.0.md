# WisprCheap sync server 1.0.0

First stable release: the server has been in daily use for a while, and its version now says so.

- **Reports computed on the server.** New `/v1/report`, `/v1/history` and `/v1/history/known` endpoints give the desktop app (1.10.0+) the totals of a period and device, and only the latest recordings, instead of the whole history. Texts stay end-to-end encrypted.
- **Failed transcriptions cost nothing** in the statistics. Existing entries are corrected during the upgrade.
- **Daily backups** (`WCS_BACKUP_DAILY=1`) are made at startup when the latest one is more than a day old, so restarts no longer postpone them.

The sync protocol remains compatible with older apps. The database is upgraded at the first start: make a backup before, as older servers don't know the new format.

Docker image: `ghcr.io/hexalyse/wisprcheap-server:1.0.0` (amd64 and arm64).
