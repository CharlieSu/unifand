use crate::signals::{SignalKind, ThrottleCounters, ThrottleFlags};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct State {
    temps: BTreeMap<&'static str, f64>,
    duty: BTreeMap<u8, u8>,
    rpm: BTreeMap<u8, u16>,
    degraded: bool,
    fallback_active: bool,
    hub_present: bool,
    hid_errors_write: u64,
    hid_errors_read: u64,
    rgb_errors: u64,
    led_state: u8,
    last_tick: u64,

    // Multi-signal fusion (Wave 5). Keyed by SignalKind::as_str().
    // `signal_values`, `signal_candidate_duty` and `control_signal` are
    // replaced wholesale each fusion tick by `set_fusion_frame`, so they
    // describe the LATEST tick only: a signal that goes away stops emitting
    // rather than freezing at its last value. (`temps` above is still
    // insert-only -- legacy behavior, deliberately left alone.)
    signal_values: BTreeMap<&'static str, (f64, &'static str)>,
    signal_candidate_duty: BTreeMap<&'static str, u8>,
    control_signal: Option<&'static str>,
    gpu_power_limit_w: Option<f64>,
    throttle: Option<ThrottleFlags>,
    throttle_counters: ThrottleCounters,
    throttle_floor_active: bool,
    signal_errors: BTreeMap<&'static str, u64>,

    // Fan self-test. Populated only on settled full-tilt observations /
    // while the feature is enabled, so both render conditionally (absent
    // until first set), matching the `signal_values` precedent above.
    full_rpm: BTreeMap<u8, (u16, u64)>,
    selftest_running: Option<bool>,
}

pub struct Metrics {
    state: Mutex<State>,
    /// Fixed for the process lifetime; used by the /healthz staleness check.
    poll_interval_secs: u64,
}

/// Current Unix time in whole seconds. Clamped to 0 on a pre-1970 clock
/// (never in practice, but keeps this infallible for callers).
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Pure threshold logic behind `/healthz`: healthy iff the last completed
/// tick is no more than `3 * poll_secs` old. `last_tick` is seeded to
/// process-start time at construction, so this also grants a startup grace
/// window before the first real tick completes.
pub fn healthz_ok(now_secs: u64, last_tick_secs: u64, poll_secs: u64) -> bool {
    now_secs.saturating_sub(last_tick_secs) <= 3 * poll_secs
}

impl Metrics {
    pub fn new(poll_interval_secs: u64) -> Arc<Metrics> {
        Arc::new(Metrics {
            state: Mutex::new(State {
                // Seed to "now" so /healthz reads healthy from process start
                // through the first 3x poll grace window, even before the
                // control loop (or the hub-wait retry loop) completes a tick.
                last_tick: now_unix_secs(),
                ..State::default()
            }),
            poll_interval_secs,
        })
    }

    /// Lock the state mutex, recovering from poisoning instead of propagating
    /// it. A panic on the metrics-serving thread while holding this lock
    /// (there is no realistic path for one today, but the *next* accessor on
    /// the control loop must never die because of it) must not cascade into
    /// killing fan control — the state is plain POD gauges/counters, so a
    /// torn update is harmless to recover from.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_temp(&self, source: &'static str, v: f64) {
        self.state().temps.insert(source, v);
    }
    pub fn set_duty(&self, ch: u8, v: u8) {
        self.state().duty.insert(ch, v);
    }
    pub fn set_rpm(&self, ch: u8, v: u16) {
        self.state().rpm.insert(ch, v);
    }
    pub fn set_degraded(&self, v: bool) {
        self.state().degraded = v;
    }
    pub fn set_fallback_active(&self, v: bool) {
        self.state().fallback_active = v;
    }
    pub fn set_hub_present(&self, v: bool) {
        self.state().hub_present = v;
    }
    pub fn inc_hid_errors_write(&self) {
        self.state().hid_errors_write += 1;
    }
    pub fn inc_hid_errors_read(&self) {
        self.state().hid_errors_read += 1;
    }
    pub fn inc_rgb_errors(&self) {
        self.state().rgb_errors += 1;
    }
    pub fn set_led_state(&self, v: u8) {
        self.state().led_state = v;
    }
    /// Set at the end of every control-loop tick (and, while waiting for the
    /// hub at startup, refreshed on that retry cadence too) so `/healthz`
    /// reflects real progress rather than a wedged loop.
    pub fn set_last_tick(&self, unix_secs: u64) {
        self.state().last_tick = unix_secs;
    }

    /// Publishes this tick's entire fusion view in one atomic update:
    /// conditioned signal values, per-signal candidate duties, and the
    /// winning signal. Both arrays are indexed by `SignalKind::idx()`,
    /// matching `signals::Conditioned::values` and `signals::Fusion`.
    ///
    /// REPLACES rather than merges, and that is the whole point. A signal
    /// that was present on an earlier tick but is absent now leaves no
    /// stale series behind, and `winner: None` — a floor-only tick, or
    /// total signal loss — clears the one-hot instead of leaving the
    /// previous winner reading 1, which is exactly the degraded condition
    /// where someone is staring at the dashboard. Taking all three together
    /// in one call makes that structural: there is no ordering of separate
    /// setters a caller can get wrong, and no torn frame is observable to a
    /// concurrent scrape.
    ///
    /// The one-hot renders across every signal with a candidate duty in
    /// THIS frame, rather than as one info-series whose label value
    /// changes, which would strand a timeseries per hand-off.
    pub fn set_fusion_frame(
        &self,
        values: &[Option<f64>; 5],
        candidate_duties: &[Option<u8>; 5],
        winner: Option<SignalKind>,
    ) {
        let mut s = self.state();
        s.signal_values.clear();
        s.signal_candidate_duty.clear();
        for &kind in SignalKind::ALL.iter() {
            if let Some(v) = values[kind.idx()] {
                s.signal_values.insert(kind.as_str(), (v, kind.unit()));
            }
            if let Some(d) = candidate_duties[kind.idx()] {
                s.signal_candidate_duty.insert(kind.as_str(), d);
            }
        }
        s.control_signal = winner.map(|w| w.as_str());
    }
    /// Enforced GPU power limit, when known. Enables percent-of-limit
    /// dashboards regardless of which unit the power curve itself uses.
    pub fn set_gpu_power_limit_watts(&self, v: f64) {
        self.state().gpu_power_limit_w = Some(v);
    }
    /// Snapshot of NVML throttle-reason bits for this tick.
    pub fn set_throttle(&self, flags: ThrottleFlags) {
        self.state().throttle = Some(flags);
    }
    /// NVML's cumulative time-throttled counters. A counter the card does not
    /// report, or that could not be read this tick, emits no series.
    pub fn set_throttle_counters(&self, c: ThrottleCounters) {
        self.state().throttle_counters = c;
    }
    /// 1 while the throttle floor is raising the applied duty above what the
    /// fused signals alone would command (including its hold window).
    pub fn set_throttle_floor_active(&self, v: bool) {
        self.state().throttle_floor_active = v;
    }
    /// A REAL read failure for this signal (not `NotSupported`, which means
    /// the signal is simply absent from this card/driver).
    pub fn inc_signal_error(&self, signal: SignalKind) {
        *self
            .state()
            .signal_errors
            .entry(signal.as_str())
            .or_insert(0) += 1;
    }
    /// A REAL failure reading NVML's throttle-reason bits. Deliberately not
    /// a `SignalKind`: throttle drives the duty floor and the alarm ladder's
    /// near-limit rung, not a fusion curve. It still needs a counter, because
    /// on a config whose only other signal is `gpu_temp` (which has no error
    /// counter of its own) a persistently failing throttle read would
    /// silently disable both safety behaviors with nothing observable above
    /// `log::debug!`.
    pub fn inc_throttle_error(&self) {
        *self.state().signal_errors.entry("throttle").or_insert(0) += 1;
    }

    /// RPM last measured with this channel settled at 100% duty, with the
    /// Unix time of that measurement. Insert-only: a channel that stops
    /// being measured keeps its last full-tilt reading on display.
    pub fn set_full_rpm(&self, ch: u8, rpm: u16, unix_secs: u64) {
        self.state().full_rpm.insert(ch, (rpm, unix_secs));
    }
    /// 1 while a self-test sweep is holding fans at 100%. Rendered only
    /// once set — its presence tells alert rules `[selftest]` is enabled.
    pub fn set_selftest_running(&self, v: bool) {
        self.state().selftest_running = Some(v);
    }

    fn healthz(&self) -> bool {
        let last_tick = self.state().last_tick;
        healthz_ok(now_unix_secs(), last_tick, self.poll_interval_secs)
    }

    pub fn render(&self) -> String {
        let s = self.state();
        let mut out = String::new();
        out.push_str("# HELP unifand_temp_celsius Sensor and control temperatures.\n# TYPE unifand_temp_celsius gauge\n");
        for (src, v) in &s.temps {
            out.push_str(&format!(
                "unifand_temp_celsius{{source=\"{}\"}} {}\n",
                src, v
            ));
        }
        out.push_str("# HELP unifand_duty_percent Last duty written per channel.\n# TYPE unifand_duty_percent gauge\n");
        for (ch, v) in &s.duty {
            out.push_str(&format!(
                "unifand_duty_percent{{channel=\"{}\"}} {}\n",
                ch, v
            ));
        }
        out.push_str(
            "# HELP unifand_fan_rpm Fan speed per channel.\n# TYPE unifand_fan_rpm gauge\n",
        );
        for (ch, v) in &s.rpm {
            out.push_str(&format!("unifand_fan_rpm{{channel=\"{}\"}} {}\n", ch, v));
        }
        if !s.full_rpm.is_empty() {
            out.push_str(
                "# HELP unifand_full_rpm Fan speed last measured with the channel settled at 100% duty.\n# TYPE unifand_full_rpm gauge\n",
            );
            for (ch, (rpm, _)) in &s.full_rpm {
                out.push_str(&format!("unifand_full_rpm{{channel=\"{}\"}} {}\n", ch, rpm));
            }
            out.push_str(
                "# HELP unifand_full_rpm_timestamp_seconds Unix time of the unifand_full_rpm measurement.\n# TYPE unifand_full_rpm_timestamp_seconds gauge\n",
            );
            for (ch, (_, ts)) in &s.full_rpm {
                out.push_str(&format!(
                    "unifand_full_rpm_timestamp_seconds{{channel=\"{}\"}} {}\n",
                    ch, ts
                ));
            }
        }
        if let Some(running) = s.selftest_running {
            out.push_str(
                "# HELP unifand_selftest_running 1 while a self-test sweep is holding fans at 100%. Present only when [selftest] is enabled.\n# TYPE unifand_selftest_running gauge\n",
            );
            out.push_str(&format!(
                "unifand_selftest_running {}\n",
                if running { 1 } else { 0 }
            ));
        }
        out.push_str("# HELP unifand_degraded 1 when GPU sensor unavailable.\n# TYPE unifand_degraded gauge\n");
        out.push_str(&format!(
            "unifand_degraded {}\n",
            if s.degraded { 1 } else { 0 }
        ));
        out.push_str("# HELP unifand_fallback_active 1 when all sensors are lost and fallback_duty is being forced.\n# TYPE unifand_fallback_active gauge\n");
        out.push_str(&format!(
            "unifand_fallback_active {}\n",
            if s.fallback_active { 1 } else { 0 }
        ));
        out.push_str("# HELP unifand_hub_present 1 when the SL V2 hub is currently open and initialized.\n# TYPE unifand_hub_present gauge\n");
        out.push_str(&format!(
            "unifand_hub_present {}\n",
            if s.hub_present { 1 } else { 0 }
        ));
        out.push_str("# HELP unifand_hid_errors_total HID write/read failures, by kind.\n# TYPE unifand_hid_errors_total counter\n");
        out.push_str(&format!(
            "unifand_hid_errors_total{{kind=\"write\"}} {}\n",
            s.hid_errors_write
        ));
        out.push_str(&format!(
            "unifand_hid_errors_total{{kind=\"read\"}} {}\n",
            s.hid_errors_read
        ));
        out.push_str("# HELP unifand_rgb_errors_total RGB write failures.\n# TYPE unifand_rgb_errors_total counter\n");
        out.push_str(&format!("unifand_rgb_errors_total {}\n", s.rgb_errors));
        out.push_str("# HELP unifand_led_state Alarm ladder state (0 normal, 1 sustained-hot, 2 near-limit, 3 fault).\n# TYPE unifand_led_state gauge\n");
        out.push_str(&format!("unifand_led_state {}\n", s.led_state));

        // --- Multi-signal fusion (Wave 5, strictly additive) ---
        // Absent signal => no series, matching `temps` above: these maps are
        // only ever populated for signals that are actually available.
        if !s.signal_values.is_empty() {
            out.push_str("# HELP unifand_signal_value Conditioned (smoothed) value of each available input signal.\n# TYPE unifand_signal_value gauge\n");
            for (signal, (v, unit)) in &s.signal_values {
                out.push_str(&format!(
                    "unifand_signal_value{{signal=\"{}\",unit=\"{}\"}} {}\n",
                    signal, unit, v
                ));
            }
        }
        if !s.signal_candidate_duty.is_empty() {
            out.push_str("# HELP unifand_signal_candidate_duty_percent Duty each available signal's curve commands this tick.\n# TYPE unifand_signal_candidate_duty_percent gauge\n");
            for (signal, duty) in &s.signal_candidate_duty {
                out.push_str(&format!(
                    "unifand_signal_candidate_duty_percent{{signal=\"{}\"}} {}\n",
                    signal, duty
                ));
            }
            out.push_str("# HELP unifand_control_signal One-hot: 1 for the signal driving the applied duty, 0 for other available signals.\n# TYPE unifand_control_signal gauge\n");
            for signal in s.signal_candidate_duty.keys() {
                let v = if s.control_signal == Some(*signal) {
                    1
                } else {
                    0
                };
                out.push_str(&format!(
                    "unifand_control_signal{{signal=\"{}\"}} {}\n",
                    signal, v
                ));
            }
        }
        if let Some(limit) = s.gpu_power_limit_w {
            out.push_str("# HELP unifand_gpu_power_limit_watts Enforced GPU power limit; enables percent-of-limit dashboards regardless of curve unit.\n# TYPE unifand_gpu_power_limit_watts gauge\n");
            out.push_str(&format!("unifand_gpu_power_limit_watts {}\n", limit));
        }
        if let Some(t) = &s.throttle {
            out.push_str("# HELP unifand_throttle_active NVML throttle reason currently asserted.\n# TYPE unifand_throttle_active gauge\n");
            for (reason, active) in [
                ("sw_thermal", t.sw_thermal),
                ("hw_thermal", t.hw_thermal),
                ("hw_power_brake", t.hw_power_brake),
                ("sw_power_cap", t.sw_power_cap),
            ] {
                out.push_str(&format!(
                    "unifand_throttle_active{{reason=\"{}\"}} {}\n",
                    reason,
                    if active { 1 } else { 0 }
                ));
            }
        }
        let c = &s.throttle_counters;
        let counters = [
            ("sw_thermal", c.sw_thermal_ns),
            ("hw_thermal", c.hw_thermal_ns),
            ("hw_power_brake", c.hw_power_brake_ns),
            ("sw_power_cap", c.sw_power_cap_ns),
        ];
        if counters.iter().any(|(_, ns)| ns.is_some()) {
            out.push_str("# HELP unifand_throttle_seconds_total Time the GPU has spent throttled since the driver loaded, by NVML reason.\n# TYPE unifand_throttle_seconds_total counter\n");
            for (reason, ns) in counters {
                if let Some(ns) = ns {
                    out.push_str(&format!(
                        "unifand_throttle_seconds_total{{reason=\"{}\"}} {}\n",
                        reason,
                        ns as f64 / 1e9
                    ));
                }
            }
        }
        out.push_str("# HELP unifand_throttle_floor_active 1 while the throttle floor is raising applied duty (including hold window).\n# TYPE unifand_throttle_floor_active gauge\n");
        out.push_str(&format!(
            "unifand_throttle_floor_active {}\n",
            if s.throttle_floor_active { 1 } else { 0 }
        ));
        if !s.signal_errors.is_empty() {
            out.push_str("# HELP unifand_signal_errors_total Real read failures per signal; NotSupported is not counted (it means the signal is absent).\n# TYPE unifand_signal_errors_total counter\n");
            for (signal, count) in &s.signal_errors {
                out.push_str(&format!(
                    "unifand_signal_errors_total{{signal=\"{}\"}} {}\n",
                    signal, count
                ));
            }
        }

        out.push_str("# HELP unifand_last_tick_timestamp_seconds Unix time the control loop last completed a tick (or startup hub-wait progress).\n# TYPE unifand_last_tick_timestamp_seconds gauge\n");
        out.push_str(&format!(
            "unifand_last_tick_timestamp_seconds {}\n",
            s.last_tick
        ));
        out.push_str(
            "# HELP unifand_build_info Build metadata, value is always 1.\n# TYPE unifand_build_info gauge\n",
        );
        out.push_str(&format!(
            "unifand_build_info{{version=\"{}\"}} 1\n",
            env!("CARGO_PKG_VERSION")
        ));
        out
    }
}

pub fn serve(m: Arc<Metrics>, listen: String) {
    std::thread::spawn(move || {
        let server = match tiny_http::Server::http(&listen) {
            Ok(s) => s,
            Err(e) => {
                log::error!(listen_addr:% = listen, error:% = e, event = "metrics_bind"; "metrics server failed to bind {}: {}", listen, e);
                return;
            }
        };
        log::info!(listen_addr:% = listen, event = "metrics_listen"; "metrics listening on {}", listen);
        for req in server.incoming_requests() {
            if req.url() == "/healthz" {
                let (code, body) = if m.healthz() {
                    (200, "ok\n")
                } else {
                    (500, "stale\n")
                };
                let resp = tiny_http::Response::from_string(body)
                    .with_status_code(tiny_http::StatusCode(code));
                let _ = req.respond(resp);
                continue;
            }
            let body = m.render();
            let resp = tiny_http::Response::from_string(body).with_header(
                tiny_http::Header::from_bytes(
                    &b"Content-Type"[..],
                    &b"text/plain; version=0.0.4"[..],
                )
                .unwrap(),
            );
            let _ = req.respond(resp);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m() -> Arc<Metrics> {
        Metrics::new(5)
    }

    /// Builds a `set_fusion_frame` argument pair from sparse lists, so a
    /// test reads as "these signals were present on this tick" rather than
    /// as five-slot array literals.
    fn frame(
        values: &[(SignalKind, f64)],
        candidates: &[(SignalKind, u8)],
    ) -> ([Option<f64>; 5], [Option<u8>; 5]) {
        let mut v: [Option<f64>; 5] = [None; 5];
        let mut c: [Option<u8>; 5] = [None; 5];
        for &(k, x) in values {
            v[k.idx()] = Some(x);
        }
        for &(k, d) in candidates {
            c[k.idx()] = Some(d);
        }
        (v, c)
    }

    #[test]
    fn renders_prometheus_text() {
        let m = m();
        m.set_temp("gpu", 71.0);
        m.set_temp("control", 71.0);
        m.set_duty(1, 65);
        m.set_rpm(1, 1350);
        m.set_degraded(false);
        m.inc_hid_errors_write();
        m.inc_hid_errors_write();
        m.inc_hid_errors_read();
        let out = m.render();
        assert!(out.contains("# TYPE unifand_temp_celsius gauge"));
        assert!(out.contains("unifand_temp_celsius{source=\"gpu\"} 71"));
        assert!(out.contains("unifand_duty_percent{channel=\"1\"} 65"));
        assert!(out.contains("unifand_fan_rpm{channel=\"1\"} 1350"));
        assert!(out.contains("unifand_degraded 0"));
        assert!(out.contains("unifand_hid_errors_total{kind=\"write\"} 2"));
        assert!(out.contains("unifand_hid_errors_total{kind=\"read\"} 1"));
    }

    #[test]
    fn degraded_flag_renders_one() {
        let m = m();
        m.set_degraded(true);
        assert!(m.render().contains("unifand_degraded 1"));
    }

    #[test]
    fn fallback_active_renders() {
        let m = m();
        assert!(m.render().contains("unifand_fallback_active 0"));
        m.set_fallback_active(true);
        let out = m.render();
        assert!(out.contains("# TYPE unifand_fallback_active gauge"));
        assert!(out.contains("unifand_fallback_active 1"));
    }

    #[test]
    fn hub_present_renders() {
        let m = m();
        assert!(m.render().contains("unifand_hub_present 0"));
        m.set_hub_present(true);
        assert!(m.render().contains("unifand_hub_present 1"));
    }

    #[test]
    fn build_info_renders_crate_version() {
        let out = m().render();
        assert!(out.contains("# TYPE unifand_build_info gauge"));
        assert!(out.contains(&format!(
            "unifand_build_info{{version=\"{}\"}} 1",
            env!("CARGO_PKG_VERSION")
        )));
    }

    #[test]
    fn last_tick_seeded_near_process_start_and_settable() {
        let m = m();
        let seeded = now_unix_secs();
        let out = m.render();
        assert!(out.contains("# TYPE unifand_last_tick_timestamp_seconds gauge"));
        // Seeded value must be close to "now" (within a couple seconds of
        // test execution), not zero.
        let line = out
            .lines()
            .find(|l| l.starts_with("unifand_last_tick_timestamp_seconds "))
            .unwrap();
        let v: u64 = line
            .strip_prefix("unifand_last_tick_timestamp_seconds ")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(v.abs_diff(seeded) <= 2);

        m.set_last_tick(1_000);
        assert!(m
            .render()
            .contains("unifand_last_tick_timestamp_seconds 1000"));
    }

    #[test]
    fn rgb_errors_counter_renders() {
        let m = m();
        m.inc_rgb_errors();
        let out = m.render();
        assert!(out.contains("# TYPE unifand_rgb_errors_total counter"));
        assert!(out.contains("unifand_rgb_errors_total 1"));
    }

    #[test]
    fn led_state_renders() {
        let m = m();
        m.set_led_state(2);
        let out = m.render();
        assert!(out.contains(
            "# HELP unifand_led_state Alarm ladder state (0 normal, 1 sustained-hot, 2 near-limit, 3 fault)."
        ));
        assert!(out.contains("# TYPE unifand_led_state gauge"));
        assert!(out.contains("unifand_led_state 2"));
    }

    #[test]
    fn healthz_ok_within_3x_poll_interval() {
        assert!(healthz_ok(100, 100, 5)); // exactly now
        assert!(healthz_ok(115, 100, 5)); // exactly at the 3x boundary
        assert!(!healthz_ok(116, 100, 5)); // one second past
    }

    #[test]
    fn healthz_ok_handles_clock_seed_before_now() {
        // last_tick in the future (clock skew) must not panic (saturating_sub).
        assert!(healthz_ok(100, 200, 5));
    }

    #[test]
    fn healthz_ok_zero_poll_interval_requires_exact_match() {
        assert!(healthz_ok(100, 100, 0));
        assert!(!healthz_ok(101, 100, 0));
    }

    #[test]
    fn signal_value_renders_with_unit_label() {
        let m = m();
        let (v, c) = frame(&[(SignalKind::GpuPower, 412.5)], &[]);
        m.set_fusion_frame(&v, &c, None);
        let out = m.render();
        assert!(out.contains("# HELP unifand_signal_value"));
        assert!(out.contains("# TYPE unifand_signal_value gauge"));
        assert!(out.contains("unifand_signal_value{signal=\"gpu_power\",unit=\"watts\"} 412.5"));
    }

    #[test]
    fn candidate_duty_renders_per_signal() {
        let m = m();
        let (v, c) = frame(
            &[],
            &[(SignalKind::GpuTemp, 55), (SignalKind::GpuPower, 80)],
        );
        m.set_fusion_frame(&v, &c, None);
        let out = m.render();
        assert!(out.contains("# TYPE unifand_signal_candidate_duty_percent gauge"));
        assert!(out.contains("unifand_signal_candidate_duty_percent{signal=\"gpu_temp\"} 55"));
        assert!(out.contains("unifand_signal_candidate_duty_percent{signal=\"gpu_power\"} 80"));
    }

    #[test]
    fn control_signal_is_one_hot() {
        let m = m();
        // Two available signals (both have a candidate duty); a third
        // (mem_temp) is never registered, i.e. unavailable this run.
        let (v, c) = frame(
            &[],
            &[(SignalKind::GpuPower, 80), (SignalKind::GpuTemp, 55)],
        );
        m.set_fusion_frame(&v, &c, Some(SignalKind::GpuPower));
        let out = m.render();
        assert!(out.contains("# TYPE unifand_control_signal gauge"));
        assert!(out.contains("unifand_control_signal{signal=\"gpu_power\"} 1"));
        assert!(out.contains("unifand_control_signal{signal=\"gpu_temp\"} 0"));
        assert!(!out.contains("signal=\"mem_temp\""));
    }

    #[test]
    fn absent_signal_emits_no_series() {
        let m = m();
        let (v, c) = frame(
            &[(SignalKind::GpuPower, 100.0)],
            &[(SignalKind::GpuPower, 60)],
        );
        m.set_fusion_frame(&v, &c, Some(SignalKind::GpuPower));
        let out = m.render();
        // mem_temp is never touched -> absent, not zero.
        assert!(!out.contains("signal=\"mem_temp\""));
    }

    #[test]
    fn throttle_counters_render_seconds_and_skip_absent_reasons() {
        let m = m();
        m.set_throttle_counters(ThrottleCounters {
            sw_thermal_ns: Some(0),
            sw_power_cap_ns: Some(2_239_419_456),
            ..Default::default()
        });
        let out = m.render();
        assert!(out.contains("# TYPE unifand_throttle_seconds_total counter"));
        assert!(out.contains("unifand_throttle_seconds_total{reason=\"sw_thermal\"} 0\n"));
        assert!(
            out.contains("unifand_throttle_seconds_total{reason=\"sw_power_cap\"} 2.239419456\n")
        );
        assert!(!out.contains("unifand_throttle_seconds_total{reason=\"hw_thermal\"}"));
    }

    #[test]
    fn throttle_metrics_render_all_four_reasons() {
        let m = m();
        m.set_throttle(ThrottleFlags {
            sw_thermal: true,
            hw_thermal: false,
            hw_power_brake: false,
            sw_power_cap: true,
        });
        let out = m.render();
        assert!(out.contains("# TYPE unifand_throttle_active gauge"));
        assert!(out.contains("unifand_throttle_active{reason=\"sw_thermal\"} 1"));
        assert!(out.contains("unifand_throttle_active{reason=\"hw_thermal\"} 0"));
        assert!(out.contains("unifand_throttle_active{reason=\"hw_power_brake\"} 0"));
        assert!(out.contains("unifand_throttle_active{reason=\"sw_power_cap\"} 1"));
    }

    #[test]
    fn no_winner_clears_the_one_hot_instead_of_latching_the_last_one() {
        // Regression: set_control_signal used to be call-gated on a Some
        // winner and never cleared, so a floor-only tick (throttle floor
        // drives duty, no curve candidate wins) kept reporting the PREVIOUS
        // winner as 1 -- in exactly the degraded state a reader cares about.
        let m = m();
        let (v, c) = frame(
            &[(SignalKind::GpuPower, 500.0)],
            &[(SignalKind::GpuPower, 90), (SignalKind::GpuTemp, 40)],
        );
        m.set_fusion_frame(&v, &c, Some(SignalKind::GpuPower));
        assert!(m
            .render()
            .contains("unifand_control_signal{signal=\"gpu_power\"} 1"));

        // Next tick: same candidates, but nothing won.
        m.set_fusion_frame(&v, &c, None);
        let out = m.render();
        assert!(
            out.contains("unifand_control_signal{signal=\"gpu_power\"} 0"),
            "stale winner still latched at 1:\n{out}"
        );
        assert!(out.contains("unifand_control_signal{signal=\"gpu_temp\"} 0"));
    }

    #[test]
    fn a_signal_that_disappears_stops_emitting_series() {
        // The frame REPLACES the previous tick's view; a signal present at
        // t0 and gone at t1 must not freeze at its last value.
        let m = m();
        let (v0, c0) = frame(
            &[(SignalKind::GpuPower, 412.5), (SignalKind::GpuTemp, 71.0)],
            &[(SignalKind::GpuPower, 80), (SignalKind::GpuTemp, 55)],
        );
        m.set_fusion_frame(&v0, &c0, Some(SignalKind::GpuPower));
        assert!(m.render().contains("signal=\"gpu_power\""));

        let (v1, c1) = frame(&[(SignalKind::GpuTemp, 71.0)], &[(SignalKind::GpuTemp, 55)]);
        m.set_fusion_frame(&v1, &c1, Some(SignalKind::GpuTemp));
        let out = m.render();
        assert!(
            !out.contains("signal=\"gpu_power\""),
            "gpu_power series survived its own disappearance:\n{out}"
        );
        assert!(out.contains("unifand_signal_value{signal=\"gpu_temp\",unit=\"celsius\"} 71"));
        assert!(out.contains("unifand_control_signal{signal=\"gpu_temp\"} 1"));
    }

    #[test]
    fn throttle_read_failures_count_under_their_own_label() {
        // Throttle has no SignalKind, but it gates the duty floor and the
        // alarm's near-limit rung, so a failing read must still be visible.
        let m = m();
        m.inc_throttle_error();
        m.inc_throttle_error();
        m.inc_signal_error(SignalKind::GpuPower);
        let out = m.render();
        assert!(out.contains("# TYPE unifand_signal_errors_total counter"));
        assert!(out.contains("unifand_signal_errors_total{signal=\"throttle\"} 2"));
        assert!(out.contains("unifand_signal_errors_total{signal=\"gpu_power\"} 1"));
    }

    #[test]
    fn legacy_render_is_unchanged_when_no_signals_registered() {
        let m = m();
        m.set_temp("gpu", 71.0);
        m.set_duty(1, 65);
        m.set_rpm(1, 1350);
        m.set_degraded(false);
        m.set_led_state(0);
        let out = m.render();
        // Cover every new family, not just the `unifand_signal_` prefix: three
        // of them (control_signal, gpu_power_limit_watts, throttle_active)
        // don't share it, so a prefix-only check would let an unconditionally
        // rendered one slip past a test whose name promises otherwise.
        for family in [
            "unifand_signal_value",
            "unifand_signal_candidate_duty_percent",
            "unifand_signal_errors_total",
            "unifand_control_signal",
            "unifand_gpu_power_limit_watts",
            "unifand_throttle_active",
            "unifand_throttle_seconds_total",
        ] {
            assert!(
                !out.contains(family),
                "legacy render must not emit {family}, got:\n{out}"
            );
        }
        // The one sanctioned addition: a single always-present scalar. Pinned
        // here so "strictly additive plus this one line" stays a deliberate,
        // reviewed choice rather than drift.
        assert!(out.contains("unifand_throttle_floor_active 0"));
    }

    #[test]
    fn full_rpm_and_selftest_series_absent_until_set() {
        let m = Metrics::new(5);
        let out = m.render();
        assert!(!out.contains("unifand_full_rpm"));
        assert!(!out.contains("unifand_selftest_running"));
    }

    #[test]
    fn full_rpm_renders_value_and_timestamp_per_channel() {
        let m = Metrics::new(5);
        m.set_full_rpm(1, 1995, 1_800_000_000);
        m.set_full_rpm(2, 1720, 1_800_000_005);
        let out = m.render();
        assert!(out.contains("# TYPE unifand_full_rpm gauge"));
        assert!(out.contains("unifand_full_rpm{channel=\"1\"} 1995\n"));
        assert!(out.contains("unifand_full_rpm{channel=\"2\"} 1720\n"));
        assert!(out.contains("# TYPE unifand_full_rpm_timestamp_seconds gauge"));
        assert!(out.contains("unifand_full_rpm_timestamp_seconds{channel=\"1\"} 1800000000\n"));
        assert!(out.contains("unifand_full_rpm_timestamp_seconds{channel=\"2\"} 1800000005\n"));
    }

    #[test]
    fn selftest_running_renders_0_and_1_once_set() {
        let m = Metrics::new(5);
        m.set_selftest_running(false);
        assert!(m.render().contains("unifand_selftest_running 0\n"));
        m.set_selftest_running(true);
        assert!(m.render().contains("unifand_selftest_running 1\n"));
    }
}
