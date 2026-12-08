#!/usr/bin/env python3
"""Poor man's siege: concurrent GETs, reports availability. Usage: load.py URL [seconds] [concurrency]"""
import http.client, sys, threading, time, urllib.parse

url = urllib.parse.urlparse(sys.argv[1])
secs = float(sys.argv[2]) if len(sys.argv) > 2 else 10
conc = int(sys.argv[3]) if len(sys.argv) > 3 else 50
ok = fail = 0
lock = threading.Lock()
end = time.time() + secs

def worker():
    global ok, fail
    while time.time() < end:
        try:
            c = http.client.HTTPConnection(url.hostname, url.port, timeout=5)
            for _ in range(20):
                c.request("GET", url.path or "/")
                r = c.getresponse(); r.read()
                with lock:
                    if r.status < 500: ok += 1
                    else: fail += 1
            c.close()
        except Exception:
            with lock: fail += 1

ts = [threading.Thread(target=worker) for _ in range(conc)]
[t.start() for t in ts]; [t.join() for t in ts]
total = ok + fail
print(f"transactions={total} ok={ok} failed={fail} availability={100.0*ok/max(total,1):.2f}% rate={total/secs:.0f}/s")
