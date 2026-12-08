# `Ref` doc describes two ref kinds

- **Site** — `lib/Quadlet.emet:Ref`, and the `Image` comment below it.
- **Missing knowledge** — The `Ref` comment names only `Tag` and `Digest`, and says `imageLine` renders "the two". `Range` is a third arm. Its `Image=` line holds a `Registry.latestTag` value, which golemd resolves on the host. The `Image` comment says an image is built by `image`, `imageAt`, or `imageRef`, and omits `imageIn`.
- **Why code cannot carry it** — The arm `Range String` is visible. The comment states a closed list, and the list is now wrong.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Decision.
