# `Scroll.poll_secs` has no doc, and the encoding note omits it

- **Site** — `libs/scroll-format/src/scroll.rs:Scroll` (the `poll_secs` field and the `NOTE` on field order).
- **Missing knowledge** — A leaf takes the nearest `poll_secs` on its path, the same rule as `policy`. `None` means golemd never polls the unit. The minimum is 60 seconds, and emet enforces it, not this type. The field changed the v6 encoding before v6 was released, so the format version did not change. The `NOTE` lists each field that moved the format version and does not list this one.
- **Why code cannot carry it** — `Option<u64>` cannot show the unit (seconds), the minimum, or the inheritance rule. The sibling field `notifies` has a doc that explains its union rule, so a reader can think `poll_secs` follows the same rule.
- **Source** — `docs/adr/0061-a-per-service-poll-reconciles-on-a-schedule.md`, Decision and Consequences.
