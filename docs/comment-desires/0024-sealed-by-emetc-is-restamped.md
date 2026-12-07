# `SEALED_BY_EMETC` is no longer byte-for-byte emetc output

- **Site** — `apps/golemd/tests/secrets.rs:SEALED_BY_EMETC`.
- **Missing knowledge** — The doc says the bytes are a real `emetc` output, "byte for byte". They are a v5 `emetc` output with the first byte changed from `5` to `6`. That is valid only because v6 encodes a `Text` without a `Resolve` chunk the same as v5. A reader who regenerates the fixture, or who bumps the version again, does not learn this.
- **Why code cannot carry it** — The byte array does not show where it came from or that one byte was edited by hand.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Consequences.
