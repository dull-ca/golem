# `imagePushed` has no doc

- **Site** — `lib/Quadlet.emet:imagePushed`.
- **Missing knowledge** — Its siblings `image` and `imageAt` have a doc; `imagePushed` has none. A reader cannot learn that the token must be a `Secretspec.get` value (a plain string is a compile error), and that the hook is the `<hook>` path segment of `POST /hooks/<hook>`.
- **Why code cannot carry it** — The signature is five `String` arguments. The parameter names `hook` and `token` do not show the sealed-secret rule or the URL.
- **Source** — `docs/adr/0062-a-webhook-pushes-an-image-version.md`, Decision; `sites/website/src/content/docs/guides/deploy-by-push.mdx`.
