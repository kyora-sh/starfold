"""trace_table.py <trace dir> <out.jsonl>...: what held frames back in netem.sh's runs, from the
server's STARFOLD_BENCH_TRACE and each client's TRACE in <trace dir>. Per transport and loss,
the median over runs of:
- closed: the share of the run flow control held frames back, its spells a second and their
  p50 / p95 length in ms;
- ack-bound: the share of that held time in spells whose oldest unacknowledged frame had
  already reached the viewer when the spell began (it waited on the ack, not on the frame);
- media: one-way delay of a frame, server send to the viewer having all of it (p50/p95/p99);
- ack: one-way delay of an ack, viewer send to server receipt (p50/p95/p99), and the share of
  acks sent that never arrived (the run ended first);
- kf/s: keyframe requests the viewer sent a second."""
import json, os, statistics, sys

tdir = sys.argv[1]
q = lambda a, p: sorted(a)[min(len(a) - 1, int(len(a) * p))] if a else float('nan')


def load(path):
    try:
        return [json.loads(l) for l in open(path) if l.strip()]
    except (FileNotFoundError, json.JSONDecodeError):
        return []


servers = {}
cells = {}
for path in sys.argv[2:]:
    for line in open(path):
        r = json.loads(line)
        res = r['result']
        if not res or not r.get('trace') or res['endedOn'] != res['media'] or not res['arrivalMs']['n']:
            continue
        arm = r.get('arm', 'base')
        sv = servers.setdefault(arm, load(os.path.join(tdir, f'server-{arm}.jsonl')))
        cl = load(os.path.join(tdir, os.path.basename(r['trace'])))
        t0, t1 = r['t0'], r['t1']
        sw = [e for e in sv if t0 <= e.get('at', e.get('from', 0)) <= t1]
        arrive = {}
        for e in cl:
            if e['e'] in ('arrive', 'done'):
                arrive.setdefault(e['f'], e['at'])
        spells = [e for e in sw if e['e'] == 'gate']
        closed = sum(e['ms'] for e in spells)
        bound = sum(e['ms'] for e in spells if e['oldest'] in arrive and arrive[e['oldest']] <= e['from'])
        sent = {e['f']: e['sent'] for e in sw if e['e'] == 'ack'}
        media = [arrive[f] - s for f, s in sent.items() if f in arrive]
        rx = {}
        for e in sw:
            if e['e'] == 'ackmsg':
                rx.setdefault(e['f'], e['at'])
        tx = [e for e in cl if e['e'] == 'acktx']
        ack = [rx[e['f']] - e['at'] for e in tx if e['f'] in rx]
        secs = (t1 - t0) / 1000
        cells.setdefault((arm, str(r['loss']), r['result']['media']), []).append({
            'closed': 100 * closed / (t1 - t0), 'spells': len(spells) / secs,
            'sp50': q([e['ms'] for e in spells], .5), 'sp95': q([e['ms'] for e in spells], .95),
            'bound': 100 * bound / closed if closed else float('nan'),
            'm50': q(media, .5), 'm95': q(media, .95), 'm99': q(media, .99),
            'a50': q(ack, .5), 'a95': q(ack, .95), 'a99': q(ack, .99),
            'alost': 100 * (1 - len(ack) / len(tx)) if tx else float('nan'),
            'kf': sum(e['e'] == 'kftx' for e in cl) / secs,
        })

m = lambda rs, k: statistics.median([r[k] for r in rs if r[k] == r[k]] or [float('nan')])
order = lambda k: (k[0], k[1], ['ws', 'tcp', 'quic'].index(k[2]))
print('| arm | loss (media/control) | transport | closed % | spells/s | spell p50/p95 ms | ack-bound % '
      '| media p50/p95/p99 ms | ack p50/p95/p99 ms | acks lost % | kf/s | runs |')
print('|---|---|---|---|---|---|---|---|---|---|---|---|')
for (arm, loss, media), rs in sorted(cells.items(), key=lambda kv: order(kv[0])):
    print(f"| {arm} | {loss} % | {media} | {m(rs, 'closed'):.0f} [{min(r['closed'] for r in rs):.0f}, "
          f"{max(r['closed'] for r in rs):.0f}] | {m(rs, 'spells'):.1f} | {m(rs, 'sp50'):.0f} / {m(rs, 'sp95'):.0f} "
          f"| {m(rs, 'bound'):.0f} | {m(rs, 'm50'):.0f} / {m(rs, 'm95'):.0f} / {m(rs, 'm99'):.0f} "
          f"| {m(rs, 'a50'):.0f} / {m(rs, 'a95'):.0f} / {m(rs, 'a99'):.0f} | {m(rs, 'alost'):.1f} "
          f"| {m(rs, 'kf'):.1f} | {len(rs)} |")
