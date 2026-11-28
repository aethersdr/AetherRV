//! The house bank as `lowbatt.py` sees it, and the heat lockout (owner, 2026-11-23).
//!
//! SoC comes from the Victron shunt (`victron.battery.soc`) while it's fresh, else the mean of the batteries read over
//! Bluetooth. Charging = bank current above +1 A. No SoC reading at all never triggers anything.
//!
//! Heat lockout: once the SoC has been at or below `heater_off_soc` for `hold_s` while not charging, heat is locked
//! out; it lifts when charging or the SoC is 2 % above the threshold. The tracker is used by the power guard AND
//! inside both heater services (ARCHITECTURE.md §8), and its latch can be persisted so a restart or reboot at 9 %
//! stays locked until fresh readings show recovery.
//!
//! Voltage backstop (owner, 2026-11-28; `[power] heater_off_v`, off unless set): the same lockout once the bank
//! voltage ([`bank_volts`]) has been at or below it for `hold_s` while not charging, whatever the SoC says (the
//! shunt read 12 points high, the batteries' own SoC 26, before a full charge on 11-27). A lockout the voltage set
//! lifts only when charging: the voltage bounces back as soon as a load stops.

use aetherrv_core::state::{StateExt, StateView};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A SoC or current older than this is ignored.
pub const FRESH_S: f64 = 120.0;
pub const CHARGING_A: f64 = 1.0;

/// `(soc, source)`: `"shunt"` or `"batteries"`, or `(None, None)`.
pub fn bank_soc(s: &dyn StateView) -> (Option<f64>, Option<&'static str>) {
    if let (Some(soc), Some(age)) = (s.num("victron.battery.soc"), s.age("victron.battery.soc"))
        && age < FRESH_S
    {
        return (Some(soc), Some("shunt"));
    }
    let vals: Vec<f64> = s
        .list("batteries.ble")
        .iter()
        .filter(|r| aetherrv_core::config::truthy(r.get("ok").unwrap_or(&serde_json::Value::Null)))
        .filter_map(|r| r.get("soc").and_then(|v| v.as_f64()))
        .collect();
    if vals.is_empty() {
        (None, None)
    } else {
        (Some(aetherrv_core::num::round(vals.iter().sum::<f64>() / vals.len() as f64, 1)), Some("batteries"))
    }
}

/// `(volts, source)`: the shunt's bank voltage while fresh, else the mean of the batteries read over Bluetooth
/// (`"shunt"` / `"batteries"`), or `(None, None)`.
pub fn bank_volts(s: &dyn StateView) -> (Option<f64>, Option<&'static str>) {
    if let (Some(v), Some(age)) = (s.num("victron.battery.voltage"), s.age("victron.battery.voltage"))
        && age < FRESH_S
    {
        return (Some(v), Some("shunt"));
    }
    let vals: Vec<f64> = s
        .list("batteries.ble")
        .iter()
        .filter(|r| aetherrv_core::config::truthy(r.get("ok").unwrap_or(&serde_json::Value::Null)))
        .filter_map(|r| r.get("voltage").and_then(|v| v.as_f64()))
        .collect();
    if vals.is_empty() {
        (None, None)
    } else {
        (Some(aetherrv_core::num::round(vals.iter().sum::<f64>() / vals.len() as f64, 2)), Some("batteries"))
    }
}

pub fn charging(s: &dyn StateView) -> bool {
    if let (Some(cur), Some(age)) = (s.num("victron.battery.current"), s.age("victron.battery.current"))
        && age < FRESH_S
    {
        return cur > CHARGING_A;
    }
    s.num("batteries.ble.current").is_some_and(|c| c > CHARGING_A)
}

/// What changed on a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    None,
    Locked,
    Lifted,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Latch {
    pub lockout: bool,
    /// Unix time the latch last changed.
    pub t: f64,
    /// The bank voltage set it (lifts only when charging). Absent in a latch saved before 2026-11-28.
    #[serde(default)]
    pub by_voltage: bool,
}

pub struct LockoutTracker {
    pub heater_off_soc: f64,
    pub hold_s: f64,
    pub heat_low_since: Option<f64>,
    pub lockout: bool,
    /// The voltage backstop (V), off when `None`.
    pub heater_off_v: Option<f64>,
    pub volt_low_since: Option<f64>,
    /// The voltage set (or also held) the current lockout.
    pub by_voltage: bool,
    path: Option<PathBuf>,
}

impl LockoutTracker {
    pub fn new(heater_off_soc: f64, hold_s: f64) -> Self {
        LockoutTracker {
            heater_off_soc,
            hold_s,
            heat_low_since: None,
            lockout: false,
            heater_off_v: None,
            volt_low_since: None,
            by_voltage: false,
            path: None,
        }
    }

    /// With the voltage backstop at `volts` (`[power] heater_off_v`; `None` leaves it off).
    pub fn with_volts(mut self, volts: Option<f64>) -> Self {
        self.heater_off_v = volts;
        self
    }

    /// With the latch persisted in `path` (loaded now; a missing or bad file = not locked).
    pub fn persisted(heater_off_soc: f64, hold_s: f64, path: impl AsRef<Path>) -> Self {
        let p = path.as_ref().to_path_buf();
        let latch = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str::<Latch>(&t).ok());
        let lockout = latch.as_ref().is_some_and(|l| l.lockout);
        if lockout {
            tracing::warn!("heat lockout latched from before the restart ({})", p.display());
        }
        LockoutTracker {
            by_voltage: lockout && latch.is_some_and(|l| l.by_voltage),
            lockout,
            path: Some(p),
            ..LockoutTracker::new(heater_off_soc, hold_s)
        }
    }

    /// One tick on the SoC alone (no voltage reading).
    pub fn tick(&mut self, soc: Option<f64>, chg: bool, now: f64) -> Change {
        self.tick_v(soc, None, chg, now)
    }

    /// One tick: locks out after `hold_s` at or below the SoC line, or the voltage line, while not charging; lifts
    /// when neither is low and charging, or (a lockout the SoC alone set) the SoC is 2 % above its line.
    pub fn tick_v(&mut self, soc: Option<f64>, volts: Option<f64>, chg: bool, now: f64) -> Change {
        let soc_low = soc.is_some_and(|s| s <= self.heater_off_soc) && !chg;
        let volt_low = matches!((self.heater_off_v, volts), (Some(lim), Some(v)) if v <= lim) && !chg;
        let held = |since: &mut Option<f64>, low: bool| {
            if low {
                now - *since.get_or_insert(now) >= self.hold_s
            } else {
                *since = None;
                false
            }
        };
        let soc_trip = held(&mut self.heat_low_since, soc_low);
        let volt_trip = held(&mut self.volt_low_since, volt_low);
        let mut ch = Change::None;
        if volt_trip && self.lockout && !self.by_voltage {
            self.by_voltage = true; // the voltage now holds it too: only a charge lifts it
            self.save(now);
        }
        if (soc_trip || volt_trip) && !self.lockout {
            self.lockout = true;
            self.by_voltage = volt_trip;
            let v = volts.map_or("?".into(), |v| format!("{v:.2} V"));
            tracing::warn!("house battery at {:.1}% / {v}: heat locked out (by {})", soc.unwrap_or(0.0), if volt_trip { "voltage" } else { "SoC" });
            ch = Change::Locked;
        } else if self.lockout
            && !soc_low
            && !volt_low
            && (chg || (!self.by_voltage && soc.is_some_and(|s| s > self.heater_off_soc + 2.0)))
        {
            self.lockout = false;
            self.by_voltage = false;
            tracing::warn!("house battery recovered ({soc:?}%, {volts:?} V, charging={chg}): heat lockout lifted");
            ch = Change::Lifted;
        }
        if ch != Change::None {
            self.save(now);
        }
        ch
    }

    /// Tick from a state view (bank_soc, bank_volts + charging).
    pub fn tick_state(&mut self, s: &dyn StateView, now: f64) -> Change {
        let (soc, _) = bank_soc(s);
        let (volts, _) = bank_volts(s);
        let chg = charging(s);
        self.tick_v(soc, volts, chg, now)
    }

    fn save(&self, now: f64) {
        if let Some(p) = &self.path {
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let tmp = p.with_extension("tmp");
            let body = serde_json::to_string(&Latch { lockout: self.lockout, t: now, by_voltage: self.by_voltage }).unwrap();
            if let Err(e) = std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, p)) {
                tracing::error!("heat lockout latch not saved ({}): {e}", p.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherrv_core::state::StateStore;
    use serde_json::json;

    #[test]
    fn shunt_then_bluetooth_and_charging() {
        let s = StateStore::new();
        assert_eq!(bank_soc(&s), (None, None));
        s.update([("batteries.ble", json!([{"ok": true, "soc": 7.0}, {"ok": true, "soc": 8.0}, {"ok": false, "soc": 1.0}])),
                  ("batteries.ble.current", json!(-4.0))]);
        assert_eq!(bank_soc(&s), (Some(7.5), Some("batteries")));
        assert!(!charging(&s));
        s.update([("victron.battery.soc", json!(55.0)), ("victron.battery.current", json!(3.0))]);
        assert_eq!(bank_soc(&s), (Some(55.0), Some("shunt")));
        assert!(charging(&s));
        // a stale shunt is ignored
        s.set_at("victron.battery.soc", json!(55.0), aetherrv_core::clock::now_ms() - 121_000);
        assert_eq!(bank_soc(&s).1, Some("batteries"));
    }

    #[test]
    fn lockout_holds_lifts_and_survives_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("lockout.json");
        let mut t = LockoutTracker::persisted(10.0, 120.0, &p);
        assert_eq!(t.tick(Some(9.5), false, 0.0), Change::None);
        assert_eq!(t.tick(Some(9.5), false, 119.0), Change::None);
        assert_eq!(t.tick(Some(9.5), false, 121.0), Change::Locked);
        // restart: still locked, and an unknown SoC never lifts it
        let mut t2 = LockoutTracker::persisted(10.0, 120.0, &p);
        assert!(t2.lockout);
        assert_eq!(t2.tick(None, false, 200.0), Change::None);
        assert!(t2.lockout);
        assert_eq!(t2.tick(Some(11.0), false, 210.0), Change::None, "needs +2 % (or charging)");
        assert_eq!(t2.tick(Some(12.5), false, 220.0), Change::Lifted);
        assert!(!LockoutTracker::persisted(10.0, 120.0, &p).lockout);
    }

    #[test]
    fn bank_volts_from_the_shunt_else_the_batteries() {
        let s = StateStore::new();
        assert_eq!(bank_volts(&s), (None, None));
        s.update([("batteries.ble", json!([{"ok": true, "voltage": 12.04}, {"ok": true, "voltage": 12.0}, {"ok": false, "voltage": 9.0}]))]);
        assert_eq!(bank_volts(&s), (Some(12.02), Some("batteries")));
        s.update([("victron.battery.voltage", json!(11.95))]);
        assert_eq!(bank_volts(&s), (Some(11.95), Some("shunt")));
        s.set_at("victron.battery.voltage", json!(11.95), aetherrv_core::clock::now_ms() - 121_000);
        assert_eq!(bank_volts(&s).1, Some("batteries"), "a stale shunt is ignored");
    }

    #[test]
    fn the_voltage_backstop_locks_out_whatever_the_soc_says_and_only_a_charge_lifts_it() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("lockout.json");
        // the SoC reads a healthy 40 % (the shunt high) while the bank sits at 11.9 V
        let mut t = LockoutTracker::persisted(10.0, 120.0, &p).with_volts(Some(12.0));
        assert_eq!(t.tick_v(Some(40.0), Some(11.9), false, 0.0), Change::None);
        assert_eq!(t.tick_v(Some(40.0), Some(12.1), false, 60.0), Change::None, "a dip shorter than hold_s restarts the wait");
        assert_eq!(t.tick_v(Some(40.0), Some(11.9), false, 70.0), Change::None);
        assert_eq!(t.tick_v(Some(40.0), Some(11.9), false, 189.0), Change::None);
        assert_eq!(t.tick_v(Some(40.0), Some(11.9), false, 191.0), Change::Locked);
        assert!(t.by_voltage);
        // the load stops and the voltage bounces back; the SoC still says 40 %: stays locked
        assert_eq!(t.tick_v(Some(40.0), Some(13.1), false, 300.0), Change::None);
        assert!(t.lockout);
        // a restart keeps it, and why
        let mut t2 = LockoutTracker::persisted(10.0, 120.0, &p).with_volts(Some(12.0));
        assert!(t2.lockout && t2.by_voltage);
        assert_eq!(t2.tick_v(Some(45.0), Some(13.1), false, 400.0), Change::None);
        // charging lifts it
        assert_eq!(t2.tick_v(Some(45.0), Some(13.5), true, 500.0), Change::Lifted);
        assert!(!t2.by_voltage && !LockoutTracker::persisted(10.0, 120.0, &p).lockout);
        // charging never trips it, however low the voltage
        assert_eq!(t2.tick_v(Some(45.0), Some(11.0), true, 600.0), Change::None);
        assert_eq!(t2.tick_v(Some(45.0), Some(11.0), true, 900.0), Change::None);
        // off unless configured; no reading never trips it
        let mut off = LockoutTracker::new(10.0, 120.0);
        assert_eq!(off.tick_v(Some(40.0), Some(10.5), false, 0.0), Change::None);
        assert_eq!(off.tick_v(Some(40.0), Some(10.5), false, 500.0), Change::None);
        let mut none = LockoutTracker::new(10.0, 120.0).with_volts(Some(12.0));
        assert_eq!(none.tick_v(Some(40.0), None, false, 0.0), Change::None);
        assert_eq!(none.tick_v(Some(40.0), None, false, 500.0), Change::None);
    }

    #[test]
    fn a_soc_lockout_the_voltage_then_confirms_needs_a_charge_to_lift() {
        let mut t = LockoutTracker::new(10.0, 120.0).with_volts(Some(12.0));
        t.tick_v(Some(9.0), Some(12.4), false, 0.0);
        assert_eq!(t.tick_v(Some(9.0), Some(12.4), false, 121.0), Change::Locked);
        assert!(!t.by_voltage, "the SoC set it");
        t.tick_v(Some(9.0), Some(11.9), false, 130.0);
        assert_eq!(t.tick_v(Some(9.0), Some(11.9), false, 251.0), Change::None);
        assert!(t.by_voltage, "the voltage now holds it too");
        // the SoC alone recovering (a resync, a wrong source) no longer lifts it
        assert_eq!(t.tick_v(Some(30.0), Some(12.9), false, 300.0), Change::None);
        assert_eq!(t.tick_v(Some(30.0), Some(13.4), true, 310.0), Change::Lifted);
    }

    #[test]
    fn a_latch_saved_before_the_backstop_still_loads() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("lockout.json");
        std::fs::write(&p, r#"{"lockout": true, "t": 1.0}"#).unwrap();
        let mut t = LockoutTracker::persisted(10.0, 120.0, &p).with_volts(Some(12.0));
        assert!(t.lockout && !t.by_voltage);
        assert_eq!(t.tick_v(Some(12.5), Some(13.0), false, 10.0), Change::Lifted, "SoC-set: +2 % lifts it as before");
    }
}
