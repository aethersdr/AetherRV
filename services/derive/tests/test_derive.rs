//! The Python cabin-average test (tests/test_core.py), plus the service on a private broker.

use aetherrv_core::bus::{Bus, BusOptions};
use aetherrv_core::config::Cfg;
use aetherrv_core::state::{StateStore, StateView};
use aetherrv_core::testutil::{Broker, eventually};
use aetherrv_derive::{Options, derive_cabin};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// py: tests/test_core.py::test_cabin_average_of_front_ruuvi_and_rear_mcs7
#[test]
fn test_cabin_average_of_front_ruuvi_and_rear_mcs7() {
    let s = StateStore::new();
    let now = aetherrv_core::clock::now_s();
    s.update([
        ("climate.cabin_front.temp", json!(21.2)),
        ("climate.cabin_front.humidity", json!(33.3)),
        ("victron.connected", json!(true)),
        ("climate.rixens.cabin_c", json!(15.6)),
        ("climate.rixens.cabin_rh", json!(42.5)),
        ("climate.rixens.live", json!(true)),
        ("climate.rixens.updated", json!(now)),
    ]);
    s.update(derive_cabin(&s, now));
    assert!(s.get("climate.cabin.temp") == Some(json!(18.4)) && s.get("climate.cabin.humidity") == Some(json!(37.9)));
    assert_eq!(s.get("climate.cabin.source"), Some(json!("average")));
    assert_eq!((s.get("climate.cabin.front_temp"), s.get("climate.cabin.rear_temp")), (Some(json!(21.2)), Some(json!(15.6))));
    // MCS7 stale → front alone
    s.update(derive_cabin(&s, now + 120.0));
    assert!(s.get("climate.cabin.temp") == Some(json!(21.2)) && s.get("climate.cabin.source") == Some(json!("front")));
    // Cerbo gone too → nothing
    s.set("victron.connected", json!(false));
    s.update(derive_cabin(&s, now + 120.0));
    assert!(s.get("climate.cabin.temp") == Some(Value::Null) && s.get("climate.cabin.source") == Some(Value::Null));
}

/// The front value's age is the publisher's: a Ruuvi reading older than 15 min is stale even though it was just
/// received over the bus (ARCHITECTURE.md §4.3).
#[test]
fn front_sensor_older_than_15_min_is_not_used() {
    let s = StateStore::new();
    let now = aetherrv_core::clock::now_s();
    s.set_at("climate.cabin_front.temp", json!(21.2), ((now - 16.0 * 60.0) * 1000.0) as i64);
    s.update([("climate.rixens.cabin_c", json!(15.6)), ("climate.rixens.updated", json!(now))]);
    let out: std::collections::HashMap<String, Value> = derive_cabin(&s, now).into_iter().collect();
    assert_eq!((out["climate.cabin.temp"].clone(), out["climate.cabin.source"].clone()), (json!(15.6), json!("rear")));
    assert_eq!(out["climate.cabin.front_temp"], Value::Null);
}

/// With the rear Ruuvi (owner, 2026-11-27): the mean of all three fresh sensors, each shown on its own key; one that
/// goes stale is left out.
#[test]
fn cabin_mean_of_front_and_rear_ruuvis_and_the_mcs7() {
    let s = StateStore::new();
    let now = aetherrv_core::clock::now_s();
    s.update([
        ("climate.cabin_front.temp", json!(5.25)),
        ("climate.cabin_front.humidity", json!(51.5)),
        ("climate.cabin_rear.temp", json!(8.71)),
        ("climate.cabin_rear.humidity", json!(41.6)),
        ("victron.connected", json!(true)),
        ("climate.rixens.cabin_c", json!(5.61)),
        ("climate.rixens.cabin_rh", json!(49.0)),
        ("climate.rixens.live", json!(true)),
        ("climate.rixens.updated", json!(now)),
    ]);
    let out: std::collections::HashMap<String, Value> = derive_cabin(&s, now).into_iter().collect();
    assert_eq!((out["climate.cabin.temp"].clone(), out["climate.cabin.humidity"].clone()), (json!(6.52), json!(47.37)));
    assert_eq!(out["climate.cabin.source"], json!("average"));
    let shown = ["front_temp", "rear_ruuvi_temp", "rear_temp"].map(|k| out[&format!("climate.cabin.{k}")].clone());
    assert_eq!(shown, [json!(5.25), json!(8.71), json!(5.61)]);
    // the MCS7 stale → the two Ruuvis
    let out: std::collections::HashMap<String, Value> = derive_cabin(&s, now + 120.0).into_iter().collect();
    assert_eq!((out["climate.cabin.temp"].clone(), out["climate.cabin.rear_temp"].clone()), (json!(6.98), Value::Null));
    // the rear Ruuvi alone
    s.set_at("climate.cabin_front.temp", json!(5.25), ((now - 16.0 * 60.0) * 1000.0) as i64);
    let out: std::collections::HashMap<String, Value> = derive_cabin(&s, now + 120.0).into_iter().collect();
    assert_eq!((out["climate.cabin.temp"].clone(), out["climate.cabin.source"].clone()), (json!(8.71), json!("rear_ruuvi")));
}

fn publisher(broker: &Broker, name: &str) -> (Arc<StateStore>, Bus) {
    let st = Arc::new(StateStore::new());
    let b = Bus::start(BusOptions::new(name).socket(&broker.socket), st.clone());
    (st, b)
}

/// The service reads the Cerbo, the MCS7 and the N2K alternator over the bus and publishes the derived keys; a
/// down input owner reads as unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_derives_from_the_bus() {
    let broker = Broker::start(false);
    let (vst, _v) = publisher(&broker, "victron");
    let (rst, _r) = publisher(&broker, "rixens");
    let (nst, _n) = publisher(&broker, "n2k");
    let now = aetherrv_core::clock::now_s();
    vst.update([
        ("climate.cabin_front.temp", json!(21.2)),
        ("climate.cabin_front.humidity", json!(33.3)),
        ("victron.connected", json!(true)),
        ("victron.dc.load", json!(-480.0)),
        ("victron.battery.current", json!(30.0)),
        ("victron.battery.voltage", json!(13.6)),
    ]);
    rst.update([
        ("climate.rixens.cabin_c", json!(15.6)),
        ("climate.rixens.cabin_rh", json!(42.5)),
        ("climate.rixens.live", json!(true)),
        ("climate.rixens.updated", json!(now + 30.0)),
    ]);
    nst.update([("alternator.power", json!(540.0)), ("alternator.current", json!(40.0))]);
    let cfg = Cfg::parse("[climate]\ncabin_source = \"average\"\n").unwrap();
    let opts = Options { bus_socket: Some(broker.socket.clone()), energy_period: Duration::from_millis(100), cabin_period: Duration::from_millis(100) };
    let svc = tokio::spawn(aetherrv_derive::run(cfg, opts));
    let (_ust, ui) = publisher(&broker, "gateway");
    ui.subscribe_state("derive", "#").await;
    let view = ui.remote().clone();
    let is = |k: &str, v: Value| view.get(k) == Some(v);
    assert!(eventually(Duration::from_secs(10), || is("climate.cabin.temp", json!(18.4)) && is("climate.cabin.source", json!("average"))).await);
    assert!(eventually(Duration::from_secs(5), || is("energy.alternator.power", json!(540.0)) && is("energy.alternator.source", json!("n2k"))).await);
    assert!(is("energy.dc.load", json!(0.0)), "max(0, (30 - 40) × 13.6)");
    nst.set("alternator.current", json!(20.0));
    assert!(eventually(Duration::from_secs(5), || is("energy.dc.load", json!(136.0))).await);
    svc.abort();
}

/// The DC loads' current for the Energy tile (owner, 2026-11-27): the same corrected power over the battery voltage.
#[test]
fn dc_loads_current_from_the_corrected_power() {
    let s = StateStore::new();
    s.update([("victron.dc.load", json!(120)), ("victron.battery.voltage", json!(13.28))]);
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_energy(&s).into_iter().collect();
    assert_eq!((out["energy.dc.load"].clone(), out["energy.dc.load_a"].clone()), (json!(120), json!(9.0)));
    // the alternator measured over N2K: the Cerbo's figure is replaced, and the current follows it
    s.update([("alternator.power", json!(500)), ("alternator.current", json!(37.0)), ("victron.battery.current", json!(47.0))]);
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_energy(&s).into_iter().collect();
    assert_eq!((out["energy.dc.load"].clone(), out["energy.dc.load_a"].clone()), (json!(132.8), json!(10.0)));
    // no battery voltage: unknown
    s.set("victron.battery.voltage", Value::Null);
    assert_eq!(aetherrv_derive::derive_energy(&s).into_iter().find(|(k, _)| k == "energy.dc.load_a").unwrap().1, Value::Null);
}

/// Time to go and the figures history records to learn the end-of-charge taper (owner, 2026-11-27).
#[test]
fn time_to_go_and_the_charge_figures() {
    let s = StateStore::new();
    s.update([
        ("victron.battery.current", json!(65.8)),
        ("batteries.ble", json!([
            {"ok": true, "remaining_ah": 390.0, "soc": 86}, {"ok": true, "remaining_ah": 392.0, "soc": 86},
            {"ok": true, "remaining_ah": 412.0, "soc": 92}, {"ok": true, "remaining_ah": 451.0, "soc": 100}])),
    ]);
    let mut avg = aetherrv_derive::togo::Track::default();
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_to_go(&s, &mut avg, 100.0).into_iter().collect();
    // 63.5 + 63.8 + 35.8 + 0 = 163.1 Ah to full at 65.8 A = 148.7 min → 149 min
    assert_eq!((out["energy.battery.to_go_s"].clone(), out["energy.battery.to_go_dir"].clone()), (json!(8940), json!("full")));
    assert_eq!((out["energy.battery.left_ah"].clone(), out["energy.battery.to_full_ah"].clone()), (json!(1645.0), json!(163.1)));
    assert_eq!((out["energy.battery.soc_min"].clone(), out["energy.battery.soc_max"].clone()), (json!(86.0), json!(100.0)));
}

#[test]
fn no_time_to_go_while_the_multiplus_holds_the_bank_and_the_shunts_count_recorded() {
    // the van at 08:00 on 11-28: all four batteries full, the MultiPlus in Float, the bank settling at about −5 A
    let full = json!([
        {"ok": true, "remaining_ah": 461.8, "soc": 100}, {"ok": true, "remaining_ah": 462.3, "soc": 100},
        {"ok": true, "remaining_ah": 464.9, "soc": 100}, {"ok": true, "remaining_ah": 466.4, "soc": 100}]);
    let s = StateStore::new();
    s.update([
        ("victron.battery.current", json!(-5.0)),
        ("victron.vebus.state", json!(5)),
        ("batteries.ble", full.clone()),
        ("victron.batteries", json!([
            {"kind": "monitor", "ProductName": "Lynx Shunt 1000A VE.Can", "ConsumedAmphours": -3.4000000953674316},
            {"kind": "bms", "ConsumedAmphours": null}])),
    ]);
    let mut avg = aetherrv_derive::togo::Track::default();
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_to_go(&s, &mut avg, 100.0).into_iter().collect();
    assert_eq!((out["energy.battery.to_go_s"].clone(), out["energy.battery.to_go_dir"].clone()), (Value::Null, Value::Null));
    assert_eq!(out["energy.battery.left_ah"], json!(1855.4), "the charge figures are still published");
    // Storage too; inverting (shore gone) counts down again, from the same running average
    s.update([("victron.vebus.state", json!(6))]);
    assert_eq!(aetherrv_derive::derive_to_go(&s, &mut avg, 130.0)[0].1, Value::Null);
    s.update([("victron.vebus.state", json!(9))]);
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_to_go(&s, &mut avg, 160.0).into_iter().collect();
    assert_eq!(out["energy.battery.to_go_dir"], json!("empty"));
}

#[test]
fn the_bank_on_the_shunt_while_the_cerbo_is_connected_else_the_batteries() {
    // the van in the burndown's recharge (owner, 2026-12-01: the Energy figures from the shunt): the shunt says
    // 30.5 Ah to put back, the batteries already 100 %
    let full = json!([
        {"ok": true, "remaining_ah": 461.8, "soc": 100}, {"ok": true, "remaining_ah": 462.3, "soc": 100},
        {"ok": true, "remaining_ah": 464.9, "soc": 100}, {"ok": true, "remaining_ah": 466.4, "soc": 100}]);
    let s = StateStore::new();
    s.update([
        ("victron.connected", json!(true)),
        ("victron.battery.current", json!(42.3)),
        ("victron.vebus.state", json!(4)),
        ("batteries.ble", full),
        ("victron.batteries", json!([
            {"kind": "monitor", "Soc": 98.45999908447266, "ConsumedAmphours": -30.5, "Settings/Battery/Capacity": 1840},
            {"kind": "bms", "Soc": 100.0, "ConsumedAmphours": null}])),
    ]);
    let mut avg = aetherrv_derive::togo::Track::default();
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_to_go(&s, &mut avg, 100.0).into_iter().collect();
    assert_eq!(out["energy.bank.basis"], json!("shunt"));
    assert_eq!(out["energy.bank.soc"], json!(98.46));
    assert_eq!((out["energy.bank.left_ah"].clone(), out["energy.bank.to_full_ah"].clone()), (json!(1809.5), json!(30.5)));
    assert_eq!(out["energy.bank.capacity_ah"], json!(1840.0));
    // 30.5 Ah at 42.3 A = 43.3 min → 43 min to full (the batteries' own figures would say nothing: all 100 %)
    assert_eq!((out["energy.battery.to_go_s"].clone(), out["energy.battery.to_go_dir"].clone()), (json!(2580), json!("full")));
    assert_eq!((out["energy.battery.left_ah"].clone(), out["energy.battery.to_full_ah"].clone()), (json!(1855.4), json!(0.0)),
        "the batteries' own figures are still published, unchanged");
    // the shunt's readings frozen for over 5 minutes with the Cerbo still connected (a device gone from its VE.Can):
    // the batteries' figures; a new reading brings the shunt back
    let out: std::collections::HashMap<String, Value> =
        aetherrv_derive::derive_to_go(&s, &mut avg, 100.0 + aetherrv_derive::togo::SHUNT_STALE_S + 1.0).into_iter().collect();
    assert_eq!(out["energy.bank.basis"], json!("batteries"));
    s.update([("victron.batteries", json!([
        {"kind": "monitor", "Soc": 98.47, "ConsumedAmphours": -30.3, "Settings/Battery/Capacity": 1840},
        {"kind": "bms", "Soc": 100.0, "ConsumedAmphours": null}]))]);
    let out: std::collections::HashMap<String, Value> =
        aetherrv_derive::derive_to_go(&s, &mut avg, 100.0 + aetherrv_derive::togo::SHUNT_STALE_S + 2.0).into_iter().collect();
    assert_eq!((out["energy.bank.basis"].clone(), out["energy.bank.to_full_ah"].clone()), (json!("shunt"), json!(30.3)));
    // the Cerbo gone (its last values linger): the batteries' figures, and no headline SoC from derive
    s.update([("victron.connected", json!(false))]);
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_to_go(&s, &mut avg, 101.0).into_iter().collect();
    assert_eq!(out["energy.bank.basis"], json!("batteries"));
    assert_eq!((out["energy.bank.soc"].clone(), out["energy.bank.capacity_ah"].clone()), (Value::Null, Value::Null));
    assert_eq!((out["energy.bank.left_ah"].clone(), out["energy.bank.to_full_ah"].clone()), (json!(1855.4), json!(0.0)));
    assert_eq!(out["energy.battery.to_go_s"], Value::Null, "full on the batteries' count");
    // the shunt without its capacity setting: the batteries too; nothing at all: nulls
    s.update([("victron.connected", json!(true)),
        ("victron.batteries", json!([{"kind": "monitor", "Soc": 98.4, "ConsumedAmphours": -30.5}]))]);
    assert_eq!(aetherrv_derive::bank(&s, true).unwrap().basis, "batteries");
    let empty = StateStore::new();
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_to_go(&empty, &mut avg, 102.0).into_iter().collect();
    assert_eq!((out["energy.bank.basis"].clone(), out["energy.bank.left_ah"].clone()), (Value::Null, Value::Null));
}

#[test]
fn the_battery_records_for_history() {
    // the van on 11-28 in Float: four batteries, one out of balance and one with its charge switch open
    let s = StateStore::new();
    s.update([
        ("batteries.ble", json!([
            {"ok": true, "remaining_ah": 461.8, "soc": 100, "cell_delta_mv": 11, "charge_fet": true},
            {"ok": true, "remaining_ah": 462.3, "soc": 100, "cell_delta_mv": 6, "charge_fet": false},
            {"ok": false, "remaining_ah": null, "soc": null, "cell_delta_mv": 1, "charge_fet": true},
            {"ok": true, "remaining_ah": 466.4, "soc": 100, "cell_delta_mv": null, "charge_fet": true}])),
        ("victron.batteries", json!([
            {"kind": "monitor", "ConsumedAmphours": -3.4000000953674316, "Settings/Battery/Capacity": 1840,
             "History/TimeSinceLastFullCharge": 3821, "History/AutomaticSyncs": 38},
            {"kind": "bms", "ConsumedAmphours": null, "Capacity": 460}])),
    ]);
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_battery_log(&s).into_iter().collect();
    // each battery in config order; one not reporting, or with no cell read yet, is unknown
    let spreads: Vec<Value> = (1..=4).map(|i| out[&format!("energy.battery.cell_spread_mv_{i}")].clone()).collect();
    assert_eq!(spreads, vec![json!(11.0), json!(6.0), Value::Null, Value::Null]);
    assert_eq!(out["energy.battery.charge_blocked"], json!(1), "only the batteries reporting");
    assert!(out["energy.battery.min_cell_v"].is_null(), "no cells in these rows");
    assert_eq!(out["energy.battery.shunt_consumed_ah"], json!(-3.4));
    assert_eq!((out["energy.battery.shunt_since_full_s"].clone(), out["energy.battery.shunt_syncs"].clone()), (json!(3821.0), json!(38.0)));
    // the batteries' 1390.5 Ah (three reporting) scaled to four = 1854.0, against the shunt's 1840 − 3.4 = 1836.6
    assert_eq!(out["energy.battery.count_gap_ah"], json!(17.4));
    // no shunt, no batteries: unknown, not zero
    let empty: std::collections::HashMap<String, Value> = aetherrv_derive::derive_battery_log(&StateStore::new()).into_iter().collect();
    assert!(["energy.battery.charge_blocked", "energy.battery.count_gap_ah", "energy.battery.shunt_syncs", "energy.battery.cell_spread_mv_1"]
        .iter().all(|k| empty[*k].is_null()), "{empty:?}");
}

#[test]
fn the_lowest_cell_for_history() {
    let s = StateStore::new();
    s.update([("batteries.ble", json!([
        {"ok": true, "cells": [3.37, 3.374, 3.38, 3.379]},
        {"ok": false, "cells": [2.5, 2.5, 2.5, 2.5]},
        {"ok": true, "cells": [3.368, 0.0, 3.375, 3.37]}]))]);
    let out: std::collections::HashMap<String, Value> = aetherrv_derive::derive_battery_log(&s).into_iter().collect();
    assert_eq!(out["energy.battery.min_cell_v"], json!(3.368), "only batteries reporting, no 0 V placeholder");
}
