#!/usr/bin/env python3
"""Battery burndown test: recorder + interlock (owner, 2026-11-28; docs/private/burndown-test-plan.md).

Runs ON THE VAN as user aetherrv (a systemd unit, Restart=always). Every --interval s it reads AetherRV's own
/api/state and writes one row to samples.csv; changes go to events.jsonl. Standard library only.

While the test is active (the MultiPlus in Inverter Only, mode 2, or the MCS7 electric element selected) it acts on
its own, through aetherrv-ctl, so the test is safe even when nobody is watching:
  * ABORT (D7): any cell <= 2.80 V while the element is on, any battery temperature >= 45 C or MOS >= 65 C, a BMS
    problem code, any discharge switch open, a battery silent > 120 s while the lowest cell < 3.10 V, a MultiPlus
    overload / temperature alarm or fault (state 2), the inverter stopping for an unknown reason, Victron
    disconnected > 60 s, cabin >= 35 C  ->  element off, MultiPlus On (3), MPPT On (1).
  * LOW-BATTERY FINDING: the MultiPlus's own low-battery alarm (or its inverter stopping with it) -> element off
    only (so the inverter can't restart into it); the test continues at base load. Its pre-alarm is only logged.
  * GATE (D8): below a lowest cell of 3.00 V with the element on, a fall faster than 30 mV/min over 60 s -> element
    off; the test finishes at base load.
  * AUTO-RECHARGE (D3): the power-off line trips (power.shutdown cause "cell" with in_s 0, or the lowest cell
    <= 2.80 V for 30 s while not charging) -> element off, MultiPlus On, MPPT On.
  * PROBES (D4): at shunt SoC 75 / 50 / 25 / 10 % the element off for 120 s, then on again (never after an abort,
    the gate, the recharge, or during a heat lockout).
The flags (probes done, aborted, gated, recharged) persist in recorder-state.json, so a restart doesn't repeat them.
--dry logs the actions without sending them; --replay FILE runs the logic over recorded states (tests).
"""

import argparse
import collections
import csv
import json
import os
import subprocess
import sys
import time
import urllib.request

STATE_URL = "http://127.0.0.1:8080/api/state"
CTL = "/opt/aetherrv-rs/bin/aetherrv-ctl"
NB = 4  # batteries in the CSV (config order)


class Cfg:
    cell_abort = 2.80
    temp_abort = 45.0
    mos_abort = 65.0
    ble_silent_s = 120.0
    ble_silent_below = 3.10
    victron_lost_s = 60.0
    inverter_stop_s = 20.0
    cabin_abort = 35.0
    gate_below = 3.00
    gate_mv_per_min = 30.0
    gate_window_s = 60.0
    probe_socs = (75.0, 50.0, 25.0, 10.0)
    probe_off_s = 120.0
    recharge_cell = 2.80
    recharge_hold_s = 30.0
    action_retry_s = 20.0


def num(v):
    return v if isinstance(v, (int, float)) and not isinstance(v, bool) else None


def cells_of(b):
    return [c for c in (b.get("cells") or []) if num(c) is not None and c > 0.5]


def temps_of(b):
    t = b.get("temps") or []
    return [num(t[i]) if i < len(t) else None for i in range(4)]  # T1, T2, ambient, MOS


def element_selected(s):
    return "electric" in (s.get("climate.rixens.sources") or [])


def notifications(s):
    return [n for n in (s.get("victron.notifications") or []) if isinstance(n, dict) and n.get("active")]


def flat_row(s, now):
    """One CSV row from a state snapshot."""
    bl = s.get("batteries.ble") or []
    sd = s.get("power.shutdown") or {}
    ok_cells = [(c, b.get("name")) for b in bl if b.get("ok") for c in cells_of(b)]
    lo = min(ok_cells) if ok_cells else (None, None)
    r = {
        "t": round(now, 2),
        "bank_v": num(s.get("victron.battery.voltage")), "bank_a": num(s.get("victron.battery.current")),
        "bank_w": num(s.get("victron.battery.power")), "shunt_soc": num(s.get("victron.battery.soc")),
        "shunt_consumed_ah": num(s.get("energy.battery.shunt_consumed_ah")),
        "bms_left_ah": num(s.get("energy.battery.left_ah")), "bms_soc_min": num(s.get("energy.battery.soc_min")),
        "bms_soc_max": num(s.get("energy.battery.soc_max")), "ble_a": num(s.get("batteries.ble.current")),
        "shunt_syncs": num(s.get("energy.battery.shunt_syncs")), "shunt_since_full_s": num(s.get("energy.battery.shunt_since_full_s")),
        "min_cell_v": lo[0], "min_cell_batt": lo[1],
    }
    for i in range(NB):
        b = bl[i] if i < len(bl) else {}
        c = cells_of(b)
        t = temps_of(b)
        p = f"b{i + 1}_"
        r.update({p + "name": b.get("name"), p + "ok": b.get("ok"), p + "v": num(b.get("voltage")), p + "a": num(b.get("current")),
                  p + "soc": num(b.get("soc")), p + "rem": num(b.get("remaining_ah")), p + "age": num(b.get("age"))})
        for j in range(4):
            r[p + f"c{j + 1}"] = c[j] if j < len(c) else None
        r.update({p + "t1": t[0], p + "t2": t[1], p + "tamb": t[2], p + "tmos": t[3], p + "cfet": b.get("charge_fet"),
                  p + "dfet": b.get("discharge_fet"), p + "prob": b.get("problem_code")})
    r.update({
        "vebus_mode": s.get("victron.vebus.mode"), "vebus_state": s.get("victron.vebus.state"),
        "ac_out_w": num(s.get("victron.vebus.ac_out_w")), "ac_in_w": num(s.get("victron.vebus.ac_in_w")),
        "vebus_dc_w": num(s.get("victron.vebus.dc_w")), "ac_load_w": num(s.get("victron.ac.load")),
        "pv_w": num(s.get("victron.pv.power")), "mppt_mode": s.get("victron.mppt.mode"), "mppt_state": s.get("victron.mppt.state"),
        "mcs7_state": s.get("climate.rixens.state"), "mcs7_electric": s.get("climate.rixens.electric"),
        "mcs7_sources": "|".join(s.get("climate.rixens.sources") or []), "mcs7_coolant": num(s.get("climate.rixens.coolant")),
        "mcs7_cabin_c": num(s.get("climate.rixens.cabin_c")), "cabin_c": num(s.get("climate.cabin.temp")),
        "outside_c": num(s.get("climate.outside.temp")), "victron_connected": s.get("victron.connected"),
        "heat_lockout": s.get("power.heat_lockout"), "sd_cause": sd.get("cause"), "sd_in_s": sd.get("in_s"),
        "sd_lockout_by": sd.get("lockout_by"), "sd_warning": sd.get("warning"), "sd_dry_run": sd.get("dry_run"),
        "sd_would_t": sd.get("would_power_off_t"),
        "notif": "|".join(f"{n.get('type')}:{n.get('device')}:{n.get('description')}" for n in notifications(s)),
    })
    return r


class Logic:
    def __init__(self, cfg=Cfg, flags=None):
        self.cfg = cfg
        f = flags or {}
        self.probes_done = set(f.get("probes_done", []))
        self.aborted = f.get("aborted")
        self.gated = f.get("gated")
        self.recharged = f.get("recharged")
        self.lowbatt = f.get("lowbatt")
        self.probe_on_at = f.get("probe_on_at")
        self.cell_hist = collections.deque()
        self.ble_last_ok = {}
        self.last_min_cell = None
        self.batt_last_min = {}
        self.recharge_low_since = None
        self.victron_lost_since = None
        self.inverter_stop_since = None
        self.prev = {}
        self.last_sent = {}
        self.force_abort_at = None  # bench test only

    def flags(self):
        return {"probes_done": sorted(self.probes_done), "aborted": self.aborted, "gated": self.gated,
                "recharged": self.recharged, "lowbatt": self.lowbatt, "probe_on_at": self.probe_on_at}

    def _changes(self, s, now):
        """Events for what changed since the last sample."""
        sd = s.get("power.shutdown") or {}
        bl = s.get("batteries.ble") or []
        watch = {
            "vebus_mode": s.get("victron.vebus.mode"), "vebus_state": s.get("victron.vebus.state"),
            "mppt_mode": s.get("victron.mppt.mode"), "mcs7_electric": s.get("climate.rixens.electric"),
            "mcs7_sources": s.get("climate.rixens.sources"), "mcs7_state": s.get("climate.rixens.state"),
            "heat_lockout": s.get("power.heat_lockout"), "heaters_off": s.get("power.heaters_off"),
            "sd_cause": sd.get("cause"), "sd_counting": sd.get("in_s") is not None, "sd_lockout_by": sd.get("lockout_by"),
            "sd_would_t": sd.get("would_power_off_t"), "sd_warning": sd.get("warning"),
            "notifications": sorted(f"{n.get('type')}:{n.get('device')}:{n.get('description')}" for n in notifications(s)),
            "alerts": sorted(a.get("id") for a in (s.get("alerts.active") or []) if isinstance(a, dict)),
            "batteries_ok": [b.get("ok") for b in bl], "charge_fets": [b.get("charge_fet") for b in bl],
            "discharge_fets": [b.get("discharge_fet") for b in bl], "victron_connected": s.get("victron.connected"),
        }
        ev = []
        for k, v in watch.items():
            if k in self.prev and self.prev[k] != v:
                ev.append({"t": now, "kind": "change", "what": k, "from": self.prev[k], "to": v})
            self.prev[k] = v
        return ev

    def step(self, s, now):
        """-> (events, actions); an action is (device, command, value, why)."""
        c = self.cfg
        ev = self._changes(s, now)
        acts = []
        bl = s.get("batteries.ble") or []
        mode = s.get("victron.vebus.mode")
        vstate = s.get("victron.vebus.state")
        mppt = s.get("victron.mppt.mode")
        elem = element_selected(s)
        lockout = s.get("power.heat_lockout") is True
        amps = num(s.get("victron.battery.current"))
        charging = amps is not None and amps > 1.0
        ok_cells = [x for b in bl if b.get("ok") for x in cells_of(b)]
        min_cell = min(ok_cells) if ok_cells else None
        if min_cell is not None:
            self.last_min_cell = min_cell
            self.cell_hist.append((now, min_cell))
        while self.cell_hist and now - self.cell_hist[0][0] > c.gate_window_s + 5:
            self.cell_hist.popleft()
        for b in bl:
            if b.get("ok"):
                self.ble_last_ok[b.get("name")] = now
                if cells_of(b):
                    self.batt_last_min[b.get("name")] = min(cells_of(b))
            else:
                self.ble_last_ok.setdefault(b.get("name"), now)
        active = mode == 2 or elem

        def all_safe(why):
            a = []
            if elem:
                a.append(("rixens", "electric", False, why))
            if mode != 3:
                a.append(("victron", "inverter_mode", 3, why))
            if mppt != 1:
                a.append(("victron", "mppt_mode", 1, why))
            return a

        if not active:
            return ev, acts

        # D7 abort
        why = []
        if elem and min_cell is not None and min_cell <= c.cell_abort:
            why.append(f"lowest cell {min_cell:.3f} V <= {c.cell_abort} V with the element on")
        for b in bl:
            if not b.get("ok"):
                continue
            t = temps_of(b)
            hot = [x for x in t[:3] if x is not None and x >= c.temp_abort]
            if hot:
                why.append(f"battery {b.get('name')} at {max(hot)} C")
            if t[3] is not None and t[3] >= c.mos_abort:
                why.append(f"battery {b.get('name')} MOS at {t[3]} C")
            if b.get("problem_code"):
                why.append(f"battery {b.get('name')} BMS problem code {b.get('problem_code')}")
            if b.get("discharge_fet") is False:
                why.append(f"battery {b.get('name')} discharge switch open")
        # a silent battery's own last reading counts: it is the one we can't see any more
        lc = min(self.batt_last_min.values()) if self.batt_last_min else None
        for name, t0 in self.ble_last_ok.items():
            if now - t0 > c.ble_silent_s and lc is not None and lc < c.ble_silent_below:
                why.append(f"battery {name} silent {now - t0:.0f} s with the lowest cell at {lc:.3f} V")
        notes = notifications(s)
        low_batt = [n for n in notes if "low batt" in str(n.get("description", "")).lower()]
        bad = [n for n in notes if any(w in str(n.get("description", "")).lower() for w in ("overload", "temperature"))
               and n.get("type") == 1]
        if bad:
            why.append("MultiPlus alarm: " + "; ".join(str(n.get("description")) for n in bad))
        if vstate == 2:
            why.append("MultiPlus fault (state 2)")
        if mode == 2 and vstate == 0 and not low_batt:
            # a mode change can pass through state 0 for a moment: only a stop that lasts counts
            if self.inverter_stop_since is None:
                self.inverter_stop_since = now
            if now - self.inverter_stop_since >= c.inverter_stop_s:
                why.append(f"the inverter stopped (state 0) {now - self.inverter_stop_since:.0f} s with no low-battery alarm")
        else:
            self.inverter_stop_since = None
        if s.get("victron.connected") is False:
            if self.victron_lost_since is None:
                self.victron_lost_since = now
            if now - self.victron_lost_since > c.victron_lost_s:
                why.append(f"Victron disconnected {now - self.victron_lost_since:.0f} s")
        else:
            self.victron_lost_since = None
        if self.force_abort_at is not None and now >= self.force_abort_at:
            why.append("forced (bench test)")
        cabin = num(s.get("climate.cabin.temp"))
        if cabin is None:
            cabin = num(s.get("climate.rixens.cabin_c"))
        if cabin is not None and cabin >= c.cabin_abort:
            why.append(f"cabin {cabin} C")
        if why and not self.aborted:
            self.aborted = {"t": now, "why": why}
            ev.append({"t": now, "kind": "ABORT", "why": why})
        if self.aborted:
            return ev, all_safe("abort")

        # the MultiPlus's own low battery: a finding; element off only
        if low_batt:
            alarm = [n for n in low_batt if n.get("type") == 1]
            if (alarm or (mode == 2 and vstate == 0)) and not self.lowbatt:
                self.lowbatt = {"t": now, "notes": [str(n.get("description")) for n in low_batt], "vebus_state": vstate,
                                "bank_v": num(s.get("victron.battery.voltage")), "min_cell": min_cell}
                self.gated = self.gated or {"t": now, "why": "MultiPlus low battery"}
                ev.append({"t": now, "kind": "LOWBATT_FINDING", **self.lowbatt})
        # D8 gate
        if elem and not self.gated and min_cell is not None and min_cell < c.gate_below:
            old = [x for x in self.cell_hist if now - x[0] >= c.gate_window_s - 3]
            if old:
                t0, c0 = old[-1]
                rate = (c0 - min_cell) * 1000.0 / ((now - t0) / 60.0)
                if rate > c.gate_mv_per_min:
                    self.gated = {"t": now, "why": f"lowest cell falling {rate:.1f} mV/min at {min_cell:.3f} V"}
                    ev.append({"t": now, "kind": "GATE", **self.gated})
        # D3 auto-recharge
        sd = s.get("power.shutdown") or {}
        tripped = sd.get("cause") == "cell" and sd.get("in_s") == 0
        if min_cell is not None and min_cell <= c.recharge_cell and not charging:
            if self.recharge_low_since is None:
                self.recharge_low_since = now
        else:
            self.recharge_low_since = None
        own = self.recharge_low_since is not None and now - self.recharge_low_since >= c.recharge_hold_s
        if not self.recharged and mode == 2 and (tripped or own):
            self.recharged = {"t": now, "by": "power.shutdown" if tripped else "recorder", "min_cell": min_cell,
                              "bank_v": num(s.get("victron.battery.voltage"))}
            ev.append({"t": now, "kind": "RECHARGE", **self.recharged})
        if self.recharged:
            return ev, all_safe("recharge")
        if self.gated and elem:
            acts.append(("rixens", "electric", False, "gate" if not self.lowbatt else "lowbatt"))
            return ev, acts

        # D4 probes
        soc = num(s.get("victron.battery.soc"))
        if self.probe_on_at is not None:
            if now >= self.probe_on_at:
                self.probe_on_at = None
                if not elem and not lockout and mode == 2 and not self.gated:
                    acts.append(("rixens", "electric", True, "probe: back on"))
                    ev.append({"t": now, "kind": "PROBE_ON"})
        elif elem and not lockout and soc is not None:
            crossed = [p for p in c.probe_socs if soc <= p and p not in self.probes_done]
            if crossed:
                p = min(crossed)  # starting part-way down: one probe at the deepest threshold passed
                self.probes_done.update(crossed)
                self.probe_on_at = now + c.probe_off_s
                acts.append(("rixens", "electric", False, f"probe at {p:g} %"))
                ev.append({"t": now, "kind": "PROBE_OFF", "soc": soc, "at": p})
        return ev, acts


def send(dev, cmd, value, dry):
    if dry:
        return {"dry": True}
    try:
        p = subprocess.run([CTL, "cmd", dev, cmd, json.dumps(value), "--client", "burndown-rec", "--timeout", "20"],
                           capture_output=True, text=True, timeout=30)
        return {"rc": p.returncode, "out": (p.stdout or p.stderr).strip()[-300:]}
    except Exception as e:  # noqa: BLE001 - the recorder must keep running
        return {"error": repr(e)}


def get_state():
    with urllib.request.urlopen(STATE_URL, timeout=3) as r:
        return json.load(r)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", help="output directory (samples.csv, events.jsonl, recorder-state.json)")
    ap.add_argument("--interval", type=float, default=2.0)
    ap.add_argument("--dry", action="store_true", help="log actions, don't send them")
    ap.add_argument("--replay", help="JSONL of {t, state}: run the logic (dry) and print events and actions")
    ap.add_argument("--probe-socs", help="bench test: comma-separated probe SoCs (default 75,50,25,10)")
    ap.add_argument("--probe-off-s", type=float, help="bench test: how long a probe keeps the element off")
    ap.add_argument("--force-abort-after", type=float, help="bench test: abort this many seconds after the start")
    a = ap.parse_args()
    if a.probe_socs:
        Cfg.probe_socs = tuple(float(x) for x in a.probe_socs.split(","))
    if a.probe_off_s is not None:
        Cfg.probe_off_s = a.probe_off_s
    if a.replay:
        lg = Logic()
        with open(a.replay) as f:
            for line in f:
                rec = json.loads(line)
                ev, acts = lg.step(rec["state"], rec["t"])
                for e in ev:
                    print(json.dumps(e))
                for x in acts:
                    print(json.dumps({"t": rec["t"], "kind": "action", "device": x[0], "cmd": x[1], "value": x[2], "why": x[3]}))
        return 0
    if not a.out:
        ap.error("--out is required")
    os.makedirs(a.out, exist_ok=True)
    fstate = os.path.join(a.out, "recorder-state.json")
    flags = None
    if os.path.exists(fstate):
        with open(fstate) as f:
            flags = json.load(f)
    lg = Logic(flags=flags)
    if a.force_abort_after is not None:
        lg.force_abort_at = time.time() + a.force_abort_after
    evf = open(os.path.join(a.out, "events.jsonl"), "a", buffering=1)

    def event(e):
        evf.write(json.dumps(e, default=str) + "\n")

    event({"t": time.time(), "kind": "recorder_start", "dry": a.dry, "flags": lg.flags(), "pid": os.getpid()})
    samples = os.path.join(a.out, "samples.csv")
    writer = None
    fh = None
    saved = json.dumps(lg.flags())
    while True:
        t0 = time.time()
        try:
            s = get_state()
        except Exception as e:  # noqa: BLE001
            event({"t": t0, "kind": "state_error", "error": repr(e)})
            time.sleep(a.interval)
            continue
        row = flat_row(s, t0)
        if writer is None:
            new = not os.path.exists(samples) or os.path.getsize(samples) == 0
            fh = open(samples, "a", newline="", buffering=1)
            writer = csv.DictWriter(fh, fieldnames=list(row.keys()), extrasaction="ignore")
            if new:
                writer.writeheader()
        writer.writerow(row)
        ev, acts = lg.step(s, t0)
        for e in ev:
            event(e)
        for dev, cmd, value, why in acts:
            key = (dev, cmd, json.dumps(value))
            if t0 - lg.last_sent.get(key, 0) < Cfg.action_retry_s:
                continue
            lg.last_sent[key] = t0
            res = send(dev, cmd, value, a.dry)
            event({"t": t0, "kind": "action", "device": dev, "cmd": cmd, "value": value, "why": why, "result": res})
        f = json.dumps(lg.flags())
        if f != saved:
            tmp = fstate + ".tmp"
            with open(tmp, "w") as fo:
                fo.write(f)
            os.replace(tmp, fstate)
            saved = f
        time.sleep(max(0.0, a.interval - (time.time() - t0)))


if __name__ == "__main__":
    sys.exit(main())
