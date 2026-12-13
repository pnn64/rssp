use std::time::Duration;

#[link(wasm_import_module = "rssp")]
unsafe extern "C" {
    fn now_ms() -> f64;
}

pub(super) struct Instant(Duration);

impl Instant {
    pub(super) fn now() -> Self {
        // SAFETY: the browser supplies a no-argument DOMHighResTimeStamp clock.
        let ms = unsafe { now_ms() };
        Self(
            Duration::from_millis(ms as u64)
                + Duration::from_nanos((ms.fract() * 1e6).round() as u64),
        )
    }

    pub(super) fn elapsed(&self) -> Duration {
        Self::now().0.saturating_sub(self.0)
    }
}
