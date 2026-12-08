# `Ref` doc omits the `Pushed` arm

- **Site** — `lib/Quadlet.emet:Ref`, and the `Image` comment below it.
- **Missing knowledge** — `Ref` now has four arms. The comment still names two (`Tag`, `Digest`). A reader cannot learn from it that `Pushed` renders a `Registry.pushedTag` value, which golemd resolves to the version that CI pushed. The `Image` comment does not name `imageIn` or `imagePushed` as builders. This extends [0022](0022-quadlet-ref-doc-names-two-kinds.md).
- **Why code cannot carry it** — The arm is visible. The comment states a closed list, and the list is wrong.
- **Source** — `docs/adr/0062-a-webhook-pushes-an-image-version.md`, Decision: "The wire gains a pushed tag source".
