# `router` merge order is load-bearing

- **Site** — `apps/golemd/src/http.rs:router`.
- **Missing knowledge** — The push router is merged after the gate layer on purpose. An axum layer applies only to the routes added before it. If the merge moves before the layer, the push route needs the fleet token and CI pushes fail with `401`.
- **Why code cannot carry it** — The axum rule is not visible at the call site. The test `the_push_route_needs_no_fleet_token_but_every_other_route_still_does` guards the order, but a reader of `router` does not see the test.
- **Source** — `docs/adr/0062-a-webhook-pushes-an-image-version.md`, Decision and Consequences: "The fleet token is never valid on the push route".
