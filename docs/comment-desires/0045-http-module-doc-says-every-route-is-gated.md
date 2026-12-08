# `http.rs` module doc says every route is gated

- **Site** — `apps/golemd/src/http.rs` module doc.
- **Missing knowledge** — The doc says every route sits behind one bearer check. `POST /pushes/:hook` does not. It takes the hook token, and the fleet token is never valid on it. The doc also does not list the route.
- **Why code cannot carry it** — The module doc is the only overview of the HTTP security model. The exemption is visible only as a router merge.
- **Source** — `docs/adr/0062-a-webhook-pushes-an-image-version.md`, Decision: "golemd serves one narrow route on its existing loopback listener".
