# A held row decides the rebuilt glyph, even when later rows follow it

- **Site** — `apps/golemd/src/projection.rs:fold_glyph` and `is_held`, used by both `project` (the progress view) and `rebuild_report`.
- **Missing knowledge** — `hold_unit` writes a `Held` `Failed` row for each op. After that, it may start a down service, which writes `Converge` rows for the same glyph. Those rows can end `Done` or `Failed`. The live held report ignores the converge result. It shows every op as failed, with the hold reason, class `retryable` and the op's own action. So `fold_glyph` lets the `Held` row decide the state, the action and the failure. The folded last row does not decide them. The progress view and the rebuilt report then agree with the live report.
- **Why code cannot carry it** — `fold_glyph` and `is_held` name what they do. It does not say why a held row wins over rows written after it.
- **Source** — `.superpowers/sdd/2026-12-07-review-fixes/task-2-report.md` (Round 1) for `feat/image-version-ranges`.
