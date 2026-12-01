//! Time to go for the Energy page and Home (owner, 2026-11-27: "it should work for both charge and discharge"):
//! `energy.battery.to_go_s` (whole minutes, in seconds) and `energy.battery.to_go_dir` (`"empty"` while discharging,
//! `"full"` while charging, null at rest or when unknown).
//!
//! The Cerbo's own TimeToGo is no use here: Venus OS computes it only while discharging, and on the van the Lynx
//! Shunt's was null even then. So it is computed here, from the bank's Ah ([`Bank`]):
//! * **The Lynx Shunt first** (owner, 2026-12-01, after the burndown: it synced to 100 % 1.1 Ah before the real end
//!   of the charge and its count matched the current to 0.1 % over 1,558 Ah, while the batteries' own SoC read 100 %
//!   54–104 Ah early and their count ran 3.7 % fast): Ah left = its capacity + its consumed Ah (≤ 0), Ah to full =
//!   −consumed ([`from_shunt`]), the headline its own SoC. Only while the Cerbo is connected and the shunt's own
//!   readings are live ([`Liveness`]: a device gone from the Cerbo can leave its last values behind).
//! * **Else the batteries themselves** ([`bank_ah`]): Ah left is the sum of each battery's own remaining Ah
//!   (Bluetooth, `batteries.ble`); Ah to full each battery's remaining Ah to its own 100 % SoC,
//!   `remaining × (100 / SoC − 1)` (their SoC says "full" at about 450 Ah, not the nominal 460, so a constant would
//!   overstate it and never reach 0); a battery not reporting is filled in at the average of those that are.
//! * **Current**: the shunt's bank current (`victron.battery.current`, else the batteries' sum) averaged over
//!   [`AVG_S`] seconds, weighted by time, as a battery monitor's time-to-go does; the average restarts when the
//!   current changes direction, so a load switching on mid-charge doesn't show an absurd time.
//! * Within ±[`DEADBAND_A`] A nothing is shown; with no battery data, the Cerbo's value while discharging only.
//! * Nothing while the MultiPlus holds the bank in Float or Storage ([`charger_holding`], owner 2026-11-28): the
//!   charger carries the loads, and the small current either way as they cycle (or the bank settling after
//!   Absorption, about −5 A for 40 minutes on the van) is no countdown. The solar charger's Float doesn't count: with
//!   the MultiPlus inverting, loads beyond the sun drain the bank for real.

use serde_json::{Value, json};

/// The averaging window (s), a battery monitor's usual time-to-go period.
pub const AVG_S: f64 = 180.0;
/// Below this average current (A) the bank is at rest: no time to go.
pub const DEADBAND_A: f64 = 1.0;
/// Under this much left to charge (Ah) the bank is full: nothing to count down.
pub const FULL_AH: f64 = 0.5;

/// The bank's figures for the Energy headline and the time to go: from the Lynx Shunt ([`from_shunt`]) or from the
/// batteries ([`bank_ah`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bank {
    /// "shunt" or "batteries".
    pub basis: &'static str,
    /// The headline % (the shunt's own SoC); `None` on the batteries' basis (the panel works theirs out).
    pub soc: Option<f64>,
    pub left_ah: f64,
    pub to_full_ah: f64,
    /// The shunt's capacity setting; `None` on the batteries' basis.
    pub capacity_ah: Option<f64>,
}

/// The bank from the Lynx Shunt: its SoC, consumed Ah (0 at full, negative below) and capacity setting; `None`
/// unless all three are there and the capacity is set. A consumed count above 0 (never seen) reads as full.
pub fn from_shunt(soc: Option<f64>, consumed: Option<f64>, capacity: Option<f64>) -> Option<Bank> {
    let (soc, consumed, cap) = (soc?, consumed?, capacity?);
    (cap > 0.0).then(|| {
        let used = (-consumed).clamp(0.0, cap) + 0.0; // + 0.0: a consumed 0.0 is −0.0 here, published as "-0.0"
        Bank { basis: "shunt", soc: Some(soc.clamp(0.0, 100.0)), left_ah: cap - used, to_full_ah: used, capacity_ah: Some(cap) }
    })
}

/// (Ah left, Ah to full) of the whole bank, from the `batteries.ble` rows; `None` with no battery reporting.
pub fn bank_ah(rows: &[Value]) -> Option<(f64, f64)> {
    let mut used = 0usize;
    let (mut left, mut to_full) = (0.0, 0.0);
    for r in rows {
        let ok = r.get("ok").and_then(Value::as_bool) == Some(true);
        let (Some(rem), Some(soc)) = (r.get("remaining_ah").and_then(Value::as_f64), r.get("soc").and_then(Value::as_f64)) else {
            continue;
        };
        if !ok || soc <= 0.0 {
            continue;
        }
        used += 1;
        left += rem;
        to_full += if soc >= 100.0 { 0.0 } else { rem * (100.0 / soc - 1.0) };
    }
    (used > 0).then(|| {
        let scale = rows.len().max(used) as f64 / used as f64;
        (left * scale, to_full * scale)
    })
}

/// The lowest and highest SoC of the batteries reporting (they charge in parallel but don't finish together).
pub fn soc_range(rows: &[Value]) -> Option<(f64, f64)> {
    let socs: Vec<f64> = rows
        .iter()
        .filter(|r| r.get("ok").and_then(Value::as_bool) == Some(true))
        .filter_map(|r| r.get("soc").and_then(Value::as_f64))
        .collect();
    (!socs.is_empty()).then(|| (socs.iter().copied().fold(f64::INFINITY, f64::min), socs.iter().copied().fold(f64::NEG_INFINITY, f64::max)))
}

/// After this long (s) with the shunt's row in `victron.batteries` unchanged, its figures are taken as gone (a device
/// that drops off the Cerbo's VE.Can can leave its last values behind while the Cerbo stays connected). Over three
/// days of the burndown's record (2 s samples, Float included) the shunt's voltage, current, consumed Ah and SoC never
/// stayed the same for more than 26 s.
pub const SHUNT_STALE_S: f64 = 300.0;

/// Whether the shunt's readings are live: when its row last changed ([`SHUNT_STALE_S`]).
#[derive(Debug, Default, Clone)]
pub struct Liveness {
    last: Option<Value>,
    since: f64,
}

impl Liveness {
    /// The shunt's row now (`None` when absent); true while it changed within [`SHUNT_STALE_S`].
    pub fn tick(&mut self, row: Option<&Value>, now: f64) -> bool {
        let Some(r) = row else {
            self.last = None;
            return false;
        };
        if self.last.as_ref() != Some(r) {
            self.last = Some(r.clone());
            self.since = now;
        }
        now - self.since <= SHUNT_STALE_S
    }
}

/// What the time to go keeps between loop steps: the current's average and the shunt's liveness.
#[derive(Debug, Default, Clone)]
pub struct Track {
    pub avg: Avg,
    pub shunt: Liveness,
}

/// The time-weighted average of the bank current.
#[derive(Debug, Default, Clone)]
pub struct Avg {
    avg: Option<f64>,
    last_t: f64,
}

impl Avg {
    /// Add the current at `now` (s); returns the average. A change of direction (beyond the deadband) restarts it.
    pub fn add(&mut self, amps: f64, now: f64) -> f64 {
        let next = match self.avg {
            Some(a) if (a > DEADBAND_A && amps < -DEADBAND_A) || (a < -DEADBAND_A && amps > DEADBAND_A) => amps,
            Some(a) => {
                let dt = (now - self.last_t).clamp(0.0, AVG_S);
                a + (1.0 - (-dt / AVG_S).exp()) * (amps - a)
            }
            None => amps,
        };
        self.avg = Some(next);
        self.last_t = now;
        next
    }

    pub fn clear(&mut self) {
        self.avg = None;
    }
}

/// The MultiPlus's state (`victron.vebus.state`) is Float (5) or Storage (6): it holds a full bank.
pub fn charger_holding(vebus_state: Option<f64>) -> bool {
    matches!(vebus_state.map(|s| s.round() as i64), Some(5 | 6))
}

/// (seconds, direction) for an average current, the bank's Ah, the Cerbo's TimeToGo (s) and whether the MultiPlus is
/// holding the bank ([`charger_holding`]).
pub fn to_go(avg_a: Option<f64>, ah: Option<(f64, f64)>, cerbo_ttg: Option<f64>, holding: bool) -> (Value, Value) {
    let none = (Value::Null, Value::Null);
    let Some(a) = avg_a else { return none };
    if holding || a.abs() < DEADBAND_A {
        return none;
    }
    let secs = |h: f64| json!(((h * 3600.0) / 60.0).round() as i64 * 60);
    match (a > 0.0, ah) {
        (true, Some((_, to_full))) if to_full < FULL_AH => none,
        (true, Some((_, to_full))) => (secs(to_full / a), json!("full")),
        (false, Some((left, _))) => (secs(left / -a), json!("empty")),
        (false, None) => match cerbo_ttg {
            Some(t) if t > 0.0 => (json!((t / 60.0).round() as i64 * 60), json!("empty")),
            _ => none,
        },
        (true, None) => none,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(ok: bool, rem: f64, soc: f64) -> Value {
        json!({"ok": ok, "remaining_ah": rem, "soc": soc})
    }

    #[test]
    fn bank_ah_by_each_batterys_own_soc() {
        // the van at 21:30 on 11-27: 85 / 86 / 91 / 99 %
        let rows = [row(true, 382.2, 85.0), row(true, 384.5, 86.0), row(true, 409.1, 91.0), row(true, 448.0, 99.0)];
        let (left, to_full) = bank_ah(&rows).unwrap();
        assert_eq!(aetherrv_core::num::round(left, 1), 1623.8);
        // 67.4 + 62.6 + 40.5 + 4.5 Ah to each battery's own 100 %
        assert_eq!(aetherrv_core::num::round(to_full, 1), 175.0);
        // one battery not reporting: filled in at the others' average
        let rows3 = [row(true, 400.0, 88.0), row(false, 0.0, 0.0), row(true, 420.0, 92.0)];
        let (l3, f3) = bank_ah(&rows3).unwrap();
        assert_eq!((aetherrv_core::num::round(l3, 1), aetherrv_core::num::round(f3, 1)), (1230.0, 136.6));
        assert!(bank_ah(&[row(false, 1.0, 50.0)]).is_none() && bank_ah(&[]).is_none());
        assert_eq!(bank_ah(&[row(true, 451.0, 100.0)]).unwrap().1, 0.0);
        assert_eq!(soc_range(&rows), Some((85.0, 99.0)));
        assert_eq!(soc_range(&[row(false, 1.0, 50.0)]), None, "only batteries reporting");
    }

    #[test]
    fn the_shunts_count() {
        // the van in the burndown's recharge: 98.46 %, 30.5 Ah to put back of 1840
        let b = from_shunt(Some(98.46), Some(-30.5), Some(1840.0)).unwrap();
        assert_eq!((b.basis, b.soc, b.left_ah, b.to_full_ah, b.capacity_ah), ("shunt", Some(98.46), 1809.5, 30.5, Some(1840.0)));
        // synced: full
        let full = from_shunt(Some(100.0), Some(0.0), Some(1840.0)).unwrap();
        assert!(full.to_full_ah == 0.0 && full.to_full_ah.is_sign_positive(), "0, not -0 (the van's first reading)");
        // anything missing, or no capacity set: not the shunt
        assert!(from_shunt(None, Some(-1.0), Some(1840.0)).is_none());
        assert!(from_shunt(Some(50.0), None, Some(1840.0)).is_none());
        assert!(from_shunt(Some(50.0), Some(-1.0), None).is_none());
        assert!(from_shunt(Some(50.0), Some(-1.0), Some(0.0)).is_none());
        // out of range counts are clamped, never a negative Ah
        let odd = from_shunt(Some(101.0), Some(2.0), Some(1840.0)).unwrap();
        assert_eq!((odd.soc, odd.left_ah, odd.to_full_ah), (Some(100.0), 1840.0, 0.0));
        assert_eq!(from_shunt(Some(0.0), Some(-1900.0), Some(1840.0)).unwrap().left_ah, 0.0);
    }

    #[test]
    fn the_shunt_is_live_while_its_row_changes() {
        let mut l = Liveness::default();
        let a = json!({"kind": "monitor", "Soc": 100.0, "Dc/0/Current": -0.1});
        let b = json!({"kind": "monitor", "Soc": 100.0, "Dc/0/Current": 0.0});
        assert!(l.tick(Some(&a), 1000.0), "a first reading is live");
        assert!(l.tick(Some(&a), 1000.0 + SHUNT_STALE_S), "unchanged, up to the limit");
        assert!(!l.tick(Some(&a), 1001.0 + SHUNT_STALE_S), "frozen: gone");
        assert!(l.tick(Some(&b), 1002.0 + SHUNT_STALE_S), "a change: live again");
        assert!(!l.tick(None, 1003.0 + SHUNT_STALE_S), "no row");
        assert!(l.tick(Some(&b), 1004.0 + SHUNT_STALE_S), "back: live from now");
    }

    #[test]
    fn charge_discharge_rest_and_full() {
        let ah = Some((1623.8, 175.0));
        // charging at 65 A: 175 Ah to full = 2 h 42 m (2.69 h)
        assert_eq!(to_go(Some(65.0), ah, None, false), (json!(9720), json!("full")));
        // discharging at 20 A: 1623.8 Ah = 81.2 h
        assert_eq!(to_go(Some(-20.0), ah, None, false), (json!(292_260), json!("empty")));
        // at rest, and full
        assert_eq!(to_go(Some(0.4), ah, None, false), (Value::Null, Value::Null));
        assert_eq!(to_go(Some(30.0), Some((1800.0, 0.2)), None, false), (Value::Null, Value::Null));
        // no battery data: the Cerbo's figure while discharging only, never a guess while charging
        assert_eq!(to_go(Some(-20.0), None, Some(86_420.0), false), (json!(86_400), json!("empty")));
        assert_eq!(to_go(Some(20.0), None, Some(86_420.0), false), (Value::Null, Value::Null));
        assert_eq!(to_go(None, ah, None, false), (Value::Null, Value::Null));
    }

    #[test]
    fn nothing_while_the_multiplus_holds_the_bank_in_float_or_storage() {
        // the van at 08:00 on 11-28: Float, the bank settling after Absorption at about −5 A, then the loads cycling
        let ah = Some((1855.4, 0.0));
        assert_eq!(to_go(Some(-5.0), ah, None, true), (Value::Null, Value::Null), "not \"15 d to go\"");
        assert_eq!(to_go(Some(-3.1), ah, Some(600_000.0), true), (Value::Null, Value::Null), "nor the Cerbo's figure");
        assert_eq!(to_go(Some(20.0), Some((1700.0, 140.0)), None, true), (Value::Null, Value::Null));
        assert!(charger_holding(Some(5.0)) && charger_holding(Some(6.0)));
        // Bulk, Absorption, inverting, off, unknown: not holding
        for s in [Some(3.0), Some(4.0), Some(9.0), Some(0.0), None] {
            assert!(!charger_holding(s), "{s:?}");
        }
        // inverting (the solar charger may be in Float): a real discharge still counts down
        assert_eq!(to_go(Some(-20.0), Some((1623.8, 175.0)), None, charger_holding(Some(9.0))), (json!(292_260), json!("empty")));
    }

    #[test]
    fn the_average_is_time_weighted_and_restarts_on_a_change_of_direction() {
        let mut a = Avg::default();
        assert_eq!(a.add(60.0, 0.0), 60.0, "seeded by the first reading");
        // a 1 s spike to 120 A barely moves a 3-minute average
        let s = a.add(120.0, 1.0);
        assert!(s > 60.0 && s < 61.0, "{s}");
        // a long steady change converges
        let mut v = s;
        for i in 2..1200 {
            v = a.add(30.0, i as f64);
        }
        assert!((v - 30.0).abs() < 0.1, "{v}");
        // the charger stops and a load starts: the average restarts at once, no "to full" from a stale charge
        assert_eq!(a.add(-15.0, 1200.0), -15.0);
        // within the deadband it averages normally (no restart)
        let w = a.add(0.5, 1201.0);
        assert!(w < -14.0, "{w}");
    }
}
