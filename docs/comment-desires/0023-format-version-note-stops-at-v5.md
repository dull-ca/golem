# `FORMAT_VERSION` note explains up to v5

- **Site** — `libs/scroll-format/src/manifest.rs:FORMAT_VERSION` (the NOTE above the constant).
- **Missing knowledge** — The value is `6`. The NOTE starts "`5` because ADR 0047…" and has no entry for v6. v6 appends the `Resolve HostValue` chunk variant. Content ids of existing glyphs do not move, because a `Text` without a `Resolve` chunk encodes as before. The first v6 apply is therefore a Noop pass, not a Replace storm.
- **Why code cannot carry it** — The constant shows only the number. Why the number moved, and whether content ids moved, is history that the code cannot show.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Consequences.
