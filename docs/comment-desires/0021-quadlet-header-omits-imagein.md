# `Quadlet.emet` header names three ways to name an image

- **Site** — `lib/Quadlet.emet` (the module header comment).
- **Missing knowledge** — The header says there are three ways to name an image: `image`, `imageAt`, and `imageRef`. There are now four. `imageIn` names a semver range, and golemd picks the tag on the host. A reader of the header does not learn that one constructor gives a value that is not known at compile time.
- **Why code cannot carry it** — The export list shows `imageIn`. It cannot say that the tag comes from the registry at apply time. The header now gives a wrong count.
- **Source** — `docs/adr/0060-image-versions-are-resolved-by-golemd.md`, Decision.
