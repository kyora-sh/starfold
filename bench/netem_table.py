"""netem_table.py <out.jsonl>...: netem.sh's runs as a Markdown table. Each cell is the median
of the runs' percentiles of frame-arrival latency in ms, with the lowest and highest run in
brackets; a run that did not end on the transport it asked for is counted, not tabled."""
import json, statistics, sys

rows = {}
for path in sys.argv[1:]:
    for line in open(path):
        r = json.loads(line)
        res = r['result']
        if not res:
            continue
        rows.setdefault((r.get('arm', 'base'), str(r['loss']), res['media']), []).append(res)

order = lambda k: (k[0], k[1], ['ws', 'tcp', 'quic'].index(k[2]))
print('| arm | loss (media/control) | transport | p50 | p95 | p99 | frames/run | unique fps | Mbit/s | runs (other) |')
print('|---|---|---|---|---|---|---|---|---|---|')
for (arm, loss, media), rs in sorted(rows.items(), key=lambda kv: order(kv[0])):
    ok = [r for r in rs if r['endedOn'] == media and r['arrivalMs']['n']]
    cell = lambda k: '{:.1f} [{:.1f}, {:.1f}]'.format(
        statistics.median(r['arrivalMs'][k] for r in ok), min(r['arrivalMs'][k] for r in ok),
        max(r['arrivalMs'][k] for r in ok)) if ok else 'n/a'
    med = lambda f: '{:.1f}'.format(statistics.median(f(r) for r in ok)) if ok else 'n/a'
    span = lambda f: '{:.1f} [{:.1f}, {:.1f}]'.format(
        statistics.median(f(r) for r in ok), min(f(r) for r in ok), max(f(r) for r in ok)) if ok else 'n/a'
    print(f"| {arm} | {loss} % | {media} | {cell('p50')} | {cell('p95')} | {cell('p99')} | "
          f"{med(lambda r: r['arrivalMs']['n'])} | {span(lambda r: r['uniqueFps']['avg'])} | "
          f"{med(lambda r: r['mbps'])} | {len(ok)} ({len(rs) - len(ok)}) |")
