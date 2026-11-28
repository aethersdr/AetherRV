"""Tests for tools/burndown_analyse.py on a simulated burndown (rows made by the recorder's own flat_row)."""
import csv
import importlib.util
import json
import os
import tempfile
import unittest


def mod(name):
    spec = importlib.util.spec_from_file_location(name, os.path.join(os.path.dirname(__file__), "..", name + ".py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


rec = mod("burndown_rec")
ana = mod("burndown_analyse")


def ocv(frac):
    """A LiFePO4-like cell voltage at a fraction of charge left."""
    if frac > 0.1:
        return 3.20 + 0.15 * (frac - 0.1) / 0.9
    if frac > 0.02:
        return 3.00 + 0.20 * (frac - 0.02) / 0.08
    return 2.60 + 0.40 * max(frac, 0) / 0.02


def simulate(d, cap=1820.0):
    rows, events = [], []
    left, t, dt = cap, 1000.0, 10.0
    phase, heat, low_since, trip = "idle", False, None, False
    probe_done = False
    while t < 1000 + 30 * 3600:
        frac = left / cap
        if phase == "idle" and t >= 1100:
            phase = "burn"
        if phase == "burn":
            amps = -10.0 if heat else -132.0
            if probe_done is False and frac <= 0.75:
                probe_done = t
                events.append({"t": t, "kind": "PROBE_OFF"})
            if probe_done and probe_done is not True and t < probe_done + 120:
                amps = -10.0
            elif probe_done and probe_done is not True:
                events.append({"t": t, "kind": "PROBE_ON"})
                probe_done = True
        elif phase == "charge":
            amps = 65.0 if frac < 0.99 else 8.0
        else:
            amps = -2.0
        cell = ocv(frac) + 0.0012 * amps / 4  # ≈ 4.8 mΩ bank
        if phase == "burn" and cell <= 2.85 and not heat:
            heat = True
            events.append({"t": t, "kind": "change", "what": "heat_lockout", "from": False, "to": True})
        if phase == "burn" and cell <= 2.80:
            low_since = low_since or t
            if t - low_since >= 30:
                trip = True
                phase = "charge"
                events.append({"t": t, "kind": "RECHARGE", "by": "power.shutdown"})
        state = {
            "victron.battery.voltage": round(4 * cell, 3), "victron.battery.current": amps, "victron.battery.power": round(4 * cell * amps, 1),
            "victron.battery.soc": round(100 * left / 1840, 1), "energy.battery.left_ah": round(min(left * 1.02, 1858), 1),
            "energy.battery.soc_min": 100 if frac > 0.97 else round(100 * frac + 8), "energy.battery.soc_max": 100 if frac > 0.95 else round(100 * frac + 12),
            "batteries.ble": [{"name": n, "ok": True, "cells": [round(cell + k * 0.002, 3) for k in range(4)], "current": amps / 4,
                               "temps": [10, 10, 9, 12], "charge_fet": True, "discharge_fet": True, "problem_code": 0} for n in ("296", "337", "354", "401")],
            "victron.vebus.mode": 2 if phase == "burn" else 3,
            "victron.vebus.state": 9 if phase == "burn" else (5 if phase == "charge" and frac >= 0.995 else (4 if phase == "charge" and frac >= 0.99 else 3)),
            "power.heat_lockout": heat and phase == "burn",
            "power.shutdown": {"cause": "cell" if trip and phase == "charge" and t - low_since < 40 else None, "in_s": 0 if trip and phase == "charge" and t - low_since < 40 else None},
            "energy.battery.shunt_syncs": 38 if frac < 0.995 else 39,
        }
        if trip and phase == "charge" and t - low_since < 40:
            state["victron.vebus.mode"] = 2
        rows.append(rec.flat_row(state, t))
        left = min(cap, left + amps * dt / 3600)
        t += dt
    with open(os.path.join(d, "samples.csv"), "w", newline="") as fh:
        w = csv.DictWriter(fh, fieldnames=list(rows[0].keys()))
        w.writeheader()
        w.writerows(rows)
    with open(os.path.join(d, "events.jsonl"), "w") as fh:
        for e in events:
            fh.write(json.dumps(e) + "\n")


class T(unittest.TestCase):
    def test_a_simulated_burndown(self):
        with tempfile.TemporaryDirectory() as d:
            simulate(d)
            text, _ = ana.analyse(d)
            self.assertIn("Measured to the power-off line", text)
            got = float(text.split("Measured to the power-off line: **")[1].split(" Ah")[0])
            self.assertAlmostEqual(got, 1820 * (1 - 0.0045), delta=12)  # the sim's 2.80 V is ~0.4 % before empty
            self.assertIn("mΩ**", text)
            self.assertIn("would have fired: shunt SoC ≤ 10 % (heat)", text)
            self.assertIn("charge efficiency", text)
            self.assertTrue(os.path.exists(os.path.join(d, "curve.csv")))



if __name__ == "__main__":
    unittest.main()
