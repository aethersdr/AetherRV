"""Tests for tools/burndown_rec.py (the burndown test's recorder + interlock). Run: python3 -m unittest discover tools/tests"""
import copy
import importlib.util
import os
import unittest

spec = importlib.util.spec_from_file_location("burndown_rec", os.path.join(os.path.dirname(__file__), "..", "burndown_rec.py"))
rec = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rec)


def batt(name, cells=(3.30, 3.30, 3.30, 3.30), ok=True, temps=(10, 10, 9, 12), dfet=True, cfet=True, prob=0):
    return {"name": name, "ok": ok, "soc": 50, "voltage": sum(cells), "current": -33.0, "remaining_ah": 230.0,
            "cells": list(cells), "temps": list(temps), "charge_fet": cfet, "discharge_fet": dfet, "problem_code": prob, "age": 1}


def state(**kw):
    s = {
        "victron.battery.voltage": 13.1, "victron.battery.current": -132.0, "victron.battery.power": -1730, "victron.battery.soc": 80.0,
        "batteries.ble": [batt("296"), batt("337"), batt("354"), batt("401")],
        "victron.vebus.mode": 2, "victron.vebus.state": 9, "victron.mppt.mode": 4, "victron.connected": True,
        "climate.rixens.sources": ["electric"], "climate.rixens.electric": "active", "climate.cabin.temp": 22.0,
        "power.heat_lockout": False, "power.shutdown": {"cause": None, "in_s": None}, "victron.notifications": [],
    }
    s.update(kw)
    return s


def acts(a):
    return [(d, c, v) for d, c, v, _ in a]


SAFE = [("rixens", "electric", False), ("victron", "inverter_mode", 3), ("victron", "mppt_mode", 1)]


class T(unittest.TestCase):
    def test_passive_when_the_test_is_not_running(self):
        lg = rec.Logic()
        s = state(**{"victron.vebus.mode": 3, "climate.rixens.sources": [], "victron.battery.soc": 5.0})
        s["batteries.ble"][0] = batt("296", cells=(2.6, 3.0, 3.0, 3.0), dfet=False)
        self.assertEqual(lg.step(s, 0)[1], [])

    def test_probe_off_then_on_once(self):
        lg = rec.Logic()
        self.assertEqual(lg.step(state(), 0)[1], [])
        ev, a = lg.step(state(**{"victron.battery.soc": 74.9}), 10)
        self.assertEqual(acts(a), [("rixens", "electric", False)])
        off = state(**{"victron.battery.soc": 74.8, "climate.rixens.sources": [], "climate.rixens.electric": "off"})
        self.assertEqual(lg.step(off, 60)[1], [])
        self.assertEqual(acts(lg.step(off, 131)[1]), [("rixens", "electric", True)])
        self.assertEqual(lg.step(state(**{"victron.battery.soc": 74.0}), 200)[1], [], "not repeated")
        # a restart with the saved flags doesn't repeat it either
        lg2 = rec.Logic(flags=lg.flags())
        self.assertEqual(lg2.step(state(**{"victron.battery.soc": 70.0}), 300)[1], [])
        # starting below several thresholds: one probe, the lower ones still to come
        lg3 = rec.Logic()
        self.assertEqual(acts(lg3.step(state(**{"victron.battery.soc": 40.0}), 0)[1]), [("rixens", "electric", False)])
        self.assertEqual(sorted(lg3.probes_done), [50.0, 75.0])

    def test_no_probe_during_a_heat_lockout(self):
        lg = rec.Logic()
        self.assertEqual(lg.step(state(**{"victron.battery.soc": 9.0, "power.heat_lockout": True}), 0)[1], [])

    def test_aborts(self):
        cases = {
            "discharge switch": lambda s: s["batteries.ble"].__setitem__(2, batt("354", dfet=False)),
            "cell with element": lambda s: s["batteries.ble"].__setitem__(1, batt("337", cells=(2.95, 2.79, 2.96, 2.95))),
            "hot": lambda s: s["batteries.ble"].__setitem__(0, batt("296", temps=(46, 40, 30, 50))),
            "mos": lambda s: s["batteries.ble"].__setitem__(0, batt("296", temps=(30, 30, 30, 66))),
            "problem": lambda s: s["batteries.ble"].__setitem__(3, batt("401", prob=4)),
            "fault": lambda s: s.__setitem__("victron.vebus.state", 2),
            "overload": lambda s: s.__setitem__("victron.notifications", [{"active": True, "type": 1, "device": "MultiPlus", "description": "Overload"}]),
            "cabin": lambda s: s.__setitem__("climate.cabin.temp", 35.2),
        }
        for name, f in cases.items():
            lg = rec.Logic()
            s = state()
            f(s)
            ev, a = lg.step(s, 0)
            self.assertEqual(acts(a), SAFE, name)
            self.assertTrue(any(e["kind"] == "ABORT" for e in ev), name)
            # once aborted, it keeps the safe state and never turns the element back on
            done = state(**{"victron.vebus.mode": 3, "victron.mppt.mode": 1, "climate.rixens.sources": []})
            self.assertEqual(lg.step(done, 100)[1], [], name)

    def test_the_inverter_stopping_counts_only_if_it_lasts_and_has_no_low_battery_alarm(self):
        lg = rec.Logic()
        stopped = state(**{"victron.vebus.state": 0})
        self.assertEqual(lg.step(stopped, 0)[1], [])
        self.assertEqual(acts(lg.step(stopped, 21)[1]), SAFE)

    def test_the_multiplus_low_battery_is_a_finding(self):
        lg = rec.Logic()
        pre = state(**{"victron.notifications": [{"active": True, "type": 0, "device": "MultiPlus", "description": "Low battery"}]})
        self.assertEqual(lg.step(pre, 0)[1], [], "the pre-alarm is only logged")
        alarm = state(**{"victron.notifications": [{"active": True, "type": 1, "device": "MultiPlus", "description": "Low battery"}],
                         "victron.vebus.state": 0})
        ev, a = lg.step(alarm, 10)
        self.assertEqual(acts(a), [("rixens", "electric", False)], "element off only")
        self.assertTrue(any(e["kind"] == "LOWBATT_FINDING" for e in ev))
        # it may restart: the element stays off, no probes
        back = state(**{"victron.vebus.state": 9, "climate.rixens.sources": [], "victron.battery.soc": 9.0})
        self.assertEqual(lg.step(back, 300)[1], [])

    def test_the_descent_gate(self):
        lg = rec.Logic()
        t = 0
        for mv in (3.010, 2.995, 2.980, 2.965):  # 15 mV every 20 s = 45 mV/min below 3.00 V
            s = state(**{"victron.battery.soc": 3.0})
            s["batteries.ble"][1] = batt("337", cells=(3.05, mv, 3.05, 3.05))
            ev, a = lg.step(s, t)
            t += 20
        self.assertTrue(lg.gated and any(e["kind"] == "GATE" for e in ev))
        self.assertEqual(acts(a), [("rixens", "electric", False)])

    def test_a_slow_descent_passes_the_gate(self):
        lg = rec.Logic()
        t = 0
        for mv in (2.990, 2.985, 2.980, 2.975):  # 7.5 mV/min
            s = state(**{"victron.battery.soc": 3.0})
            s["batteries.ble"][1] = batt("337", cells=(3.05, mv, 3.05, 3.05))
            lg.step(s, t)
            t += 20
        self.assertFalse(lg.gated)

    def test_recharge_on_the_power_off_line(self):
        lg = rec.Logic()
        base = {"climate.rixens.sources": [], "climate.rixens.electric": "off", "victron.battery.current": -9.0, "power.heat_lockout": True}
        s = state(**base, **{"power.shutdown": {"cause": "cell", "in_s": 0}})
        s["batteries.ble"][1] = batt("337", cells=(2.9, 2.80, 2.9, 2.9))
        ev, a = lg.step(s, 0)
        self.assertEqual(acts(a), SAFE[1:])
        self.assertTrue(any(e["kind"] == "RECHARGE" and e["by"] == "power.shutdown" for e in ev))
        # the recorder's own reading, if the guard didn't trip: 2.80 V for 30 s, not charging
        lg2 = rec.Logic()
        s2 = state(**base)
        s2["batteries.ble"][1] = batt("337", cells=(2.9, 2.79, 2.9, 2.9))
        self.assertEqual(lg2.step(s2, 0)[1], [])
        self.assertEqual(acts(lg2.step(s2, 31)[1]), SAFE[1:])

    def test_a_silent_battery_near_the_bottom(self):
        lg = rec.Logic()
        s = state()
        s["batteries.ble"][1] = batt("337", cells=(3.05, 3.05, 3.05, 3.05))
        lg.step(s, 0)
        s2 = copy.deepcopy(s)
        s2["batteries.ble"][1] = {"name": "337", "ok": False}
        self.assertEqual(lg.step(s2, 60)[1], [])
        self.assertEqual(acts(lg.step(s2, 125)[1]), SAFE)

    def test_flat_row(self):
        s = state()
        s["batteries.ble"][2] = batt("354", cells=(3.31, 3.29, 3.30, 3.30))
        r = rec.flat_row(s, 12.345)
        self.assertEqual((r["min_cell_v"], r["min_cell_batt"], r["b3_c2"], r["b1_tmos"], r["mcs7_sources"]), (3.29, "354", 3.29, 12, "electric"))


if __name__ == "__main__":
    unittest.main()
