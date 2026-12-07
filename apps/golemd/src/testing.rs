use std::sync::Arc;

use crate::config::{OnExhaustConfig, RetryConfig};
use crate::foreman::Foreman;
use crate::planroom::MemoryPlanRoom;
use crate::reconciler::Reconciler;
use crate::report::{GlyphLine, ReconcileReport};

pub fn foreman_over<R: Reconciler + 'static>(room: Arc<MemoryPlanRoom>, reconciler: R) -> Foreman {
    Foreman::new("h1".into(), Box::new(room), Box::new(reconciler)).with_retry_config(RetryConfig {
        max_attempts: 2,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Rollback,
        ..Default::default()
    })
}

pub fn lines<'a>(
    report: &'a ReconcileReport,
    glyph_key: &'a str,
) -> impl Iterator<Item = &'a GlyphLine> {
    report
        .units
        .iter()
        .flat_map(|u| u.glyphs.iter())
        .filter(move |g| g.glyph_key == glyph_key)
}

pub fn line<'a>(report: &'a ReconcileReport, glyph_key: &str) -> &'a GlyphLine {
    report
        .units
        .iter()
        .flat_map(|u| u.glyphs.iter())
        .find(|g| g.glyph_key == glyph_key)
        .unwrap_or_else(|| panic!("no report line for {glyph_key}"))
}
