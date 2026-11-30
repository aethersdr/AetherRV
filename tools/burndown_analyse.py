#!/usr/bin/env python3
"""Battery burndown test: analysis (owner, 2026-11-28; docs/private/burndown-test-plan.md, Phase 8).

Reads the recorder's samples.csv + events.jsonl (tools/burndown_rec.py) and prints a Markdown summary:
capacity from full to each line (Ah by the shunt current, Wh) against the data sheet, where the production lines
would have fired, the knee of the lowest cell, the bank's resistance at the probes, the shunt's and the batteries'
SoC error, the batteries' current against the shunt's, current sharing, the cutoff timeline and the recharge.
Also writes curve.csv (one row a minute) next to the samples. Standard library only.

    python3 tools/burndown_analyse.py <dir with samples.csv and events.jsonl> [--capacity-at power_off|heat]
"""

import argparse
import csv
import json
import os
import sys

DATASHEET_AH = 460.0  # per battery, @0.2C after a CC/CV 14.6 V charge to 0.02C
DATASHEET_WH = 5888.0
NB = 4


def f(v):
    try:
        return float(v) if v not in ("", None, "None") else None
    except ValueError:
        return None


def load(d):
    with open(os.path.join(d, "samples.csv")) as fh:
        rows = list(csv.DictReader(fh))
    for r in rows:
        for k, v in r.items():
            if k not in ("min_cell_batt", "mcs7_state", "mcs7_electric", "mcs7_sources", "notif", "sd_cause", "sd_lockout_by") \
                    and not k.endswith("_name"):
                r[k] = f(v) if v not in ("True", "False") else (v == "True")
    ev = []
    p = os.path.join(d, "events.jsonl")
    if os.path.exists(p):
        with open(p) as fh:
            ev = [json.loads(line) for line in fh if line.strip()]
    return rows, ev


def integrate(rows, key, t0, t1, sign=-1.0):
    """∫ sign·key dt (h) between t0 and t1 (trapezoid, gaps > 60 s skipped)."""
    tot = 0.0
    prev = None
    for r in rows:
        t, v = r["t"], r.get(key)
        if t is None or v is None or t < t0 or t > t1:
            prev = None if t is not None and t > t1 else prev
            continue
        if prev is not None and t - prev[0] <= 60:
            tot += sign * (v + prev[1]) / 2 * (t - prev[0]) / 3600.0
        prev = (t, v)
    return tot


def first(rows, cond, t0=None):
    for r in rows:
        if (t0 is None or r["t"] >= t0) and cond(r):
            return r
    return None


def held(rows, cond, hold_s, t0):
    """The first row at which cond has held for hold_s (as the guard's lines)."""
    since = None
    for r in rows:
        if r["t"] < t0:
            continue
        if cond(r):
            since = r["t"] if since is None else since
            if r["t"] - since >= hold_s:
                return r
        else:
            since = None
    return None


def mean(xs):
    xs = [x for x in xs if x is not None]
    return sum(xs) / len(xs) if xs else None


def window(rows, t0, t1, key):
    return mean([r.get(key) for r in rows if t0 <= r["t"] <= t1])


def fmt(x, nd=1, unit=""):
    return "—" if x is None else f"{x:.{nd}f}{unit}"


def fan_section(fanlog, ta, t_end=None):
    """The MCS7's cabin fan (fan_running, auto %), from the watcher's per-minute log: AetherRV keeps no history of it."""
    with open(fanlog) as fh:
        rows = [r for r in csv.DictReader(fh) if t_end is None or float(r["t"]) <= t_end]
    on = [r for r in rows if r.get("fan_running") == "true"]
    if not rows:
        return "Cabin fan: no log."
    first_t = float(rows[0]["t"])
    txt = f"Cabin fan (the watcher's log, from +{(first_t - ta) / 60:.0f} min, one reading a minute): running in {len(on)} of {len(rows)}"
    if on:
        pct = [float(r["fan_auto_pct"]) for r in on if r.get("fan_auto_pct") not in ("", None)]
        txt += f", auto {min(pct):.0f}–{max(pct):.0f} %" if pct else ""
    return txt + "."


def coolant_section(rows, t0, t_end, history=None, fanlog=None):
    """How fast the electric element heats the MCS7's coolant: time to each 5 °C, the rate, the peak, the element's
    duty cycle (it stops when the MCS7 stops calling for heat), the cabin; the fan from AetherRV's history if given."""
    out = ["## MCS7 coolant heat-up on the electric element\n"]
    on = first(rows, lambda r: r.get("mcs7_electric") == "active", t0 - 300)
    if not on:
        return out[0] + "The element was never active in the record."
    ta, c0 = on["t"], on.get("mcs7_coolant")
    out.append(f"Element active from +{(ta - t0) / 60:.1f} min with the coolant at {fmt(c0)} °C and the cabin at {fmt(on.get('cabin_c'))} °C.\n")
    out.append("| Coolant ≥ | After (min) | °C/min over the last step | Cabin °C |")
    out.append("|---|---|---|---|")
    prev = (ta, c0)
    for step in range(10, 100, 5):
        if c0 is not None and step <= c0:
            continue
        r = first(rows, lambda r, st=step: (r.get("mcs7_coolant") or -99) >= st, ta)
        if not r or r["t"] > t_end:
            break
        rate = (r["mcs7_coolant"] - prev[1]) / ((r["t"] - prev[0]) / 60) if prev[1] is not None and r["t"] > prev[0] else None
        out.append(f"| {step} °C | {(r['t'] - ta) / 60:.1f} | {fmt(rate, 2)} | {fmt(r.get('cabin_c'))} |")
        prev = (r["t"], r["mcs7_coolant"])
    span = [r for r in rows if ta <= r["t"] <= t_end and r.get("mcs7_coolant") is not None]
    if span:
        peak = max(span, key=lambda r: r["mcs7_coolant"])
        out.append(f"\nPeak {peak['mcs7_coolant']:.1f} °C at +{(peak['t'] - ta) / 60:.1f} min.")
    act = [r for r in rows if ta <= r["t"] <= t_end]
    if act:
        n_on = sum(1 for r in act if r.get("mcs7_electric") == "active")
        flips = sum(1 for x, y in zip(act, act[1:]) if (x.get("mcs7_electric") == "active") != (y.get("mcs7_electric") == "active"))
        first_off = first(act, lambda r: r.get("mcs7_electric") != "active")
        out.append(f"The element was active {100 * n_on / len(act):.0f} % of the discharge ({flips} changes)"
                   + (f"; first off at +{(first_off['t'] - ta) / 60:.1f} min ({first_off.get('mcs7_electric')}, coolant "
                      f"{fmt(first_off.get('mcs7_coolant'))} °C, cabin {fmt(first_off.get('cabin_c'))} °C)." if first_off else "."))
    if fanlog and os.path.exists(fanlog):
        out.append(fan_section(fanlog, ta, t_end))
    if history and os.path.exists(history):
        import sqlite3
        con = sqlite3.connect(f"file:{history}?mode=ro", uri=True)
        q = lambda k: con.execute("select t, v from samples where key = ? and t between ? and ? order by t", (k, ta, t_end)).fetchall()  # noqa: E731
        # climate.rixens.fan_rpm is the diesel BURNER's blower (status.xml burnermotor), not the cabin fan
        burner = q("climate.rixens.fan_rpm")
        if any(v > 0 for _, v in burner):
            out.append("The burner's blower ran during the test (climate.rixens.fan_rpm > 0): the furnace was not only electric.")
        for k in ("climate.rixens.inlet_c", "climate.rixens.outlet_c"):
            v = q(k)
            if v:
                out.append(f"{k.split('.')[-1]}: {v[0][1]:.1f} → max {max(x for _, x in v):.1f} °C.")
    return "\n".join(out)


def analyse(d, capacity_at="power_off", history=None, fanlog=None):
    rows, ev = load(d)
    out = []
    p = out.append
    start = first(rows, lambda r: r.get("vebus_mode") == 2 and (r.get("bank_a") or 0) < -50)
    if not start:
        return "No discharge found (MultiPlus in Inverter Only with more than 50 A out).", rows
    t0 = start["t"]
    end_dis = first(rows, lambda r: r.get("vebus_mode") != 2, t0)
    t_end = end_dis["t"] if end_dis else rows[-1]["t"]
    ah = lambda t: integrate(rows, "bank_a", t0, t)  # noqa: E731
    wh = lambda t: integrate(rows, "bank_w", t0, t)  # noqa: E731
    kinds = {}
    for e in ev:
        kinds.setdefault(e.get("kind"), []).append(e)
    p(f"# Burndown test: {os.path.basename(os.path.abspath(d))}\n")
    p(f"Discharge from t={t0:.0f} for {(t_end - t0) / 3600:.2f} h; start: shunt {fmt(start.get('shunt_soc'))} %, "
      f"batteries {fmt(start.get('bms_soc_min'), 0)}–{fmt(start.get('bms_soc_max'), 0)} %, bank {fmt(start.get('bank_v'), 2)} V, "
      f"lowest cell {fmt(start.get('min_cell_v'), 3)} V.\n")
    for k in ("ABORT", "GATE", "LOWBATT_FINDING"):
        for e in kinds.get(k, []):
            p(f"- **{k}** at {(e['t'] - t0) / 3600:.2f} h: {e.get('why') or e.get('notes')}")
    # the lines
    heat = first(rows, lambda r: r.get("heat_lockout") is True, t0)
    poff = first(rows, lambda r: r.get("sd_cause") == "cell" and r.get("sd_in_s") == 0, t0)
    lines = [
        ("heat lockout (fired, lockout_by " + str(heat.get("sd_lockout_by") if heat else "—") + ")", heat),
        ("power-off line (fired, cell)", poff),
        ("would have fired: shunt SoC ≤ 10 % (heat)", first(rows, lambda r: (r.get("shunt_soc") or 101) <= 10, t0)),
        ("would have fired: shunt SoC ≤ 5 % (Pi)", first(rows, lambda r: (r.get("shunt_soc") or 101) <= 5, t0)),
        ("would have fired: bank ≤ 12.0 V for 120 s (heat)", held(rows, lambda r: (r.get("bank_v") or 99) <= 12.0, 120, t0)),
        ("would have fired: bank ≤ 11.6 V for 120 s (Pi)", held(rows, lambda r: (r.get("bank_v") or 99) <= 11.6, 120, t0)),
    ]
    p("\n## Capacity to each line (Ah by the shunt current, Wh)\n")
    p("| Line | After | Ah out | Wh out | Bank V | Lowest cell | Shunt SoC | Batteries' SoC |")
    p("|---|---|---|---|---|---|---|---|")
    for name, r in lines:
        if r is None:
            p(f"| {name} | not reached | | | | | | |")
            continue
        p(f"| {name} | {(r['t'] - t0) / 3600:.2f} h | {ah(r['t']):.1f} | {wh(r['t']):.0f} | {fmt(r.get('bank_v'), 2)} | "
          f"{fmt(r.get('min_cell_v'), 3)} ({r.get('min_cell_batt')}) | {fmt(r.get('shunt_soc'))} | "
          f"{fmt(r.get('bms_soc_min'), 0)}–{fmt(r.get('bms_soc_max'), 0)} |")
    cap_row = poff if capacity_at == "power_off" and poff else (heat or poff)
    cap = ah(cap_row["t"]) if cap_row else ah(t_end)
    capw = wh(cap_row["t"]) if cap_row else wh(t_end)
    n = len([1 for i in range(NB) if start.get(f"b{i + 1}_ok")]) or NB
    to = ("the power-off line" if cap_row is poff else "the heat line") if cap_row else "the end of the discharge (no cutoff line reached: NOT the bank's capacity)"
    p(f"\nMeasured to {to}: **{cap:.1f} Ah / {capw:.0f} Wh** for {n} batteries "
      f"= {cap / n:.1f} Ah / {capw / n:.0f} Wh each, against the data sheet's {DATASHEET_AH:.0f} Ah / {DATASHEET_WH:.0f} Wh "
      f"({100 * cap / (n * DATASHEET_AH):.1f} % / {100 * capw / (n * DATASHEET_WH):.1f} %). The data sheet rates it at 0.2C after a "
      f"14.6 V charge to the end-of-discharge voltage; this was ≈{abs(window(rows, t0, t0 + 3600, 'bank_a') or 0) / (n * DATASHEET_AH):.3f}C "
      + ("after a 13.9 V charge, to a 2.80 V lowest cell." if cap_row else
         f"after a 13.9 V charge; the lowest cell reached {fmt(min(r.get('min_cell_v') or 9 for r in rows if t0 <= r['t'] <= t_end), 3)} V."))
    # the knee
    p("\n## The lowest cell under load: Ah out when it first reached …\n")
    p("| Lowest cell ≤ | Ah out | Ah before the measured end | Bank V | Battery |")
    p("|---|---|---|---|---|")
    for v in (3.20, 3.10, 3.00, 2.95, 2.90, 2.85, 2.80):
        r = first(rows, lambda r, v=v: (r.get("min_cell_v") or 9) <= v, t0)
        if r:
            a = ah(r["t"])
            p(f"| {v:.2f} V | {a:.1f} | {cap - a:.1f} | {fmt(r.get('bank_v'), 2)} | {r.get('min_cell_batt')} |")
        else:
            p(f"| {v:.2f} V | not reached | | | |")
    # resistance at the probes and the cutoff
    p("\n## Bank resistance at the load steps (ΔV/ΔI)\n")
    steps = [e for e in ev if e.get("kind") in ("PROBE_OFF", "PROBE_ON")]
    if heat:
        steps.append({"t": heat["t"], "kind": "HEAT_LOCKOUT"})
    for e in steps:
        t = e["t"]
        v0, i0 = window(rows, t - 12, t - 2, "bank_v"), window(rows, t - 12, t - 2, "bank_a")
        v1, i1 = window(rows, t + 20, t + 40, "bank_v"), window(rows, t + 20, t + 40, "bank_a")
        if None in (v0, i0, v1, i1) or abs(i1 - i0) < 20:
            p(f"- {e['kind']} at {(t - t0) / 3600:.2f} h: not enough data")
            continue
        p(f"- {e['kind']} at {(t - t0) / 3600:.2f} h ({ah(t):.0f} Ah out): {i0:.1f} → {i1:.1f} A, {v0:.3f} → {v1:.3f} V: "
          f"**{1000 * abs((v1 - v0) / (i1 - i0)):.2f} mΩ**")
    # SoC accuracy and the batteries' current
    p("\n## SoC against the truth (1 − Ah out / measured capacity)\n")
    if not cap_row:
        p("Not computed: the bank wasn't taken to a cutoff line, so its capacity (the truth) isn't known.")
    p("| Ah out | Truth | Shunt | Error | Batteries (min–max) | Error (mean) |")
    p("|---|---|---|---|---|---|")
    for frac in ((0.1, 0.25, 0.5, 0.75, 0.9, 0.95) if cap_row else ()):
        r = first(rows, lambda r, fr=frac: ah(r["t"]) >= fr * cap, t0) if cap else None
        if not r:
            continue
        truth = 100 * (1 - ah(r["t"]) / cap)
        bm = mean([r.get("bms_soc_min"), r.get("bms_soc_max")])
        p(f"| {ah(r['t']):.0f} | {truth:.1f} % | {fmt(r.get('shunt_soc'))} % | {fmt((r.get('shunt_soc') or 0) - truth)} | "
          f"{fmt(r.get('bms_soc_min'), 0)}–{fmt(r.get('bms_soc_max'), 0)} % | {fmt(bm - truth if bm is not None else None)} |")
    hi = [r for r in rows if t0 <= r["t"] <= t_end and (r.get("bank_a") or 0) < -80]
    if hi:
        bsum = mean([sum(r.get(f"b{i + 1}_a") or 0 for i in range(NB)) for r in hi])
        bank = mean([r.get("bank_a") for r in hi])
        p(f"\nAt high current (bank {bank:.1f} A) the batteries' own currents sum to {bsum:.1f} A ({100 * bsum / bank:.1f} % of the shunt).")
        shares = [mean([r.get(f"b{i + 1}_a") for r in hi]) for i in range(NB)]
        names = [start.get(f"b{i + 1}_name") for i in range(NB)]
        p("Current sharing: " + ", ".join(f"{nm} {fmt(sh)} A" for nm, sh in zip(names, shares)) + ".")
    last_dis = [r for r in rows if t0 <= r["t"] <= t_end][-1]
    bms_out = (start.get("bms_left_ah") or 0) - ((cap_row or last_dis).get("bms_left_ah") or 0)
    p(f"The batteries' own Ah left fell {bms_out:.1f} Ah over the same span ({100 * bms_out / cap:.1f} % of the shunt's count)." if cap else "")
    # the cutoff timeline
    p("\n## Cutoff timeline\n")
    for e in ev:
        if e.get("t", 0) < t0 - 60:
            continue
        k = e.get("kind")
        if k == "change" and e.get("what") in ("heat_lockout", "heaters_off", "sd_cause", "sd_counting", "sd_would_t",
                                                "mcs7_electric", "vebus_mode", "vebus_state", "notifications"):
            p(f"- +{(e['t'] - t0) / 3600:.3f} h {e['what']}: {e.get('from')} → {e.get('to')}")
        elif k in ("action", "ABORT", "GATE", "RECHARGE", "LOWBATT_FINDING", "PROBE_OFF", "PROBE_ON"):
            p(f"- +{(e['t'] - t0) / 3600:.3f} h {k} {json.dumps({x: e[x] for x in e if x not in ('t', 'kind')}, default=str)[:200]}")
    # the MCS7's coolant heat-up on the electric element (owner, 2026-11-28: "keep track of how long it's taking")
    p("\n" + coolant_section(rows, t0, t_end, history, fanlog))
    # the recharge
    chg0 = first(rows, lambda r: (r.get("bank_a") or 0) > 5, t_end)
    if chg0:
        fl = first(rows, lambda r: r.get("vebus_state") == 5, chg0["t"])
        ab = first(rows, lambda r: r.get("vebus_state") == 4, chg0["t"])
        tf = fl["t"] if fl else rows[-1]["t"]
        ah_in = integrate(rows, "bank_a", chg0["t"], tf, sign=1.0)
        ah_out_total = ah(chg0["t"])
        p("\n## Recharge\n")
        p(f"From +{(chg0['t'] - t0) / 3600:.2f} h: Absorption after {fmt((ab['t'] - chg0['t']) / 3600 if ab else None, 2)} h, "
          f"Float after {fmt((tf - chg0['t']) / 3600 if fl else None, 2)} h{'' if fl else ' (not reached in the record)'}; "
          f"{ah_in:.1f} Ah in against {ah_out_total:.1f} Ah out (charge efficiency {100 * ah_out_total / ah_in:.1f} %)." if ah_in else "")
        off = [(x, y) for x, y in zip(rows, rows[1:]) if chg0["t"] <= x["t"] < tf and x.get("vebus_state") == 9]
        if off:
            ah_off = sum(((x.get("bank_a") or 0) + (y.get("bank_a") or 0)) / 2 * (y["t"] - x["t"]) / 3600 for x, y in off)
            p(f"Off shore (the MultiPlus inverting) for {sum(y['t'] - x['t'] for x, y in off) / 3600:.2f} h of it: "
              f"{ah_off:.1f} Ah in (the alternator and solar).")
        if ab:
            absn = [r for r in rows if ab["t"] <= r["t"] <= tf]
            pv = max(((r.get(f"b{i + 1}_v") or 0), r.get(f"b{i + 1}_name")) for r in absn for i in range(NB))
            cmax = max(((r.get(f"b{i + 1}_c{j + 1}") or 0), r.get(f"b{i + 1}_name")) for r in absn for i in range(NB) for j in range(4))
            near = [r for r in absn if any((r.get(f"b{i + 1}_v") or 0) >= 13.95 and 0 < (r.get(f"b{i + 1}_a") or 0) < 3.6 for i in range(NB))]
            p(f"Absorption {(tf - ab['t']) / 60:.0f} min: the bank {fmt(window(rows, ab['t'], ab['t'] + 60, 'bank_v'), 2)} V at "
              f"{fmt(window(rows, ab['t'], ab['t'] + 60, 'bank_a'))} A → {fmt(window(rows, tf - 60, tf, 'bank_v'), 2)} V at "
              f"{fmt(window(rows, tf - 60, tf, 'bank_a'))} A; the highest battery voltage {pv[0]:.2f} V ({pv[1]}), the highest cell "
              f"{cmax[0]:.3f} V ({cmax[1]}). Samples with a battery at ≥ 13.95 V and under 3.6 A in (the B12460A's full-charge "
              f"cut-off needs ≥ 14.0 V with under ≈3.5 A for 10 s): {len(near)}.")
            taper = []
            for amps in (40, 20, 10, 5, 2):
                r = first(absn, lambda r, a=amps: (r.get("bank_a") or 99) <= a)
                taper.append(f"≤ {amps} A after {(r['t'] - ab['t']) / 60:.0f} min" if r else f"≤ {amps} A not reached")
            sync = first(absn, lambda r: (r.get("shunt_syncs") or 0) > (ab.get("shunt_syncs") or 0))
            p("The taper: " + ", ".join(taper) + "; the shunt synced to 100 % "
              + (f"after {(sync['t'] - ab['t']) / 60:.0f} min at {fmt(sync.get('bank_a'))} A." if sync else "not during Absorption."))
            r20 = first(absn, lambda r: (r.get("bank_a") or 99) <= 20)
            if r20:  # the batteries can't see under ≈1.3 A each, so not at the very end
                p("Current sharing at 20 A into the bank: " + ", ".join(
                    f"{r20.get(f'b{i + 1}_name')} {fmt(window(rows, r20['t'] - 30, r20['t'] + 30, f'b{i + 1}_a'))} A" for i in range(NB)) + ".")
        if fl:
            syncs0, syncs1 = start.get("shunt_syncs"), (first(rows, lambda r: True, tf + 600) or fl).get("shunt_syncs")
            p(f"Shunt automatic syncs {fmt(syncs0, 0)} → {fmt(syncs1, 0)}; cell spreads at the end of Absorption: "
              + ", ".join(f"{fl.get(f'b{i + 1}_name')} {fmt(spread(fl, i), 0)} mV" for i in range(NB)) + ".")
    # curve.csv
    with open(os.path.join(d, "curve.csv"), "w", newline="") as fh:
        w = csv.writer(fh)
        w.writerow(["t_h", "ah_out", "bank_v", "bank_a", "min_cell_v", "mean_cell_v", "shunt_soc", "bms_soc_min", "bms_soc_max"])
        nxt = t0
        for r in rows:
            if r["t"] < nxt:
                continue
            nxt = r["t"] + 60
            cells = [r.get(f"b{i + 1}_c{j + 1}") for i in range(NB) for j in range(4)]
            w.writerow([round((r["t"] - t0) / 3600, 4), round(ah(r["t"]), 2), r.get("bank_v"), r.get("bank_a"), r.get("min_cell_v"),
                        round(mean(cells), 4) if mean(cells) else None, r.get("shunt_soc"), r.get("bms_soc_min"), r.get("bms_soc_max")])
    return "\n".join(out), rows


def spread(r, i):
    c = [r.get(f"b{i + 1}_c{j + 1}") for j in range(4)]
    c = [x for x in c if x is not None]
    return 1000 * (max(c) - min(c)) if c else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("dir")
    ap.add_argument("--capacity-at", choices=("power_off", "heat"), default="power_off")
    ap.add_argument("--history", help="a copy of AetherRV's history.sqlite3 (the MCS7 inlet and outlet; the burner's blower)")
    ap.add_argument("--fanlog", help="the watcher's per-minute MCS7 log (the cabin fan, which history doesn't keep)")
    a = ap.parse_args()
    text, _ = analyse(a.dir, a.capacity_at, a.history, a.fanlog)
    print(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
