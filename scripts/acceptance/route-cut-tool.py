#!/usr/bin/env python3
"""Helper for scripts/acceptance/route-cut.sh, the SNIP #79 route-cut runner.

Subcommands:

  probe-tcp --src IP --dst IP --port N [--timeout S] [--tos N]
      One TCP connection attempt from source address IP. Prints one JSON
      line; exit 0 when the connection was established, 1 when not.
  probe-udp --src IP --dst IP --port N [--count N] [--tos N]
      Send N small datagrams from source address IP. Nothing is expected
      back; the router's counters record them.
      Probes set IP TOS 32 (DSCP CS1) by default, which the router uses to
      tell probe flows from the restricted node's; --tos 0 sends unmarked.
  listen-tcp --host IP --ports P[,P...] --seconds N
      Accept TCP connections on each port for N seconds; each one is closed
      when the peer closes it.
  forward --listen IP:PORT --to HOST:PORT
      Plain TCP forwarder. Used only when the devnet's published RPC port is
      not reachable from the client namespace.
  rpc URL METHOD [PARAMS_JSON] [--field NAME] [--count-where KEY=VALUE]
      One JSON-RPC call. Prints the result, one field of it, or the number of
      list items whose KEY equals VALUE. Exit 1 on a transport or JSON-RPC
      error.
  counter FILE NAME [--bytes]
      Packets (or bytes) of the named counter in an `nft -j list table` dump.
  report DIR
      Evaluate a run directory written by route-cut.sh and write
      DIR/report.json and DIR/REPORT.md. Exit 0 PASS, 1 FAIL.

Standard library only; runs on Python 3.9 or newer.
"""

import argparse
import asyncio
import json
import os
import re
import socket
import sys
import time
import urllib.request

# ── probes, listener, forwarder ─────────────────────────────────────────────


def cmd_probe_tcp(a):
    t0 = time.monotonic()
    ok, err = False, ""
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(a.timeout)
    try:
        s.setsockopt(socket.IPPROTO_IP, socket.IP_TOS, a.tos)
        s.bind((a.src, 0))
        s.connect((a.dst, a.port))
        ok = True
    except OSError as e:
        err = "%s: %s" % (type(e).__name__, e)
    finally:
        s.close()
    print(json.dumps({
        "ok": ok, "src": a.src, "dst": a.dst, "port": a.port, "tos": a.tos,
        "ms": int((time.monotonic() - t0) * 1000), "error": err,
    }))
    return 0 if ok else 1


def cmd_probe_udp(a):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.setsockopt(socket.IPPROTO_IP, socket.IP_TOS, a.tos)
        s.bind((a.src, 0))
        for i in range(a.count):
            s.sendto(b"snip79-route-cut-probe %d" % i, (a.dst, a.port))
    finally:
        s.close()
    print(json.dumps({"sent": a.count, "src": a.src, "dst": a.dst, "port": a.port}))
    return 0


def cmd_listen_tcp(a):
    ports = [int(p) for p in a.ports.split(",") if p.strip()]

    async def handle(reader, writer):
        try:
            # Wait for the peer to close first, so TIME_WAIT stays on its side.
            await asyncio.wait_for(reader.read(), timeout=10)
        except (asyncio.TimeoutError, OSError):
            pass
        writer.close()

    async def main():
        servers = []
        for p in ports:
            servers.append(await asyncio.start_server(handle, a.host, p))
        print(json.dumps({"listening": ports, "host": a.host}), flush=True)
        await asyncio.sleep(a.seconds)
        for srv in servers:
            srv.close()

    asyncio.run(main())
    return 0


def _split_hostport(s):
    host, _, port = s.rpartition(":")
    return host, int(port)


def cmd_forward(a):
    lhost, lport = _split_hostport(a.listen)
    thost, tport = _split_hostport(a.to)

    async def pipe(reader, writer):
        try:
            while True:
                data = await reader.read(65536)
                if not data:
                    break
                writer.write(data)
                await writer.drain()
        except (ConnectionError, OSError):
            pass
        finally:
            try:
                writer.close()
            except OSError:
                pass

    async def handle(r1, w1):
        try:
            r2, w2 = await asyncio.open_connection(thost, tport)
        except OSError:
            w1.close()
            return
        await asyncio.gather(pipe(r1, w2), pipe(r2, w1))

    async def main():
        srv = await asyncio.start_server(handle, lhost, lport)
        print(json.dumps({"forwarding": a.listen, "to": a.to}), flush=True)
        async with srv:
            await srv.serve_forever()

    asyncio.run(main())
    return 0


# ── JSON-RPC ────────────────────────────────────────────────────────────────


def rpc_call(url, method, params, timeout=10):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=timeout) as r:
        resp = json.loads(r.read().decode())
    if resp.get("error") is not None:
        raise RuntimeError("JSON-RPC error: %s" % json.dumps(resp["error"]))
    return resp.get("result")


def _scalar(v):
    if isinstance(v, str):
        return v
    return json.dumps(v)


def cmd_rpc(a):
    params = json.loads(a.params) if a.params else []
    try:
        result = rpc_call(a.url, a.method, params)
    except Exception as e:  # noqa: BLE001 - any failure is a failed call
        print("rpc %s: %s" % (a.method, e), file=sys.stderr)
        return 1
    if a.count_where:
        key, _, value = a.count_where.partition("=")
        items = result if isinstance(result, list) else []
        print(sum(1 for it in items if isinstance(it, dict) and str(it.get(key)) == value))
    elif a.field:
        if not isinstance(result, dict) or a.field not in result:
            print("rpc %s: no field %r in %s" % (a.method, a.field, json.dumps(result)), file=sys.stderr)
            return 1
        print(_scalar(result[a.field]))
    else:
        print(_scalar(result))
    return 0


# ── nftables dumps ──────────────────────────────────────────────────────────


def load_json(path):
    try:
        with open(path) as fh:
            return json.load(fh)
    except (OSError, ValueError):
        return None


def nft_counters(doc):
    out = {}
    for item in (doc or {}).get("nftables", []):
        c = item.get("counter") if isinstance(item, dict) else None
        if isinstance(c, dict) and "name" in c:
            out[c["name"]] = (int(c.get("packets", 0)), int(c.get("bytes", 0)))
    return out


def nft_cut_rule(doc):
    """(index in chain `relay`, handle) of the cut rule, or (None, None)."""
    rules = []
    for item in (doc or {}).get("nftables", []):
        r = item.get("rule") if isinstance(item, dict) else None
        if isinstance(r, dict) and r.get("table") == "snip79" and r.get("chain") == "relay":
            rules.append(r)
    for idx, r in enumerate(rules):
        text = json.dumps(r.get("expr", []))
        if "relay_cut" in text and '"drop"' in text:
            return idx, str(r.get("handle"))
    return None, None


def cmd_counter(a):
    doc = load_json(a.file)
    counters = nft_counters(doc)
    if a.name not in counters:
        print("counter %s not in %s" % (a.name, a.file), file=sys.stderr)
        return 1
    print(counters[a.name][1 if a.bytes else 0])
    return 0


# ── report ──────────────────────────────────────────────────────────────────

ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
SOURCES = ("bootstrap", "mdns", "identify", "kad", "autodial", "inbound", "other")
COUNTERS = ("relay_pass", "relay_cut", "rpc", "probe", "client_new_other",
            "inbound_new", "client_other_out", "client_other_in", "other")
PC_EXPECTED = (
    ("relay-path-forwards", True),
    ("relay-udp-forwards", True),
    ("bypass-detector", True),
    ("rpc-accounted", True),
    ("probe-accounted", True),
    ("unmarked-probe-address-is-client", True),
    ("cut-drops-relay", True),
    ("cut-is-selective", True),
    ("restore-reopens", True),
    ("monitor-sees-cut", False),
)


def fnum(x, default=None):
    try:
        return float(x)
    except (TypeError, ValueError):
        return default


def utc(ts):
    v = fnum(ts)
    if v is None:
        return "-"
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(v)) + ".%03dZ" % int((v % 1) * 1000)


def scan_log(paths):
    """Read one process's tracing output from every given file.

    `sum-node` writes its tracing output to stdout today (next to the
    `merkle_root:` / `lifecycle:` lines), and errors to stderr; the runner
    keeps them as `<label>.out` and `<label>.log`. Both are read, so the
    checks hold whichever stream a build logs to.
    """
    info = {"policy": None, "warned": {}, "totals": None, "routes": []}
    for path in paths:
        try:
            fh = open(path, errors="replace")
        except OSError:
            continue
        with fh:
            _scan_lines(fh, info)
    return info


def _scan_lines(fh, info):
    for raw in fh:
        line = ANSI.sub("", raw)
        if "network policy: mdns=" in line:
            info["policy"] = line.split("network policy: ", 1)[1].strip()
        elif "network policy: refusal totals" in line:
            info["totals"] = {k: int(v) for k, v in re.findall(r"\b(total|%s)=(\d+)" % "|".join(SOURCES), line)}
        elif "network policy: address not in" in line:
            m = re.search(r'source="?([a-z]+)"?', line)
            if m:
                info["warned"][m.group(1)] = info["warned"].get(m.group(1), 0) + 1
        elif "connection route" in line:
            m = re.search(r"remote=(\S+)", line)
            o = re.search(r"outbound=(\w+)", line)
            info["routes"].append({"remote": m.group(1) if m else "?", "outbound": o.group(1) if o else "?"})


def refusals(info, source):
    t = (info.get("totals") or {}).get(source, 0)
    return max(t, info["warned"].get(source, 0))


class Gate:
    def __init__(self, gid, title, criterion):
        self.gid, self.title, self.criterion = gid, title, criterion
        self.checks = []

    def check(self, name, ok, detail="", gating=True):
        self.checks.append({"check": name, "ok": bool(ok), "detail": str(detail), "gating": gating})

    @property
    def ok(self):
        gating = [c for c in self.checks if c["gating"]]
        return bool(gating) and all(c["ok"] for c in gating)

    def as_dict(self):
        return {"gate": self.gid, "title": self.title, "criterion": self.criterion,
                "status": "PASS" if self.ok else "FAIL", "checks": self.checks}


class Run:
    def __init__(self, d):
        self.dir = d
        self.events = []
        path = os.path.join(d, "events.jsonl")
        if os.path.exists(path):
            with open(path) as fh:
                for line in fh:
                    line = line.strip()
                    if not line:
                        continue
                    try:
                        self.events.append(json.loads(line))
                    except ValueError:
                        self.events.append({"event": "unparsable", "raw": line})
        self.params = self.last("run.params") or {}
        self.procs = {}
        for e in self.events:
            name = e.get("event")
            if name in ("proc.start", "proc.end", "result"):
                key = {"proc.start": "start", "proc.end": "end", "result": "result"}[name]
                self.procs.setdefault(e.get("label"), {})[key] = e
        self._logs = {}
        self.samples = []
        spath = os.path.join(d, "samples.jsonl")
        if os.path.exists(spath):
            with open(spath) as fh:
                for line in fh:
                    try:
                        s = json.loads(line)
                    except ValueError:
                        continue
                    if isinstance(s, dict) and fnum(s.get("ts")) is not None:
                        self.samples.append(s)

    def all(self, event_name, **match):
        return [e for e in self.events if e.get("event") == event_name
                and all(e.get(k) == v for k, v in match.items())]

    def last(self, event_name, **match):
        found = self.all(event_name, **match)
        return found[-1] if found else None

    def param(self, key, default=None):
        return fnum(self.params.get(key), default)

    def snap(self, name):
        return load_json(os.path.join(self.dir, "nft", name + ".json"))

    def delta(self, a, b, counter):
        ca, cb = nft_counters(self.snap(a)), nft_counters(self.snap(b))
        if counter not in ca or counter not in cb:
            return None
        return (cb[counter][0] - ca[counter][0], cb[counter][1] - ca[counter][1])

    def log(self, label):
        if label not in self._logs:
            self._logs[label] = scan_log([os.path.join(self.dir, "logs", label + ext) for ext in (".out", ".log")])
        return self._logs[label]

    def proc(self, label):
        p = self.procs.get(label, {})
        start, end, res = p.get("start") or {}, p.get("end") or {}, p.get("result") or {}
        return {
            "label": label,
            "phase": start.get("phase"),
            "where": start.get("where"),
            "mode": start.get("mode"),
            "t_start": fnum(start.get("ts")),
            "t_end": fnum(end.get("ts")),
            "rc": end.get("rc"),
            "kind": res.get("kind"),
            "file": res.get("file"),
            "outcome": res.get("outcome"),
            "root": res.get("root", ""),
            "present": bool(start) and bool(end),
        }

    def labels(self, phase=None, where=None, kind=None):
        out = []
        for label in self.procs:
            p = self.proc(label)
            if phase is not None and p["phase"] != phase:
                continue
            if where is not None and p["where"] != where:
                continue
            if kind is not None and p["kind"] != kind:
                continue
            out.append(label)
        return out


def fmt_delta(d):
    return "missing" if d is None else "%d packets / %d bytes" % d


def ok_outcome(run, label, outcome):
    p = run.proc(label)
    return p["present"] and p["outcome"] == outcome, "%s: rc=%s outcome=%s" % (label, p["rc"], p["outcome"])


def restricted_policy_checks(run, gate, labels, vip):
    bad = []
    for label in labels:
        pol = run.log(label)["policy"] or ""
        if "mdns=off" not in pol or ("/ip4/%s/" % vip) not in pol:
            bad.append(label)
    gate.check("restricted policy in force (`mdns=off`, allow-list = relay address only) in every restricted process",
               labels and not bad, "missing or wrong in: %s" % (", ".join(bad) or "none"))


def route_checks(run, gate, labels, vip, expect_some):
    off_path, total, per = [], 0, []
    for label in labels:
        routes = run.log(label)["routes"]
        total += len(routes)
        per.append("%s=%d" % (label, len(routes)))
        for r in routes:
            if not r["remote"].startswith("/ip4/%s/" % vip):
                off_path.append("%s:%s" % (label, r["remote"]))
    gate.check("every libp2p connection of the restricted client went through the relay address",
               not off_path, "connections not via the relay address: %s" % (", ".join(off_path) or "none"))
    if expect_some:
        gate.check("connection routes were logged (the check above is not vacuous)",
                   total > 0, "connections per process: %s" % ", ".join(per))
    return total


def evaluate(run):
    gates = []
    vip = run.params.get("vip", "10.79.9.1")
    mode = run.params.get("mode", "run")

    # G0 positive controls ----------------------------------------------------
    g0 = Gate("G0", "Network positive controls",
              "The route, the cut and every counter used below are shown to work before they are relied on.")
    for name, gating in PC_EXPECTED:
        e = run.last("pc", name=name)
        g0.check("positive control `%s`" % name, e is not None and e.get("ok") == "1",
                 (e or {}).get("detail", "not recorded"), gating=gating)
    gates.append(g0)
    if mode == "selftest":
        return gates

    cut_secs = run.param("cut_secs", 0)
    end_lead = run.param("end_lead", 0)
    recovery_secs = run.param("recovery_secs", 0)
    file_bytes = run.param("file_bytes", 0)
    bypass_max = run.param("bypass_bytes_max", 0)
    on = run.last("cut.on", tag="main") or {}
    off = run.last("cut.off", tag="main") or {}
    deleted = run.last("cut.deleted", tag="main") or {}
    t0, t1, t2 = fnum(on.get("t")), fnum(off.get("t")), fnum(deleted.get("t"))
    handle = on.get("handle")

    # G1 before the cut ---------------------------------------------------------
    g1 = Gate("G1", "Before the cut: healthy unrestricted control; restricted transfers through the configured path",
              "#79 acceptance 1 (transfers through the configured endpoints), 2 (no second route), "
              "5 (controls unset = defaults)")
    for label, outcome in (("ctl-base-ingest", "active"), ("ctl-base-dl", "identical"), ("ctl-base-dl2", "identical")):
        ok, detail = ok_outcome(run, label, outcome)
        g1.check("control `%s` %s" % (label, outcome), ok, detail)
    cpol = run.log("ctl-base-ingest")["policy"] or ""
    g1.check("control runs with SNIP defaults (`mdns=on outbound_allow=unrestricted`)",
             cpol.startswith("mdns=on outbound_allow=unrestricted"), cpol or "no policy line")
    base_rc = ["rc-base-tcp-ingest", "rc-base-quic-ingest", "rc-base-tcp-dl", "rc-base-quic-dl"]
    for label in base_rc:
        ok, detail = ok_outcome(run, label, "active" if label.endswith("ingest") else "identical")
        g1.check("restricted `%s` succeeded" % label, ok, detail)
    restricted_policy_checks(run, g1, base_rc, vip)
    route_checks(run, g1, base_rc, vip, expect_some=True)
    bait = ["%s=%d" % (label, refusals(run.log(label), "bootstrap")) for label in base_rc]
    g1.check("the archives' direct addresses in the bootstrap list were refused (expected 6 per process)",
             all(refusals(run.log(label), "bootstrap") >= 1 for label in base_rc), ", ".join(bait))
    rp = run.delta("base_start", "base_end", "relay_pass")
    g1.check("data crossed the relay address (>= 4 x file size)",
             rp is not None and rp[1] >= 4 * file_bytes, "relay_pass %s" % fmt_delta(rp))
    cn = run.delta("base_start", "base_end", "client_new_other")
    g1.check("the restricted client opened no connection except to the relay address and the chain RPC",
             cn is not None and cn[0] == 0, "client_new_other %s" % fmt_delta(cn))
    gates.append(g1)

    # G2 continuous cut ---------------------------------------------------------
    g2 = Gate("G2", "Continuous cut of the configured path for at least 120 s",
              "A continuous cut of at least 120 s of the single configured path; #79 acceptance 3")
    dur = (t1 - t0) if (t0 is not None and t1 is not None) else None
    g2.check("cut held >= 120 s (rule in place from `cut.on` to `cut.off`)",
             dur is not None and dur >= 120.0,
             "%.3f s (from %s to %s; planned %d s)" % (dur, utc(t0), utc(t1), cut_secs) if dur is not None else "missing")
    g2.check("the rule removed at the end is the one inserted at the start",
             handle and off.get("present_handle") == handle,
             "inserted handle %s, present before removal %s" % (handle, off.get("present_handle")))
    for snap in ("main-cut-start", "main-cut-end"):
        idx, h = nft_cut_rule(run.snap(snap))
        g2.check("`%s`: cut rule is the first rule of the relay chain" % snap, idx == 0 and h == handle,
                 "index %s, handle %s" % (idx, h))
    start_c = nft_counters(run.snap("main-cut-start")).get("relay_pass")
    in_win = [s for s in run.samples
              if t0 is not None and t1 is not None and t0 <= fnum(s["ts"]) <= t1 - 1.0]
    bad = []
    for s in in_win:
        doc = s.get("nft")
        idx, h = nft_cut_rule(doc)
        rp_s = nft_counters(doc).get("relay_pass")
        if idx != 0 or h != handle or rp_s != start_c:
            bad.append("%s(idx=%s,handle=%s,relay_pass=%s)" % (utc(s["ts"]), idx, h, rp_s))
    g2.check("every 1 s sample during the cut shows the rule in place and nothing passing",
             in_win and not bad, "%d samples, %d bad%s" % (len(in_win), len(bad), (": " + ", ".join(bad[:5])) if bad else ""))
    times = [t0] + [fnum(s["ts"]) for s in in_win] + [t1] if (t0 is not None and t1 is not None) else []
    gap = max((b - a for a, b in zip(times, times[1:])), default=None)
    g2.check("no gap longer than 5 s between samples", gap is not None and gap <= 5.0,
             "largest gap %.2f s" % gap if gap is not None else "no samples")
    rp = run.delta("main-cut-start", "main-cut-end", "relay_pass")
    g2.check("nothing crossed the relay address during the cut",
             rp is not None and rp == (0, 0), "relay_pass %s" % fmt_delta(rp))
    rc_ = run.delta("main-cut-start", "main-cut-end", "relay_cut")
    g2.check("packets to the relay address were dropped during the cut (the path was exercised)",
             rc_ is not None and rc_[0] > 0, "relay_cut %s" % fmt_delta(rc_))
    mon = monitor_check(run, t0, t1, handle)
    g2.check("nft monitor: no rule change inside the window (supplementary)", mon[0], mon[1], gating=False)
    gates.append(g2)

    # G3 restricted client blocked, nothing bypassed -----------------------------
    g3 = Gate("G3", "During the cut: the restricted client's transfers fail and nothing bypasses the cut",
              "#79 acceptance 3 (interrupting the single configured path prevents the restricted client's "
              "transfers) and 2; no duplicate registration or fee from the interrupted transfer")
    dls = sorted(run.labels(phase="cut", where="cli", kind="download"), key=lambda lb: run.proc(lb)["t_start"] or 0)
    dl_ps = [run.proc(lb) for lb in dls]
    attempts = [p for p in dl_ps if p["present"] and p["outcome"] in ("missing", "different")]
    g3.check("restricted downloads attempted during the cut all failed",
             len(dl_ps) >= 2 and len(attempts) == len(dl_ps),
             "; ".join("%s(%s) rc=%s outcome=%s" % (p["label"], p["mode"], p["rc"], p["outcome"]) for p in dl_ps) or "none")
    g3.check("attempts used both TCP and QUIC configurations",
             {"tcp", "quic"} <= {p["mode"] for p in dl_ps}, ", ".join(sorted({str(p["mode"]) for p in dl_ps})))
    inside = all(p["t_start"] is not None and p["t_end"] is not None and t0 is not None and t1 is not None
                 and t0 <= p["t_start"] and p["t_end"] <= t1 for p in dl_ps)
    g3.check("every attempt started and ended inside the cut", dl_ps and inside,
             "; ".join("%s %s..%s" % (p["label"], utc(p["t_start"]), utc(p["t_end"])) for p in dl_ps))
    if dl_ps and t0 is not None:
        first, last = dl_ps[0]["t_start"] or 0, max(p["t_end"] or 0 for p in dl_ps)
        g3.check("attempts covered the cut (first within 20 s of its start, last ending no earlier than 60 s before its end)",
                 first - t0 <= 20 and last >= t0 + cut_secs - 60,
                 "first at +%.1f s, last ended at +%.1f s" % (first - t0, last - t0))
    ing = run.proc("rc-cut-ingest")
    g3.check("restricted ingest during the cut sent no registration (`ingest-v2 --exit-status`: expected 6)",
             ing["present"] and ing["rc"] not in ("0", "3", "7", "8", None) and not ing["root"]
             and t0 is not None and t1 is not None and (ing["t_start"] or 0) >= t0 and (ing["t_end"] or 1e18) <= t1,
             "rc=%s outcome=%s root=%s" % (ing["rc"], ing["outcome"], ing["root"] or "none"))
    a0, a1 = run.last("account", phase="baseline_end") or {}, run.last("account", phase="cut_end") or {}
    g3.check("owner nonce unchanged across the cut (no transaction sent)",
             a0.get("ok") == "1" and a1.get("ok") == "1" and a0.get("nonce") == a1.get("nonce"),
             "nonce %s -> %s" % (a0.get("nonce"), a1.get("nonce")))
    g3.check("owner balance unchanged across the cut (supplementary)",
             a0.get("balance") is not None and a0.get("balance") == a1.get("balance"),
             "balance %s -> %s" % (a0.get("balance"), a1.get("balance")), gating=False)
    cut_rc = dls + ["rc-cut-ingest"]
    restricted_policy_checks(run, g3, cut_rc, vip)
    total = sum(len(run.log(lb)["routes"]) for lb in cut_rc)
    g3.check("no libp2p connection at all was established by the restricted client during the cut",
             total == 0, "%d connection routes logged" % total)
    bait = ["%s=%d" % (lb, refusals(run.log(lb), "bootstrap")) for lb in cut_rc]
    g3.check("the direct addresses offered as bootstrap peers were refused during the cut",
             all(refusals(run.log(lb), "bootstrap") >= 1 for lb in cut_rc), ", ".join(bait))
    cn = run.delta("main-cut-start", "main-cut-end", "client_new_other")
    g3.check("the restricted client opened no connection outside the relay address and the chain RPC",
             cn is not None and cn[0] == 0, "client_new_other %s" % fmt_delta(cn))
    other = [run.delta("main-cut-start", "main-cut-end", c)
             for c in ("client_new_other", "client_other_out", "client_other_in")]
    obytes = sum(d[1] for d in other) if all(d is not None for d in other) else None
    inb = run.delta("main-cut-start", "main-cut-end", "inbound_new")
    g3.check("bytes on the restricted node's other flows stayed at most %d (less than one chunk)" % bypass_max,
             obytes is not None and obytes <= bypass_max,
             "%s bytes (new outbound, other out, other in); connection attempts toward the client from outside, "
             "refused by its policy or its kernel: inbound_new %s" % (obytes, fmt_delta(inb)))
    for ph in ("cut-start", "cut-end"):
        h = run.last("chain.head", phase=ph, where="cli") or {}
        g3.check("chain RPC reachable from the client namespace at %s (only the P2P path was cut)" % ph,
                 h.get("ok") == "1", "height %s" % h.get("height"))
        pv = run.last("probe", phase=ph, target="vip") or {}
        pd = run.last("probe", phase=ph, target="direct") or {}
        g3.check("%s: relay address unreachable, archive's direct address reachable" % ph,
                 pv.get("ok") == "0" and pd.get("ok") == "1",
                 "relay probe ok=%s, direct probe ok=%s" % (pv.get("ok"), pd.get("ok")))
    gates.append(g3)

    # G4 control during the cut -----------------------------------------------------
    g4 = Gate("G4", "During the cut: healthy unrestricted control at the start and at the end of the cut",
              "A healthy unrestricted control during the cut; #79 acceptance 3 (an unrestricted "
              "control client confirms the archives remain healthy and reachable)")
    sb, se = run.last("control", check="start", state="begin") or {}, run.last("control", check="start", state="end") or {}
    eb, ee = run.last("control", check="end", state="begin") or {}, run.last("control", check="end", state="end") or {}
    hs = run.last("chain.head", phase="cut-ctl-start", where="host") or {}
    he = run.last("chain.head", phase="cut-ctl-end", where="host") or {}
    if t0 is not None and t1 is not None:
        g4.check("start-of-cut control began within 30 s of the cut and ended inside it",
                 fnum(sb.get("ts"), -1) >= t0 and fnum(sb.get("ts"), 1e18) <= t0 + 30 and fnum(se.get("ts"), 1e18) <= t1,
                 "began +%.1f s, ended +%.1f s" % (fnum(sb.get("ts"), 0) - t0, fnum(se.get("ts"), 0) - t0))
        g4.check("end-of-cut control began in the last %d s of the planned cut and ended before the restoration" % end_lead,
                 fnum(eb.get("ts"), -1) >= t0 + cut_secs - end_lead - 1 and fnum(ee.get("ts"), 1e18) <= t1,
                 "began +%.1f s, ended +%.1f s, cut removed at +%.1f s"
                 % (fnum(eb.get("ts"), 0) - t0, fnum(ee.get("ts"), 0) - t0, t1 - t0))
    else:
        g4.check("cut timestamps recorded", False, "missing")
    for label in ("ctl-cut-start-dl", "ctl-cut-end-dl"):
        ok, detail = ok_outcome(run, label, "identical")
        g4.check("control download `%s` identical" % label, ok, detail)
    g4.check("chain head readable at both checks and advancing",
             hs.get("ok") == "1" and he.get("ok") == "1" and fnum(he.get("height"), 0) > fnum(hs.get("height"), 0),
             "height %s -> %s" % (hs.get("height"), he.get("height")))
    cpol = run.log("ctl-cut-start-dl")["policy"] or ""
    g4.check("control runs with SNIP defaults", cpol.startswith("mdns=on outbound_allow=unrestricted"), cpol or "no policy line")
    ok, detail = ok_outcome(run, "ctl-cut-ingest", "active")
    g4.check("control upload during the cut reached Active (supplementary)", ok, detail, gating=False)
    gates.append(g4)

    # G5 restoration -------------------------------------------------------------------
    g5 = Gate("G5", "Restoration: the path is restored and the restricted client recovers",
              "Restoration; #79 acceptance 4 (restoring the configured path restores connectivity)")
    g5.check("cut rule removed", deleted and deleted.get("remaining") == "" and nft_cut_rule(run.snap("main-restored"))[0] is None,
             "remaining handle %r at %s" % (deleted.get("remaining"), utc(t2)))
    pr = run.last("probe", phase="restore", target="vip") or {}
    g5.check("relay address reachable again", pr.get("ok") == "1", "probe ok=%s" % pr.get("ok"))
    rec = run.proc("rc-rec-tcp-dl")
    rtime = (rec["t_end"] - t2) if (rec["t_end"] is not None and t2 is not None) else None
    g5.check("first restricted transfer after restoration succeeded within %d s" % recovery_secs,
             rec["present"] and rec["outcome"] == "identical" and rtime is not None and rtime <= recovery_secs
             and (rec["t_start"] or 0) >= (t2 or 1e18),
             "rc=%s outcome=%s, completed %.1f s after restoration" % (rec["rc"], rec["outcome"], rtime) if rtime is not None
             else "rc=%s outcome=%s" % (rec["rc"], rec["outcome"]))
    ok, detail = ok_outcome(run, "rc-rec-quic-dl", "identical")
    g5.check("restricted QUIC download after restoration identical", ok, detail)
    rp = run.delta("main-restored", "post_end", "relay_pass")
    g5.check("data crosses the relay address again", rp is not None and rp[1] > 0, "relay_pass %s" % fmt_delta(rp))
    gates.append(g5)

    # G6 transfers after restoration -----------------------------------------------------------
    g6 = Gate("G6", "Successful transfers after restoration",
              "Successful transfers after restoration; #79 acceptance 1 and 2 after recovery")
    for label, outcome, what in (
            ("rc-post-quic-ingest", "active", "restricted QUIC upload of the file refused during the cut reached Active (not already registered)"),
            ("rc-post-tcp-ingest", "active", "restricted TCP upload reached Active"),
            ("rc-post-tcp-dl", "identical", "restricted TCP download of the file refused during the cut identical"),
            ("ctl-post-dl", "identical", "control download of the restricted client's new upload identical")):
        ok, detail = ok_outcome(run, label, outcome)
        g6.check(what, ok, detail)
    post_rc = ["rc-rec-tcp-dl", "rc-rec-quic-dl", "rc-post-quic-ingest", "rc-post-tcp-ingest", "rc-post-tcp-dl"]
    restricted_policy_checks(run, g6, post_rc, vip)
    route_checks(run, g6, post_rc, vip, expect_some=True)
    cn = run.delta("main-restored", "post_end", "client_new_other")
    g6.check("the restricted client opened no connection except to the relay address and the chain RPC",
             cn is not None and cn[0] == 0, "client_new_other %s" % fmt_delta(cn))
    gates.append(g6)
    return gates


def monitor_check(run, t0, t1, handle):
    path = os.path.join(run.dir, "nft-monitor.log")
    lines = []
    try:
        with open(path, errors="replace") as fh:
            for line in fh:
                ts, _, text = line.strip().partition(" ")
                if fnum(ts) is not None and text:
                    lines.append((fnum(ts), text))
    except OSError:
        pass
    if not lines:
        return False, "monitor log empty or missing (not evidence either way)"
    if t0 is None or t1 is None:
        return False, "cut timestamps missing"
    def is_insert(text):
        # `nft -a monitor` ends the line with the handle; without -a it has none.
        text = text.rstrip()
        if "relay_cut" not in text or "delete" in text:
            return False
        return "# handle" not in text or text.endswith("handle %s" % handle)

    # A line is stamped when the monitor's output is read, so the insertion
    # itself may carry a stamp just after `cut.on`; it is the only rule event
    # allowed inside the window. The rehearsal's insertion is a minute
    # earlier and falls outside [t0 - 5, t0 + 2].
    added = [t for t in lines if is_insert(t[1]) and t0 - 5.0 <= t[0] <= t0 + 2.0]
    inside = [t for t in lines if t0 < t[0] < t1 and "snip79" in t[1] and "rule" in t[1] and not is_insert(t[1])]
    removed = [t for t in lines if "delete rule" in t[1] and t[1].rstrip().endswith("handle %s" % handle) and t[0] >= t1]
    ok = not inside and bool(added) and bool(removed)
    return ok, "rule events inside the window: %d; insert seen: %s; removal of handle %s seen: %s" % (
        len(inside), bool(added), handle, bool(removed))


def render(run, gates, verdict):
    p = run.params
    out = []
    out.append("# SNIP #79 route-cut run: %s" % verdict)
    out.append("")
    out.append("| | |")
    out.append("|---|---|")
    for key in ("mode", "snip_commit", "sumchain_commit", "sum_node_version", "kernel", "nft_version",
                "cut_secs", "end_lead", "recovery_secs", "file_bytes", "bypass_bytes_max",
                "vip", "host_ip", "cli_ip", "probe_ip"):
        if key in p:
            out.append("| %s | `%s` |" % (key, p[key]))
    end = run.last("run.end") or {}
    out.append("| run status | `%s` |" % end.get("status", "missing"))
    on, off = run.last("cut.on", tag="main"), run.last("cut.off", tag="main")
    if on and off:
        out.append("| cut | %s to %s (%.3f s), handle %s |" % (
            utc(on.get("t")), utc(off.get("t")), fnum(off.get("t"), 0) - fnum(on.get("t"), 0), on.get("handle")))
    out.append("")
    out.append("## Gates")
    out.append("")
    out.append("| Gate | Status | Criterion |")
    out.append("|---|---|---|")
    for g in gates:
        out.append("| %s %s | **%s** | %s |" % (g.gid, g.title, "PASS" if g.ok else "FAIL", g.criterion))
    for g in gates:
        out.append("")
        out.append("### %s %s: %s" % (g.gid, g.title, "PASS" if g.ok else "FAIL"))
        out.append("")
        out.append("| Check | Result | Evidence |")
        out.append("|---|---|---|")
        for c in g.checks:
            res = ("ok" if c["ok"] else "FAILED") if c["gating"] else ("ok" if c["ok"] else "not met") + " (supplementary)"
            out.append("| %s | %s | %s |" % (c["check"], res, c["detail"].replace("|", "\\|")))
    if run.params.get("mode", "run") == "run":
        out.append("")
        out.append("## Router counters per window (packets / bytes)")
        out.append("")
        windows = (("baseline", "base_start", "base_end"), ("cut", "main-cut-start", "main-cut-end"),
                   ("after restoration", "main-restored", "post_end"))
        out.append("| Counter | " + " | ".join(w[0] for w in windows) + " |")
        out.append("|---|" + "---|" * len(windows))
        for c in COUNTERS:
            cells = []
            for _, a, b in windows:
                d = run.delta(a, b, c)
                cells.append("-" if d is None else "%d / %d" % d)
            out.append("| %s | %s |" % (c, " | ".join(cells)))
        out.append("")
        out.append("## Processes")
        out.append("")
        out.append("| Label | Phase | Where | Config | Start (UTC) | End (UTC) | Exit | Outcome | Refusals (bootstrap/identify/kad/inbound) | Connections |")
        out.append("|---|---|---|---|---|---|---|---|---|---|")
        for label in sorted(run.procs, key=lambda lb: run.proc(lb)["t_start"] or 0):
            pr = run.proc(label)
            lg = run.log(label)
            ref = "/".join(str(refusals(lg, s)) for s in ("bootstrap", "identify", "kad", "inbound"))
            out.append("| %s | %s | %s | %s | %s | %s | %s | %s | %s | %d |" % (
                label, pr["phase"], pr["where"], pr["mode"], utc(pr["t_start"]), utc(pr["t_end"]),
                pr["rc"], pr["outcome"], ref, len(lg["routes"])))
    out.append("")
    out.append("Scope: application-level routing controls of an honest `sum-node` on one Linux host, against a "
               "synthetic devnet. Chain RPC (`--rpc-url`) is outside the policy and was left reachable on purpose. "
               "Not evidence about any deployed network.")
    return "\n".join(out) + "\n"


def cmd_report(a):
    run = Run(a.dir)
    gates = evaluate(run)
    end = run.last("run.end") or {}
    complete = end.get("status") == "complete"
    passed = complete and all(g.ok for g in gates)
    verdict = "PASS" if passed else ("FAIL" if complete else "FAIL (run incomplete: %s)" % end.get("status", "no run.end"))
    doc = {"verdict": "PASS" if passed else "FAIL", "complete": complete, "params": run.params,
           "gates": [g.as_dict() for g in gates]}
    with open(os.path.join(a.dir, "report.json"), "w") as fh:
        json.dump(doc, fh, indent=2)
    md = render(run, gates, verdict)
    with open(os.path.join(a.dir, "REPORT.md"), "w") as fh:
        fh.write(md)
    print("route-cut report: %s (%s)" % (verdict, os.path.join(a.dir, "REPORT.md")))
    for g in gates:
        print("  %s %s: %s" % (g.gid, g.title, "PASS" if g.ok else "FAIL"))
        for c in g.checks:
            if c["gating"] and not c["ok"]:
                print("      failed: %s (%s)" % (c["check"], c["detail"]))
    return 0 if passed else 1


# ── entry point ─────────────────────────────────────────────────────────────


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd")
    sub.required = True

    p = sub.add_parser("probe-tcp")
    p.add_argument("--src", required=True)
    p.add_argument("--dst", required=True)
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--timeout", type=float, default=3.0)
    p.add_argument("--tos", type=int, default=32)
    p.set_defaults(fn=cmd_probe_tcp)

    p = sub.add_parser("probe-udp")
    p.add_argument("--src", required=True)
    p.add_argument("--dst", required=True)
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--count", type=int, default=3)
    p.add_argument("--tos", type=int, default=32)
    p.set_defaults(fn=cmd_probe_udp)

    p = sub.add_parser("listen-tcp")
    p.add_argument("--host", required=True)
    p.add_argument("--ports", required=True)
    p.add_argument("--seconds", type=float, required=True)
    p.set_defaults(fn=cmd_listen_tcp)

    p = sub.add_parser("forward")
    p.add_argument("--listen", required=True)
    p.add_argument("--to", required=True)
    p.set_defaults(fn=cmd_forward)

    p = sub.add_parser("rpc")
    p.add_argument("url")
    p.add_argument("method")
    p.add_argument("params", nargs="?", default="")
    p.add_argument("--field")
    p.add_argument("--count-where")
    p.set_defaults(fn=cmd_rpc)

    p = sub.add_parser("counter")
    p.add_argument("file")
    p.add_argument("name")
    p.add_argument("--bytes", action="store_true")
    p.set_defaults(fn=cmd_counter)

    p = sub.add_parser("report")
    p.add_argument("dir")
    p.set_defaults(fn=cmd_report)

    a = ap.parse_args(argv)
    return a.fn(a)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
