"""Exercise a private SQLite board with real leases, reconnects and restart."""
import argparse
import asyncio
import json
import os
from pathlib import Path
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "sdk/python/tests"))
from board_server import BoardServer
from mascc import board


def resources(pid):
    def run(*args):
        return subprocess.check_output(args, text=True, timeout=10)
    rss = int(run("ps", "-o", "rss=", "-p", str(pid)))
    if sys.platform == "darwin":
        threads = len(run("ps", "-M", "-p", str(pid)).splitlines()) - 1
        fds = sum(s[1:].isdigit() for s in run("lsof", "-nP", "-a", "-p", str(pid), "-Ff").splitlines() if s.startswith("f"))
    else:
        threads, fds = (len(os.listdir(f"/proc/{pid}/{kind}")) for kind in ("task", "fd"))
    return dict(rss_kib=rss, threads=threads, descriptors=fds)


async def exercise(server, seconds, readers):
    start = time.monotonic()
    latencies = []
    samples = []
    posts = 0
    channel = "soak"
    async with board.connect(server.address) as b:
        task = (await b.tasks.create(channel, "hold throughout soak")).task
        claim = await b.tasks.claim(task.id, lease=60)
        cursor = (await b.open()).header.cursor
        while time.monotonic() - start < seconds or len(samples) < 2:
            streams = [b.events(cursor, channels=[channel], types=["item.posted"], resume=False) for _ in range(readers)]
            try:
                for _ in range(10):
                    pending = asyncio.gather(*(s.__anext__() for s in streams))
                    item = (await b.items.post(channel, f"event {posts}")).item
                    events = await asyncio.wait_for(pending, 15)
                    assert all(e.item.id == item.id and e.cursor == events[0].cursor for e in events)
                    cursor = events[0].cursor
                    posts += 1
                    before = time.monotonic()
                    renewed = await b.tasks.renew(task.id, progress=str(posts))
                    latencies.append((time.monotonic() - before) * 1000)
                    assert renewed.claim.token == claim.claim.token
                    await asyncio.sleep(0.1)
                sample = resources(server.proc.pid)
                samples.append(sample)
                print(json.dumps(dict(posts=posts, **sample)), flush=True)
                assert sample["rss_kib"] < 524288 and sample["threads"] < 384 and sample["descriptors"] < 1024
            finally:
                await asyncio.gather(*(s.aclose() for s in streams))
        # Leave one event unconsumed across a real server restart.
        last = (await b.items.post(channel, "before restart")).item.id
    server.restart()
    async with board.connect(server.address) as b:
        async with b.events(cursor, channels=[channel], types=["item.posted"], resume=False) as stream:
            event = await asyncio.wait_for(stream.__anext__(), 15)
            assert event.item.id == last
        await b.tasks.complete(task.id, "verified", token=claim.claim.token)
    peak = {k: max(s[k] for s in samples) for k in samples[0]}
    print(json.dumps(dict(seconds=round(time.monotonic()-start, 2), posts=posts, readers=readers,
                          subscriptions=readers*len(samples), peak=peak,
                          renew_p99_ms=sorted(latencies)[int(0.99*len(latencies))], renew_max_ms=max(latencies))))
    assert max(latencies) < 5000


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=int, default=600)
    parser.add_argument("--readers", type=int, default=32)
    args = parser.parse_args()
    if not __debug__ or args.seconds <= 0 or not 1 <= args.readers <= 64:
        parser.error("enable assertions, specify positive seconds and 1–64 readers")
    server = BoardServer(os.environ.get("MASCC_BIN", str(ROOT / "target/release/mascc")), test_controls=False)
    try:
        server.start()
        asyncio.run(exercise(server, args.seconds, args.readers))
    finally:
        server.close()
