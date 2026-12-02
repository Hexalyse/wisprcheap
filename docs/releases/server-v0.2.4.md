# WisprCheap sync server 0.2.4

- Add built-in cost estimates for ElevenLabs **Scribe v3** (`scribe_v3` at `$0.20/h`, plus the keyterms surcharge) in the shared pricing table used for dashboard statistics.
- Add `transcription.elevenlabs.numbersFormat` and `transcription.elevenlabs.secondaryLanguages` to the synced profile schema.

The sync protocol and database formats remain compatible.

Docker image: `ghcr.io/hexalyse/wisprcheap-server:0.2.4` (amd64 and arm64).
