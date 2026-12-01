//! `aetherrv-derive`: derived values (ARCHITECTURE.md §2).
//!
//! * energy (`src/aetherrv/energy.py`, every 1 s): `energy.alternator.power`, `energy.alternator.source`,
//!   `energy.dc.load` (the logic is `proto_n2k::energy::derive`), `energy.dc.load_a`, the time to go
//!   `energy.battery.to_go_s` / `.to_go_dir` ([`togo`]), the bank's figures for the Energy headline
//!   (`energy.bank.*`, the Lynx Shunt's, else the batteries': [`bank`]), and the battery records for history
//!   ([`derive_battery_log`]).
//! * the cabin average (`aetherrv_core::climate`, every 2 s), only with `[climate] cabin_source = "average"`:
//!   `climate.cabin.temp`, `.humidity`, `.source`, `.front_temp` (front Ruuvi), `.rear_ruuvi_temp` (rear Ruuvi),
//!   `.rear_temp` (the MCS7's sensor by the bed).
//!
//! Inputs come from other services over the bus; an input whose owner is down reads as unknown (None), exactly
//! like a missing key in Python.

pub mod togo;

use aetherrv_core::bus::{Bus, BusOptions};
use aetherrv_core::climate::{self, Sensor};
use aetherrv_core::config::Cfg;
use aetherrv_core::num::jof;
use aetherrv_core::state::{StateStore, StateView};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// s. The Cerbo republishes a Ruuvi only when the value changes, so allow quiet spells.
pub const FRONT_STALE: f64 = climate::RUUVI_STALE;
/// s since the last successful MCS7 poll (`climate.rixens.updated`).
pub const REAR_STALE: f64 = climate::MCS7_STALE;

/// What the cabin average reads.
pub const CABIN_INPUTS: [&str; 9] = climate::INPUTS;

/// What the energy figures read (from `batteries.ble` on, for the time to go, [`togo`], and its records).
pub const ENERGY_INPUTS: [&str; 12] = [
    "victron.alternator.power",
    "alternator.power",
    "victron.dc.load",
    "victron.battery.current",
    "victron.battery.voltage",
    "alternator.current",
    "batteries.ble",
    "batteries.ble.current",
    "victron.battery.ttg",
    "victron.vebus.state",
    "victron.batteries",
    "victron.connected",
];

/// The bank's figures ([`togo::Bank`]): the Lynx Shunt's while the Cerbo is connected, the shunt's readings are live
/// (`shunt_live`, [`togo::Liveness`]) and it reports its SoC, consumed Ah and capacity; else the batteries' own;
/// `None` with neither.
pub fn bank(state: &dyn StateView, shunt_live: bool) -> Option<togo::Bank> {
    let rows = match state.get("batteries.ble") {
        Some(Value::Array(r)) => r,
        _ => vec![],
    };
    let monitor = state.get("victron.batteries");
    let field = |f: &str| shunt_field(monitor.as_ref(), f);
    let connected = state.get("victron.connected").and_then(|v| v.as_bool()) != Some(false);
    (connected && shunt_live)
        .then(|| togo::from_shunt(field("Soc"), field("ConsumedAmphours"), field("Settings/Battery/Capacity")))
        .flatten()
        .or_else(|| {
            togo::bank_ah(&rows).map(|(left_ah, to_full_ah)| togo::Bank { basis: "batteries", soc: None, left_ah, to_full_ah, capacity_ah: None })
        })
}

/// `energy.battery.to_go_s` / `energy.battery.to_go_dir` for one loop step: the bank current (the shunt's, else the
/// batteries' sum) into the running average, then [`togo::to_go`] on the bank's Ah ([`bank`]); nothing while the
/// MultiPlus holds the bank in Float or Storage (the average keeps running). No current at all clears the average.
/// Also the bank's figures for the Energy headline, `energy.bank.basis` ("shunt" / "batteries"), `.soc` (the shunt's;
/// null on the batteries' basis), `.left_ah`, `.to_full_ah`, `.capacity_ah` (the shunt's setting), and, unchanged,
/// the batteries' own `energy.battery.left_ah` / `.to_full_ah` / `.soc_min` / `.soc_max` (history keeps those).
pub fn derive_to_go(state: &dyn StateView, track: &mut togo::Track, now: f64) -> Vec<(String, Value)> {
    let avg = &mut track.avg;
    let num = |k: &str| state.get(k).and_then(|v| v.as_f64());
    let amps = num("victron.battery.current").or_else(|| num("batteries.ble.current"));
    let a = match amps {
        Some(i) => Some(avg.add(i, now)),
        None => {
            avg.clear();
            None
        }
    };
    let rows = match state.get("batteries.ble") {
        Some(Value::Array(r)) => r,
        _ => vec![],
    };
    let ah = togo::bank_ah(&rows);
    let monitor = state.get("victron.batteries").and_then(|l| match l {
        Value::Array(list) => list.into_iter().find(|b| b.get("kind").and_then(Value::as_str) == Some("monitor")),
        _ => None,
    });
    let b = bank(state, track.shunt.tick(monitor.as_ref(), now));
    let holding = togo::charger_holding(num("victron.vebus.state"));
    let (secs, dir) = togo::to_go(a, b.map(|b| (b.left_ah, b.to_full_ah)), num("victron.battery.ttg"), holding);
    let r1 = |x: f64| aetherrv_core::num::round(x, 1);
    let socs = togo::soc_range(&rows);
    // also recorded by history (owner, 2026-11-27): to learn this van's end-of-charge taper from its own charges
    vec![
        ("energy.battery.to_go_s".into(), secs),
        ("energy.battery.to_go_dir".into(), dir),
        ("energy.battery.left_ah".into(), jof(ah.map(|x| aetherrv_core::num::round(x.0, 1)))),
        ("energy.battery.to_full_ah".into(), jof(ah.map(|x| aetherrv_core::num::round(x.1, 1)))),
        ("energy.battery.soc_min".into(), jof(socs.map(|x| x.0))),
        ("energy.battery.soc_max".into(), jof(socs.map(|x| x.1))),
        ("energy.bank.basis".into(), b.map_or(Value::Null, |b| json!(b.basis))),
        ("energy.bank.soc".into(), jof(b.and_then(|b| b.soc).map(|x| aetherrv_core::num::round(x, 2)))),
        ("energy.bank.left_ah".into(), jof(b.map(|b| r1(b.left_ah)))),
        ("energy.bank.to_full_ah".into(), jof(b.map(|b| r1(b.to_full_ah)))),
        ("energy.bank.capacity_ah".into(), jof(b.and_then(|b| b.capacity_ah))),
    ]
}

/// How many batteries' cell spreads are published (`energy.battery.cell_spread_mv_1` …), in config order: the
/// EPOCH B12460A allows at most 4 in parallel.
pub const CELL_SPREAD_PACKS: usize = 4;

/// The battery records history keeps (owner, 2026-11-28), to settle whether a 13.9 V charge cap and the Lynx Shunt
/// keep the state of charge trustworthy:
/// * `energy.battery.cell_spread_mv_1` … `_4`: each battery's cell spread (max − min, mV), to read at the end of each
///   Absorption (does balancing keep up at 13.9 V?);
/// * `energy.battery.min_cell_v`: the lowest cell of any battery (with the shunt's count: the curve near empty);
/// * `energy.battery.charge_blocked`: how many batteries' BMSs have their charge switch open (their full-charge
///   protection trips above 14.0 V at low current);
/// * `energy.battery.shunt_consumed_ah`, `.shunt_since_full_s`, `.shunt_syncs`: the Lynx Shunt's own count, time since
///   its last full charge and its automatic-sync counter (how often it really reaches full);
/// * `energy.battery.count_gap_ah`: the batteries' own Ah left minus the shunt's (capacity + consumed): how far their
///   count strays (they can't see small currents), day by day.
pub fn derive_battery_log(state: &dyn StateView) -> Vec<(String, Value)> {
    let rows = match state.get("batteries.ble") {
        Some(Value::Array(r)) => r,
        _ => vec![],
    };
    let ok = |r: &Value| r.get("ok").and_then(Value::as_bool) == Some(true);
    let mut out: Vec<(String, Value)> = (0..CELL_SPREAD_PACKS)
        .map(|i| {
            let mv = rows.get(i).filter(|r| ok(r)).and_then(|r| r.get("cell_delta_mv")).and_then(Value::as_f64);
            (format!("energy.battery.cell_spread_mv_{}", i + 1), jof(mv))
        })
        .collect();
    let reporting: Vec<&Value> = rows.iter().filter(|r| ok(r)).collect();
    // the lowest cell of any battery reporting (owner, 2026-11-28: to set the low-cell lines from this bank's own
    // curve near empty, with the shunt's count beside it)
    let min_cell = reporting
        .iter()
        .filter_map(|r| r.get("cells").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_f64)
        .filter(|c| *c > 0.5)
        .fold(None, |m: Option<f64>, c| Some(m.map_or(c, |m| m.min(c))));
    out.push(("energy.battery.min_cell_v".into(), jof(min_cell)));
    let blocked = (!reporting.is_empty())
        .then(|| reporting.iter().filter(|r| r.get("charge_fet").and_then(Value::as_bool) == Some(false)).count());
    out.push(("energy.battery.charge_blocked".into(), json!(blocked)));
    let monitor = state.get("victron.batteries");
    let field = |f: &str| shunt_field(monitor.as_ref(), f);
    let consumed = field("ConsumedAmphours").map(|c| aetherrv_core::num::round(c, 1));
    out.push(("energy.battery.shunt_consumed_ah".into(), jof(consumed)));
    out.push(("energy.battery.shunt_since_full_s".into(), jof(field("History/TimeSinceLastFullCharge"))));
    out.push(("energy.battery.shunt_syncs".into(), jof(field("History/AutomaticSyncs"))));
    let gap = match (togo::bank_ah(&rows), field("Settings/Battery/Capacity"), consumed) {
        (Some((left, _)), Some(cap), Some(c)) if cap > 0.0 => Some(aetherrv_core::num::round(left - (cap + c), 1)),
        _ => None,
    };
    out.push(("energy.battery.count_gap_ah".into(), jof(gap)));
    out
}

/// A field of the first battery monitor (the Lynx Shunt, `kind` "monitor") in `victron.batteries`.
pub fn shunt_field(batteries: Option<&Value>, field: &str) -> Option<f64> {
    let Some(Value::Array(list)) = batteries else { return None };
    list.iter()
        .filter(|b| b.get("kind").and_then(Value::as_str) == Some("monitor"))
        .find_map(|b| b.get(field).and_then(Value::as_f64))
}

/// Cabin temperature as the mean of the fresh sensors out of the front Ruuvi, the rear Ruuvi (when configured) and
/// the MCS7's own sensor at the back by the bed (owner, 2026-11-27); a missing or stale one is left out. With no
/// rear Ruuvi this is the front + MCS7 mean, as before.
pub fn derive_cabin(state: &dyn StateView, now: f64) -> Vec<(String, Value)> {
    let (temp, humidity, used) = climate::cabin(state, now);
    let source = match used.as_slice() {
        [] => Value::Null,
        [one] => json!(one.sensor.source()),
        _ => json!("average"),
    };
    let raw = |s: Sensor, k: &str| {
        if used.iter().any(|r| r.sensor == s) { state.get(k).unwrap_or(Value::Null) } else { Value::Null }
    };
    vec![
        ("climate.cabin.temp".into(), jof(temp)),
        ("climate.cabin.humidity".into(), jof(humidity)),
        ("climate.cabin.source".into(), source),
        ("climate.cabin.front_temp".into(), raw(Sensor::Front, "climate.cabin_front.temp")),
        ("climate.cabin.rear_temp".into(), raw(Sensor::Mcs7, "climate.rixens.cabin_c")),
        ("climate.cabin.rear_ruuvi_temp".into(), raw(Sensor::Rear, "climate.cabin_rear.temp")),
    ]
}

/// The energy figures (Python `energy.derive`), plus `energy.dc.load_a` (owner, 2026-11-27): the DC loads' current, from
/// that same corrected power over the battery voltage (the Cerbo's own DC-system current is wrong while the
/// alternator is measured over N2K), 1 decimal; unknown without both.
pub fn derive_energy(state: &dyn StateView) -> Vec<(String, Value)> {
    let mut out = proto_n2k::energy::derive(|k| state.get(k));
    let load = out.iter().find(|(k, _)| k == "energy.dc.load").and_then(|(_, v)| v.as_f64());
    let volts = state.get("victron.battery.voltage").and_then(|v| v.as_f64());
    let amps = match (load, volts) {
        (Some(p), Some(v)) if v >= 5.0 => json!(aetherrv_core::num::round(p / v, 1)),
        _ => Value::Null,
    };
    out.push(("energy.dc.load_a".into(), amps));
    out
}

pub struct Options {
    pub bus_socket: Option<PathBuf>,
    pub energy_period: Duration,
    pub cabin_period: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options { bus_socket: None, energy_period: Duration::from_secs(1), cabin_period: Duration::from_secs(2) }
    }
}

fn owner(key: &str, cabin_source: &str) -> Option<String> {
    aetherrv_core::names::owner_of(key, cabin_source, &|_| None)
}

/// Run the service until SIGTERM/SIGINT.
pub async fn run(cfg: Cfg, opts: Options) -> anyhow::Result<()> {
    let state = Arc::new(StateStore::new());
    let mut bo = BusOptions::new(aetherrv_core::names::DERIVE);
    if let Some(s) = opts.bus_socket.clone() {
        bo = bo.socket(s);
    }
    let cabin_source = cfg.at("climate").str("cabin_source", "victron");
    let average = cabin_source == "average";
    let bus = Bus::start(bo, state.clone());
    // Every subscription and `serve` right after `Bus::start`, before the first CONNACK can arrive: core's
    // `subscribe_filter` loses a filter added while a connect is in progress (`on_connect` copies the filter list
    // before it sets `connected`), and this way the command topic is subscribed before our status says "up".
    let cabin: &[&str] = if average { &CABIN_INPUTS } else { &[] };
    for k in ENERGY_INPUTS.iter().chain(cabin) {
        if let Some(o) = owner(k, &cabin_source) {
            bus.subscribe_state(&o, k).await;
        }
    }
    let view: Arc<dyn StateView> = bus.remote().clone();
    aetherrv_core::notify::ready();
    aetherrv_core::notify::spawn_runtime_watchdog();
    {
        let (st, view) = (state.clone(), view.clone());
        tokio::spawn(async move {
            let mut track = togo::Track::default();
            loop {
                let mut out = derive_energy(&*view);
                out.extend(derive_to_go(&*view, &mut track, aetherrv_core::clock::boottime_s()));
                out.extend(derive_battery_log(&*view));
                st.update(out);
                tokio::time::sleep(opts.energy_period).await;
            }
        });
    }
    if average {
        tracing::info!("derive: cabin temperature = the average of the front and rear sensors");
        let (st, view) = (state.clone(), view.clone());
        tokio::spawn(async move {
            loop {
                st.update(derive_cabin(&*view, aetherrv_core::clock::now_s()));
                tokio::time::sleep(opts.cabin_period).await;
            }
        });
    }
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = term.recv() => {},
        _ = tokio::signal::ctrl_c() => {},
    }
    aetherrv_core::notify::stopping();
    bus.shutdown().await;
    Ok(())
}
