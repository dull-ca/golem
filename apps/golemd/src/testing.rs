use std::sync::Arc;

use scroll_format::{FleetKey, Secret};

use crate::config::{OnExhaustConfig, RetryConfig};
use crate::foreman::Foreman;
use crate::planroom::MemoryPlanRoom;
use crate::reconciler::Reconciler;
use crate::report::{GlyphLine, ReconcileReport};
use crate::secrets::Keyring;

pub const FLEET_KEY: &str = "00112233445566778899aabbccddeeff\
                             00112233445566778899aabbccddeeff\
                             ffeeddccbbaa99887766554433221100\
                             ffeeddccbbaa99887766554433221100";

pub fn fleet_keyring() -> Keyring {
    let key_dir = tempfile::tempdir().unwrap();
    let key_file = key_dir.path().join("fleet.key");
    std::fs::write(&key_file, FLEET_KEY).unwrap();
    Keyring::from_key_file(&key_file).unwrap()
}

pub fn sealed(token: &str) -> Secret {
    FleetKey::from_hex(FLEET_KEY)
        .unwrap()
        .seal(token.as_bytes())
        .unwrap()
}

pub fn foreman_over<R: Reconciler + 'static>(room: Arc<MemoryPlanRoom>, reconciler: R) -> Foreman {
    Foreman::new("h1".into(), Box::new(room), Box::new(reconciler)).with_retry_config(RetryConfig {
        max_attempts: 2,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Rollback,
        ..Default::default()
    })
}

pub fn lines<'a, 'k>(
    report: &'a ReconcileReport,
    glyph_key: &'k str,
) -> impl Iterator<Item = &'a GlyphLine> + use<'a, 'k> {
    report
        .units
        .iter()
        .flat_map(|u| u.glyphs.iter())
        .filter(move |g| g.glyph_key == glyph_key)
}

pub fn line<'a>(report: &'a ReconcileReport, glyph_key: &str) -> &'a GlyphLine {
    lines(report, glyph_key)
        .next()
        .unwrap_or_else(|| panic!("no report line for {glyph_key}"))
}
