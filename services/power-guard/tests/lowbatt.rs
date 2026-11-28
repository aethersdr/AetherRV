//! The power guard (tests/test_lowbatt.py ported; the alert-rule assertions of the same tests are in
//! aetherrv-alerts, the Espar/MCS7 refusals in their services).

use aetherrv_core::command::{BoxFuture, Reply};
use aetherrv_core::config::Cfg;
use aetherrv_core::state::{StateExt, StateStore, StateView};
use aetherrv_power_guard::{Controls, Guard};
use serde_json::{Value, json};
use std::sync::Mutex;

#[derive(Default)]
struct Ctl {
    log: Mutex<Vec<(String, String, Value, String)>>,
    calls: Mutex<Vec<String>>,
    down: Mutex<Vec<String>>,
}

impl Controls for Ctl {
    fn command(&self, device: &str, cmd: &str, value: Value, client: &str) -> BoxFuture<Option<Reply>> {
        let name = if device == "rixens" { "mcs7" } else { device };
        self.log.lock().unwrap().push((name.into(), cmd.into(), value, client.into()));
        Box::pin(async { Some(Reply::ok("ok")) })
    }
    fn poweroff(&self) -> BoxFuture<Result<Value, String>> {
        self.calls.lock().unwrap().push("poweroff".into());
        Box::pin(async { Ok(json!({"powering_off": true})) })
    }
    fn heater_up(&self, device: &str) -> bool {
        !self.down.lock().unwrap().iter().any(|d| d == device)
    }
    fn has(&self, _device: &str) -> bool {
        true
    }
}

fn guard(c: Value) -> Guard {
    Guard::new(&Cfg(c), None)
}

async fn run(g: &mut Guard, s: &StateStore, ctl: &Ctl, now: f64) {
    g.tick(s, s, ctl, now).await;
}

/// py: tests/test_lowbatt.py::test_powers_off_after_hold_and_only_once
#[tokio::test]
async fn test_powers_off_after_hold_and_only_once() {
    let s = StateStore::new();
    s.update([("victron.battery.soc", json!(4.5)), ("victron.battery.current", json!(-6.0))]);
    let ctl = Ctl::default();
    let mut g = guard(json!({"shutdown_soc": 5, "hold_s": 120}));
    run(&mut g, &s, &ctl, 1000.0).await;
    run(&mut g, &s, &ctl, 1060.0).await;
    assert!(ctl.calls.lock().unwrap().is_empty());
    assert_eq!(s.get("power.shutdown").unwrap()["in_s"], 60);
    run(&mut g, &s, &ctl, 1120.0).await;
    run(&mut g, &s, &ctl, 1200.0).await;
    assert_eq!(*ctl.calls.lock().unwrap(), vec!["poweroff"]);
}

/// py: tests/test_lowbatt.py::test_charging_or_recovery_cancels_and_missing_soc_never_triggers
#[tokio::test]
async fn test_charging_or_recovery_cancels_and_missing_soc_never_triggers() {
    let s = StateStore::new();
    s.update([("victron.battery.soc", json!(4.0)), ("victron.battery.current", json!(-5.0))]);
    let ctl = Ctl::default();
    let mut g = guard(json!({"hold_s": 60}));
    run(&mut g, &s, &ctl, 0.0).await;
    s.set("victron.battery.current", json!(12.0)); // solar came in
    run(&mut g, &s, &ctl, 70.0).await;
    assert!(ctl.calls.lock().unwrap().is_empty() && g.low_since.is_none());
    assert_eq!(s.get("power.shutdown").unwrap()["warning"], false);
    let s2 = StateStore::new();
    let mut g2 = guard(json!({"hold_s": 0}));
    run(&mut g2, &s2, &ctl, 0.0).await;
    run(&mut g2, &s2, &ctl, 10.0).await;
    assert!(ctl.calls.lock().unwrap().is_empty());
    assert!(s2.get("power.shutdown").unwrap()["soc"].is_null());
}

/// py: tests/test_lowbatt.py::test_bluetooth_fallback_and_warning
#[tokio::test]
async fn test_bluetooth_fallback_and_warning() {
    let s = StateStore::new();
    s.update([
        ("batteries.ble", json!([{"ok": true, "soc": 7.0}, {"ok": true, "soc": 8.0}, {"ok": false, "soc": 1.0}])),
        ("batteries.ble.current", json!(-4.0)),
    ]);
    let mut g = guard(json!({"warn_soc": 8, "shutdown_soc": 5}));
    run(&mut g, &s, &Ctl::default(), 0.0).await;
    let p = s.get("power.shutdown").unwrap();
    assert_eq!((p["soc"].clone(), p["source"].clone(), p["warning"].clone()), (json!(7.5), json!("batteries"), json!(true)));
    assert!(p["in_s"].is_null());
}

/// py: tests/test_lowbatt.py::test_heat_lockout_turns_both_off_and_keeps_them_off_until_charging
#[tokio::test]
async fn test_heat_lockout_turns_both_off_and_keeps_them_off_until_charging() {
    let s = StateStore::new();
    s.update([
        ("victron.battery.soc", json!(9.5)),
        ("victron.battery.current", json!(-20.0)),
        ("climate.espar.ctl.active", json!(true)),
        ("climate.espar.ctl.mode", json!("heat")),
        ("climate.rixens.live", json!(true)),
        ("climate.rixens.state", json!("standby")),
        ("climate.rixens.sources", json!(["furnace"])),
        ("climate.rixens.hot_water", json!(true)),
        ("climate.rixens.preheat", json!(false)),
    ]);
    let ctl = Ctl::default();
    let mut g = guard(json!({"heater_off_soc": 10, "hold_s": 120}));
    run(&mut g, &s, &ctl, 0.0).await;
    run(&mut g, &s, &ctl, 60.0).await;
    assert!(ctl.log.lock().unwrap().is_empty() && s.is_false("power.heat_lockout"), "still inside the hold");
    run(&mut g, &s, &ctl, 121.0).await;
    assert!(s.is_true("power.heat_lockout"));
    let want = vec![
        ("espar".to_string(), "set".to_string(), json!({"mode": "off"}), "auto:low-battery".to_string()),
        ("mcs7".to_string(), "furnace".to_string(), json!(false), "auto:low-battery".to_string()),
        ("mcs7".to_string(), "hot_water".to_string(), json!(false), "auto:low-battery".to_string()),
    ];
    assert_eq!(*ctl.log.lock().unwrap(), want);
    assert!(s.get("power.heaters_off").is_some_and(|v| !v.is_null()));
    run(&mut g, &s, &ctl, 150.0).await;
    assert_eq!(ctl.log.lock().unwrap().len(), 3, "at most once a minute");
    s.update([("climate.espar.ctl.mode", json!("off")), ("climate.rixens.sources", json!([])), ("climate.rixens.hot_water", json!(false))]);
    run(&mut g, &s, &ctl, 300.0).await;
    assert_eq!(ctl.log.lock().unwrap().len(), 3, "nothing heating: nothing sent");
    s.set("climate.espar.ctl.mode", json!("heat")); // someone got it going again: off again
    run(&mut g, &s, &ctl, 400.0).await;
    assert_eq!(ctl.log.lock().unwrap().last().unwrap().0, "espar");
    s.set("victron.battery.current", json!(15.0)); // charging lifts the lockout and clears the list
    run(&mut g, &s, &ctl, 410.0).await;
    assert!(s.is_false("power.heat_lockout"));
    assert!(s.get("power.heaters_off").unwrap().is_null());
}

/// py: tests/test_lowbatt.py::test_poweroff_waits_for_heater_after_run
#[tokio::test]
async fn test_poweroff_waits_for_heater_after_run() {
    let s = StateStore::new();
    s.update([("victron.battery.soc", json!(4.0)), ("victron.battery.current", json!(-5.0)), ("climate.espar.state", json!("cooldown"))]);
    let ctl = Ctl::default();
    let mut g = guard(json!({"hold_s": 10, "heater_wait_s": 600}));
    run(&mut g, &s, &ctl, 0.0).await;
    run(&mut g, &s, &ctl, 20.0).await;
    assert!(ctl.calls.lock().unwrap().is_empty());
    assert_eq!(s.get("power.shutdown").unwrap()["waiting_for_heaters"], true);
    s.set("climate.espar.state", json!("off")); // after-run finished
    run(&mut g, &s, &ctl, 300.0).await;
    assert_eq!(*ctl.calls.lock().unwrap(), vec!["poweroff"]);
}

/// py: tests/test_lowbatt.py::test_poweroff_waits_at_most_heater_wait_s
#[tokio::test]
async fn test_poweroff_waits_at_most_heater_wait_s() {
    let s = StateStore::new();
    s.update([("victron.battery.soc", json!(4.0)), ("victron.battery.current", json!(-5.0)), ("climate.rixens.heater_state_code", json!(30))]);
    let ctl = Ctl::default();
    let mut g = guard(json!({"hold_s": 10, "heater_wait_s": 300}));
    run(&mut g, &s, &ctl, 0.0).await;
    run(&mut g, &s, &ctl, 20.0).await;
    run(&mut g, &s, &ctl, 200.0).await;
    assert!(ctl.calls.lock().unwrap().is_empty());
    run(&mut g, &s, &ctl, 330.0).await;
    assert_eq!(*ctl.calls.lock().unwrap(), vec!["poweroff"]);
}

/// py: tests/test_lowbatt.py::test_heaters_left_alone_when_not_heating_or_above_threshold
#[tokio::test]
async fn test_heaters_left_alone_when_not_heating_or_above_threshold() {
    let s = StateStore::new();
    s.update([
        ("victron.battery.soc", json!(9.0)),
        ("victron.battery.current", json!(-3.0)),
        ("climate.espar.ctl.active", json!(false)),
        ("climate.rixens.state", json!("standby")),
        ("climate.rixens.sources", json!(["furnace"])),
    ]);
    let ctl = Ctl::default();
    let mut g = guard(json!({"hold_s": 10}));
    run(&mut g, &s, &ctl, 0.0).await;
    run(&mut g, &s, &ctl, 60.0).await;
    assert!(ctl.log.lock().unwrap().is_empty(), "nothing heating: nothing sent");
    s.update([("victron.battery.soc", json!(30.0)), ("climate.rixens.state", json!("heating"))]);
    run(&mut g, &s, &ctl, 70.0).await;
    run(&mut g, &s, &ctl, 200.0).await;
    assert!(ctl.log.lock().unwrap().is_empty());
}

/// New (ARCHITECTURE.md §8): while waiting to power off, a heater whose service is down counts as busy, so the wait
/// runs its full length instead of powering off early.
#[tokio::test]
async fn a_heater_service_that_is_down_counts_as_busy() {
    let s = StateStore::new();
    s.update([("victron.battery.soc", json!(4.0)), ("victron.battery.current", json!(-5.0))]);
    let ctl = Ctl::default();
    ctl.down.lock().unwrap().push("espar".into());
    let mut g = guard(json!({"hold_s": 10, "heater_wait_s": 300}));
    run(&mut g, &s, &ctl, 0.0).await;
    run(&mut g, &s, &ctl, 20.0).await;
    run(&mut g, &s, &ctl, 200.0).await;
    assert!(ctl.calls.lock().unwrap().is_empty());
    run(&mut g, &s, &ctl, 330.0).await;
    assert_eq!(*ctl.calls.lock().unwrap(), vec!["poweroff"], "after heater_wait_s it powers off anyway");
    let _ = s.keys();
}

/// The voltage backstop (owner, 2026-11-28): the SoC says 40 % (the shunt high, as before the 11-27 charge) while the
/// bank sits at 11.5 V: heat locks out at 12.0 V and the Pi powers off at 11.6 V, heaters first, as for a low SoC.
#[tokio::test]
async fn the_voltage_backstop_locks_out_and_powers_off_whatever_the_soc_says() {
    let s = StateStore::new();
    s.update([
        ("victron.battery.soc", json!(40.0)),
        ("victron.battery.current", json!(-30.0)),
        ("victron.battery.voltage", json!(11.9)),
        ("climate.espar.ctl.active", json!(true)),
        ("climate.espar.ctl.mode", json!("heat")),
    ]);
    let ctl = Ctl::default();
    let mut g = guard(json!({"heater_off_soc": 10, "shutdown_soc": 5, "hold_s": 120, "heater_off_v": 12.0, "shutdown_v": 11.6, "heater_wait_s": 0}));
    run(&mut g, &s, &ctl, 0.0).await;
    let sd = s.get("power.shutdown").unwrap();
    assert_eq!((sd["volts"].clone(), sd["volts_source"].clone(), sd["shutdown_v"].clone()), (json!(11.9), json!("shunt"), json!(11.6)));
    assert_eq!((sd["warning"].clone(), sd["cause"].clone()), (json!(false), Value::Null), "11.9 V: above the power-off line");
    run(&mut g, &s, &ctl, 121.0).await;
    assert!(s.is_true("power.heat_lockout"), "12.0 V line held for hold_s");
    assert_eq!(ctl.log.lock().unwrap()[0].0, "espar");
    // the load stops and the voltage bounces back; the SoC still says 40 %: the lockout stays (only a charge lifts it)
    s.update([("victron.battery.voltage", json!(13.0)), ("victron.battery.current", json!(-2.0)), ("climate.espar.ctl.mode", json!("off"))]);
    run(&mut g, &s, &ctl, 200.0).await;
    assert!(s.is_true("power.heat_lockout"));
    // down to 11.5 V: a power-off countdown, by voltage, with the warning up
    s.update([("victron.battery.voltage", json!(11.5)), ("victron.battery.current", json!(-25.0))]);
    run(&mut g, &s, &ctl, 300.0).await;
    let sd = s.get("power.shutdown").unwrap();
    assert_eq!((sd["warning"].clone(), sd["cause"].clone(), sd["in_s"].clone()), (json!(true), json!("voltage"), json!(120)));
    run(&mut g, &s, &ctl, 421.0).await;
    assert_eq!(*ctl.calls.lock().unwrap(), vec!["poweroff"]);
}

#[tokio::test]
async fn the_voltage_backstop_is_off_unless_set_and_never_acts_while_charging() {
    let s = StateStore::new();
    s.update([("victron.battery.soc", json!(40.0)), ("victron.battery.current", json!(-30.0)), ("victron.battery.voltage", json!(11.0))]);
    let ctl = Ctl::default();
    let mut off = guard(json!({"hold_s": 60}));
    for t in [0.0, 61.0, 200.0] {
        run(&mut off, &s, &ctl, t).await;
    }
    assert!(ctl.calls.lock().unwrap().is_empty() && s.is_false("power.heat_lockout"));
    assert!(s.get("power.shutdown").unwrap()["shutdown_v"].is_null());
    // set, but charging (an alternator into a tired bank): nothing
    s.set("victron.battery.current", json!(40.0));
    let mut on = guard(json!({"hold_s": 60, "heater_off_v": 12.0, "shutdown_v": 11.6}));
    for t in [0.0, 61.0, 200.0] {
        run(&mut on, &s, &ctl, t).await;
    }
    assert!(ctl.calls.lock().unwrap().is_empty() && s.is_false("power.heat_lockout"));
    // the shunt gone: the batteries' own voltage is the backstop
    let s2 = StateStore::new();
    s2.update([
        ("batteries.ble", json!([{"ok": true, "soc": 30, "voltage": 11.5}, {"ok": true, "soc": 32, "voltage": 11.55}])),
        ("batteries.ble.current", json!(-20.0)),
    ]);
    let mut g = guard(json!({"hold_s": 60, "heater_off_v": 12.0, "shutdown_v": 11.6, "heater_wait_s": 0}));
    run(&mut g, &s2, &ctl, 0.0).await;
    run(&mut g, &s2, &ctl, 61.0).await;
    assert_eq!(s2.get("power.shutdown").unwrap()["volts_source"], json!("batteries"));
    assert_eq!(*ctl.calls.lock().unwrap(), vec!["poweroff"]);
    // no SoC read at all, only the shunt's voltage: the backstop still acts
    let s3 = StateStore::new();
    s3.update([("victron.battery.voltage", json!(11.4)), ("victron.battery.current", json!(-20.0))]);
    let ctl3 = Ctl::default();
    let mut g3 = guard(json!({"hold_s": 60, "heater_off_v": 12.0, "shutdown_v": 11.6, "heater_wait_s": 0}));
    run(&mut g3, &s3, &ctl3, 0.0).await;
    run(&mut g3, &s3, &ctl3, 61.0).await;
    let sd = s3.get("power.shutdown").unwrap();
    assert!(sd["soc"].is_null() && sd["cause"] == json!("voltage") && sd["lockout_by"] == json!("voltage"), "{sd}");
    assert!(s3.is_true("power.heat_lockout"));
    assert_eq!(*ctl3.calls.lock().unwrap(), vec!["poweroff"]);
}

/// The low-cell guard (owner, 2026-11-28): one weak cell while the pack voltage and the SoC look fine.
#[tokio::test]
async fn a_weak_cell_locks_out_and_powers_off_while_the_pack_looks_fine() {
    let s = StateStore::new();
    let cells = |low: f64| json!([
        {"name": "296", "ok": true, "soc": 40, "voltage": 12.9, "cells": [3.22, 3.23, 3.22, 3.23]},
        {"name": "337", "ok": true, "soc": 41, "voltage": 12.6, "cells": [3.24, low, 3.23, 3.22]}]);
    s.update([
        ("victron.battery.soc", json!(30.0)),
        ("victron.battery.current", json!(-20.0)),
        ("victron.battery.voltage", json!(12.7)),
        ("batteries.ble", cells(2.98)),
    ]);
    let ctl = Ctl::default();
    let mut g = guard(json!({"hold_s": 120, "heater_off_v": 12.0, "shutdown_v": 11.6, "heater_off_cell_v": 3.0,
                             "shutdown_cell_v": 2.9, "heater_wait_s": 0}));
    run(&mut g, &s, &ctl, 0.0).await;
    let sd = s.get("power.shutdown").unwrap();
    assert_eq!((sd["min_cell_v"].clone(), sd["min_cell_battery"].clone()), (json!(2.98), json!("337")));
    run(&mut g, &s, &ctl, 121.0).await;
    assert!(s.is_true("power.heat_lockout"));
    assert_eq!(s.get("power.shutdown").unwrap()["lockout_by"], json!("cell"));
    // the cell sags to 2.88 V: a power-off countdown by the cell, then the power-off
    s.set("batteries.ble", cells(2.88));
    run(&mut g, &s, &ctl, 200.0).await;
    let sd = s.get("power.shutdown").unwrap();
    assert_eq!((sd["cause"].clone(), sd["warning"].clone(), sd["in_s"].clone()), (json!("cell"), json!(true), json!(120)));
    run(&mut g, &s, &ctl, 321.0).await;
    assert_eq!(*ctl.calls.lock().unwrap(), vec!["poweroff"]);
    // not configured: the same weak cell does nothing
    let ctl2 = Ctl::default();
    let mut off = guard(json!({"hold_s": 60}));
    for t in [0.0, 61.0, 200.0] {
        run(&mut off, &s, &ctl2, t).await;
    }
    assert!(ctl2.calls.lock().unwrap().is_empty());
}

/// The cell lines' own, shorter hold (owner, 2026-11-28: lines close to the BMS's 2.7 V cut-off).
#[tokio::test]
async fn the_cell_power_off_has_its_own_shorter_hold() {
    let s = StateStore::new();
    s.update([
        ("victron.battery.soc", json!(20.0)),
        ("victron.battery.current", json!(-30.0)),
        ("victron.battery.voltage", json!(12.4)),
        ("batteries.ble", json!([{"name": "401", "ok": true, "cells": [3.0, 2.79, 3.0, 3.01]}])),
    ]);
    let ctl = Ctl::default();
    let mut g = guard(json!({"hold_s": 120, "heater_off_cell_v": 2.85, "shutdown_cell_v": 2.8, "cell_hold_s": 30, "heater_wait_s": 0}));
    run(&mut g, &s, &ctl, 0.0).await;
    assert_eq!(s.get("power.shutdown").unwrap()["in_s"], json!(30));
    run(&mut g, &s, &ctl, 31.0).await;
    assert!(s.is_true("power.heat_lockout"), "the heater line on the same 30 s hold");
    assert_eq!(*ctl.calls.lock().unwrap(), vec!["poweroff"]);
}

/// The burndown test (owner, 2026-11-28): the -1 % SoC lines never fire, even at 0 %; the dry run runs the power-off
/// sequence (heaters off first) but never powers off, and re-arms once the bank isn't low.
#[tokio::test]
async fn the_burndown_test_lines_and_the_power_off_dry_run() {
    let s = StateStore::new();
    s.update([
        ("victron.battery.soc", json!(0.0)),
        ("victron.battery.current", json!(-130.0)),
        ("victron.battery.voltage", json!(12.3)),
        ("batteries.ble", json!([{"name": "296", "ok": true, "cells": [3.05, 3.06, 3.05, 3.04]}])),
        ("climate.rixens.live", json!(true)),
        ("climate.rixens.state", json!("standby")),
        ("climate.rixens.electric", json!("active")),
        ("climate.rixens.sources", json!(["electric"])),
    ]);
    let ctl = Ctl::default();
    let cfg = json!({"heater_off_soc": -1, "shutdown_soc": -1, "hold_s": 120, "heater_off_cell_v": 2.85, "shutdown_cell_v": 2.8,
                     "cell_hold_s": 30, "heater_wait_s": 0, "poweroff_dry_run": true});
    let mut g = guard(cfg);
    for t in [0.0, 130.0, 300.0] {
        run(&mut g, &s, &ctl, t).await;
    }
    assert!(s.is_false("power.heat_lockout") && ctl.log.lock().unwrap().is_empty(), "0 % shunt SoC: the -1 % lines don't fire");
    assert_eq!(s.get("power.shutdown").unwrap()["dry_run"], json!(true));
    // the weakest cell reaches 2.85 V: heat locked out, the electric element turned off by the guard
    s.set("batteries.ble", json!([{"name": "296", "ok": true, "cells": [2.95, 2.84, 2.96, 2.95]}]));
    run(&mut g, &s, &ctl, 400.0).await;
    run(&mut g, &s, &ctl, 431.0).await;
    assert!(s.is_true("power.heat_lockout"));
    assert_eq!(*ctl.log.lock().unwrap(), vec![("mcs7".to_string(), "electric".to_string(), json!(false), "auto:low-battery".to_string())]);
    // 2.80 V for the cell hold: the power-off sequence runs, but no power-off
    s.update([("batteries.ble", json!([{"name": "296", "ok": true, "cells": [2.9, 2.79, 2.9, 2.9]}])),
              ("climate.rixens.electric", json!("off")), ("climate.rixens.sources", json!([]))]);
    run(&mut g, &s, &ctl, 500.0).await;
    run(&mut g, &s, &ctl, 531.0).await;
    let sd = s.get("power.shutdown").unwrap();
    assert_eq!((sd["cause"].clone(), sd["in_s"].clone(), sd["would_power_off_t"].clone()), (json!("cell"), json!(0), json!(531.0)));
    assert!(ctl.calls.lock().unwrap().is_empty(), "never powers off in the dry run");
    run(&mut g, &s, &ctl, 560.0).await;
    assert!(ctl.calls.lock().unwrap().is_empty());
    // charging: re-armed, no would-power-off
    s.set("victron.battery.current", json!(60.0));
    run(&mut g, &s, &ctl, 600.0).await;
    assert!(s.get("power.shutdown").unwrap()["would_power_off_t"].is_null() && !g.done);
}
