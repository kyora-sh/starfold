"""Native benchmark client: decodes the stream with FFmpeg (PyAV) and reads the loadgen
pixel marker, reporting unique displayed frames/s and capture->decode latency.
Usage: nclient.py starfold|selkies <host:port> <secs> [markerX markerY] [--media ws|tcp|quic]

--media speaks protocol 2 to starfold and takes the video over the WebSocket, a TCP media
connection (--listen-media-tcp) or QUIC (on by default; with aioquic). It also reports the
frame-arrival latency (the marker drawn -> the part of the frame that carries it received)
and the transport it ended on. QUIC that has not finished its handshake within QUIC_WAIT
seconds (1.5) is dropped, and the video stays on the WebSocket for the rest of the run:
the client asks for a media connection once per session.

TRACE=<file> writes a JSON line per frame received in full (`done`; `arrive` when its QUIC
stream completed, which can be earlier than its release), per ack or keyframe request sent
(`acktx`, `kftx`), with wall-clock milliseconds; bench/trace_table.py joins them with the
server's STARFOLD_BENCH_TRACE."""
import asyncio, contextlib, hashlib, json, os, ssl, sys, time
import av, websockets

QUIC_WAIT = float(os.environ.get('QUIC_WAIT', '1.5'))

_trace = open(os.environ['TRACE'], 'w', buffering=1) if os.environ.get('TRACE') else None


def tr(**kw):
    if _trace:
        _trace.write(json.dumps(kw) + '\n')

args = sys.argv[1:]
media = None
if '--media' in args:
    i = args.index('--media')
    media = args[i + 1]
    del args[i:i + 2]
    assert media in ('ws', 'tcp', 'quic'), media
mode, hostport, secs = args[0], args[1], float(args[2])
mode = 'starfold' if mode == 'voxl' else mode
mx, my = (int(args[3]), int(args[4])) if len(args) > 4 else (300, 150)

def make_ctx():
    c = av.CodecContext.create('h264', 'r')
    c.thread_type = 'SLICE'
    c.thread_count = 8
    if os.environ.get('LOWDELAY'): c.flags |= av.codec.context.Flags.low_delay
    c.flags2 |= av.codec.context.Flags2.fast if hasattr(av.codec.context, 'Flags2') else 0
    return c

def read_marker(frame, yoff=0):
    p = frame.planes[0]
    ls = p.line_size
    buf = memoryview(p)
    v = 0
    for b in range(40):
        x = mx + (b % 20) * 24 + 12
        y = my + (b // 20) * 24 + 12 - yoff
        if buf[y * ls + x] > 128:
            v |= 1 << b
    return v >> 24, v & 0xffffff

async def main():
    url = f'ws://{hostport}/ws' if mode == 'starfold' else f'ws://{hostport}/api/websockets'
    ctx = make_ctx()
    ctxs, got = {}, {}
    sy = 0
    seen_per_sec, lat, cur, last = [], [], set(), None
    dec_ms, nbytes, nframes = [], 0, 0
    rlat = []
    netlat = []
    dps, dcount, dsec0, last_hash = [], 0, None, None
    t_start = None
    async with websockets.connect(url, max_size=None, compression=None) as ws:
        if mode == 'starfold':
            await ws.send('v,1')
        else:
            await ws.send('SETTINGS,' + json.dumps({"is_manual_resolution_mode": False, "initialClientWidth": 2560, "initialClientHeight": 1600, "scaling_dpi": 96, "keyboardLayout": "us", "useCssScaling": True, "displayId": "primary"}))
            await ws.send('cr')
        t0 = time.time(); sec0 = None
        while time.time() - t0 < secs + 4:
            msg = await ws.recv()
            if isinstance(msg, str):
                if mode == 'starfold' and msg.startswith('{"t":"ping"'):
                    await ws.send('po,' + str(json.loads(msg)['s']))
                continue
            if mode == 'starfold':
                if msg[0] != 1: continue
                fid = int.from_bytes(msg[2:6], 'big'); payload = msg[16:]
                si = msg[10]; parts = msg[12]; sy = int.from_bytes(msg[14:16], 'big')
                if si not in ctxs: ctxs[si] = make_ctx()
                ctx = ctxs[si]
            else:
                if msg[0] != 4: continue
                fid = int.from_bytes(msg[2:4], 'big'); payload = msg[10:]
            nbytes += len(msg)
            trecv = time.time()
            if mode == 'starfold' and os.environ.get('NETLAT'): netlat.append((int(trecv*1000) & 0xffffffff) - int.from_bytes(msg[6:10], 'big'))
            td = time.perf_counter()
            if os.environ.get('DUMP'): open(os.environ['DUMP'], 'ab').write(payload)
            frames = ctx.decode(av.Packet(payload))
            dec_ms.append((time.perf_counter() - td) * 1000)
            if mode == 'starfold':
                got[fid] = got.get(fid, 0) + 1
                if got[fid] >= parts:
                    del got[fid]
                    await ws.send(f'a,{fid}')
            else:
                await ws.send(f'CLIENT_FRAME_ACK {fid}')
            for fr in frames:
                if mode == 'starfold' and not (sy <= my and my + 48 <= sy + fr.height):
                    continue
                nframes += 1
                if os.environ.get('DISTINCT'):
                    pl = fr.planes[0]; mv = memoryview(pl); ls = pl.line_size
                    h = hash(b''.join(bytes(mv[y * ls: y * ls + fr.width:7]) for y in range(0, fr.height, 9)))
                    now = time.time()
                    if now - t0 >= 4:
                        if h != last_hash: dcount += 1
                        if dsec0 is None: dsec0 = now
                        if now - dsec0 >= 1: dps.append(dcount / (now - dsec0)); dcount = 0; dsec0 = now
                    last_hash = h
                    continue
                n, ms = read_marker(fr, sy if mode == 'starfold' else 0)
                now = time.time()
                if now - t0 < 4:  # warmup
                    continue
                if sec0 is None: sec0 = now; t_start = now; nbytes = 0
                if n != last:
                    last = n; cur.add(n)
                    l = (int(now * 1000) & 0xffffff) - ms
                    if l < -1e6: l += 0x1000000
                    if os.environ.get('DBG') and len(lat) < 3: print('dbg', n, ms, l, file=sys.stderr)
                    if 0 <= l < 10000: lat.append(l); rlat.append(l - (now - trecv) * 1000)
                if now - sec0 >= 1:
                    seen_per_sec.append(len(cur) / (now - sec0)); cur = set(); sec0 = now
    s = sorted(seen_per_sec); l = sorted(lat); d = sorted(dec_ms)
    q = lambda a, p: round(a[min(len(a) - 1, int(len(a) * p))], 1) if a else None
    el = time.time() - t_start if t_start else 1
    print(json.dumps({"mode": mode, "uniqueFps": {"avg": round(sum(s) / max(len(s), 1), 1), "min": q(s, 0), "p10": q(s, .1), "med": q(s, .5)},
        "latencyMs": {"p50": q(l, .5), "p90": q(l, .9), "p99": q(l, .99), "max": q(l, 1)}, "decodeMs": {"p50": q(d, .5), "p99": q(d, .99)},
        "recvLatMs": {"p50": q(sorted(rlat), .5), "p90": q(sorted(rlat), .9)}, "netLat": {"p50": q(sorted(netlat), .5), "p90": q(sorted(netlat), .9)}, "distinctFps": {"avg": round(sum(dps)/max(len(dps),1),1), "min": q(sorted(dps),0), "p10": q(sorted(dps),.1), "med": q(sorted(dps),.5)}, "mbps": round(nbytes * 8 / el / 1e6, 2)}))


VIDEO, AUDIO, HDR = 0x05, 0x02, 20


def quic_protocol(inbox):
    """aioquic's side of --listen-quic: each video message on a stream of its own, audio on
    one stream that starts with 0x02. A stripe's video is released in stream id order (the
    server's send order); an earlier stream still arriving holds back the later ones of its
    stripe, and of every stripe while its own stripe is not known yet."""
    from aioquic.asyncio.protocol import QuicConnectionProtocol
    from aioquic.quic.events import ConnectionTerminated, StreamDataReceived, StreamReset

    class Media(QuicConnectionProtocol):
        def __init__(self, *a, **k):
            super().__init__(*a, **k)
            self.streams, self.last, self.base, self.top = {}, {}, 3, -1
            self.audio, self.resets = {}, 0

        def quic_event_received(self, ev):
            now = time.time()
            if isinstance(ev, ConnectionTerminated):
                inbox.put_nowait(('quic-end', None, now))
                return
            if not isinstance(ev, (StreamDataReceived, StreamReset)) or ev.stream_id % 4 != 3:
                return
            sid = ev.stream_id
            self.top = max(self.top, sid)
            if sid in self.audio:
                if isinstance(ev, StreamDataReceived):
                    self.hear(sid, ev.data, now)
                return
            s = self.streams.setdefault(sid, {'buf': bytearray(), 'state': 'open'})
            if isinstance(ev, StreamReset):
                s['state'] = 'reset'
                self.resets += 1
            elif not s['buf'] and ev.data[:1] == bytes([AUDIO]):
                del self.streams[sid]
                self.audio[sid] = bytearray()
                self.hear(sid, ev.data[1:], now)
            else:
                s['buf'] += ev.data
                if ev.end_stream:
                    s['state'] = 'done'
                    if len(s['buf']) >= 6:
                        tr(e='arrive', f=int.from_bytes(s['buf'][2:6], 'big'), at=now * 1000)
            self.release(now)

        def hear(self, sid, data, now):
            b = self.audio[sid]
            b += data
            while len(b) >= 4 and len(b) >= 4 + int.from_bytes(b[:4], 'big'):
                n = int.from_bytes(b[:4], 'big')
                inbox.put_nowait(('quic', bytes(b[4:4 + n]), now))
                del b[:4 + n]

        def release(self, now):
            blocked, unknown = set(), False
            for sid in range(self.base, self.top + 1, 4):
                if sid in self.audio:
                    continue
                s = self.streams.get(sid)
                if s is None:
                    unknown = True
                    continue
                if s['state'] == 'gone':
                    continue
                stripe = s['buf'][10] if len(s['buf']) > 10 else None
                if s['state'] == 'reset':
                    s['state'] = 'gone'
                elif s['state'] == 'done' and not unknown and stripe not in blocked:
                    if self.last.get(stripe, -1) < sid:
                        self.last[stripe] = sid
                        inbox.put_nowait(('quic', bytes(s['buf']), now))
                    s['state'] = 'gone'
                elif stripe is None:
                    unknown = True
                else:
                    blocked.add(stripe)
            while self.base <= self.top and (
                self.base in self.audio or self.streams.get(self.base, {}).get('state') == 'gone'
            ):
                self.streams.pop(self.base, None)
                self.base += 4

    return Media


async def quic_media(host, offer, inbox, stats):
    from aioquic.asyncio import connect
    from aioquic.quic.configuration import QuicConfiguration
    from cryptography.hazmat.primitives.serialization import Encoding
    cfg = QuicConfiguration(is_client=True, alpn_protocols=['starfold-media'], verify_mode=ssl.CERT_NONE,
                            server_name='localhost', max_data=64 << 20, max_stream_data=8 << 20)
    async with contextlib.AsyncExitStack() as stack:
        t0 = time.time()
        try:
            p = await asyncio.wait_for(stack.enter_async_context(
                connect(host, offer['quic'], configuration=cfg, create_protocol=quic_protocol(inbox))), QUIC_WAIT)
        except asyncio.TimeoutError:
            stats['fallback'] = f'no quic handshake within {QUIC_WAIT} s'
            return
        except (ConnectionError, OSError) as e:
            stats['fallback'] = f'quic after {time.time() - t0:.2f} s: {e!r}'
            return
        der = p._quic.tls._peer_certificate.public_bytes(Encoding.DER)
        if hashlib.sha256(der).hexdigest() != offer['cert']:
            stats['fallback'] = 'certificate mismatch'
            return
        sid = p._quic.get_next_available_stream_id(is_unidirectional=True)
        p._quic.send_stream_data(sid, offer['token'].encode(), end_stream=True)
        p.transmit()
        stats['quic'] = p
        await p.wait_closed()


async def tcp_media(host, offer, inbox):
    r, w = await asyncio.open_connection(host, offer['tcp'])
    w.write(offer['token'].encode())
    await w.drain()
    try:
        while True:
            n = int.from_bytes(await r.readexactly(4), 'big')
            inbox.put_nowait(('tcp', await r.readexactly(n), time.time()))
    except (asyncio.IncompleteReadError, ConnectionError):
        inbox.put_nowait(('tcp-end', None, time.time()))


async def main_v2():
    host = hostport.rsplit(':', 1)[0]
    inbox = asyncio.Queue()
    stats = {'fallback': None}
    on, held, epoch, ctxs, got = 'ws', [], None, {}, {}
    lat, arr, cur, seen_per_sec = [], [], set(), []
    last, sec0, t_start, nbytes, decode_errors, audio = None, None, None, 0, 0, 0
    conn_task = None
    async with websockets.connect(f'ws://{hostport}/ws', max_size=None, compression=None) as ws:
        async def ws_reader():
            async for m in ws:
                inbox.put_nowait(('ws', m, time.time()))

        reader = asyncio.create_task(ws_reader())

        async def feedback(msg, **kw):
            tr(at=time.time() * 1000, **kw)
            await ws.send(json.dumps(msg))

        async def video(msg, trecv):
            nonlocal last, sec0, t_start, nbytes, decode_errors, audio
            if msg[0] == AUDIO:
                audio += 1
                return
            if msg[0] != VIDEO or len(msg) < HDR or int.from_bytes(msg[16:20], 'big') != epoch:
                return
            fid, si, parts, sy = int.from_bytes(msg[2:6], 'big'), msg[10], msg[12], int.from_bytes(msg[14:16], 'big')
            nbytes += len(msg)
            got[fid] = got.get(fid, 0) + 1
            if got[fid] >= parts:
                del got[fid]
                tr(e='done', f=fid, at=trecv * 1000)
                await feedback({'t': 'ack', 'epoch': epoch, 'frame': fid}, e='acktx', f=fid)
            ctx = ctxs.setdefault(si, make_ctx())
            try:
                frames = ctx.decode(av.Packet(msg[HDR:]))
            except av.error.FFmpegError:
                decode_errors += 1
                await feedback({'t': 'keyframe', 'epoch': epoch}, e='kftx')
                return
            for fr in frames:
                if not (sy <= my and my + 48 <= sy + fr.height):
                    continue
                n, ms = read_marker(fr, sy)
                now = time.time()
                if now - t0 < 4:
                    continue
                if sec0 is None:
                    sec0 = t_start = now
                    nbytes = 0
                if n != last:
                    last = n
                    cur.add(n)
                    l = (int(now * 1000) & 0xffffff) - ms
                    if l < -1e6:
                        l += 0x1000000
                    if 0 <= l < 10000:
                        lat.append(l)
                        arr.append(l - (now - trecv) * 1000)
                if now - sec0 >= 1:
                    seen_per_sec.append(len(cur) / (now - sec0))
                    cur.clear()
                    sec0 = now

        t0 = time.time()
        while time.time() - t0 < secs + 4:
            try:
                src, m, trecv = await asyncio.wait_for(inbox.get(), 1)
            except asyncio.TimeoutError:
                continue
            if os.environ.get('DBG'):
                print(src, m[:300] if isinstance(m, str) else (m and m[:1].hex(), m and len(m)), file=sys.stderr)
            if src == 'ws' and isinstance(m, str):
                j = json.loads(m)
                t = j.get('t')
                if t == 'ping':
                    await ws.send(f"po,{j['s']}")
                elif t == 'hello':
                    decode = [dict(s['config'], implementation='webcodecs') for o in j.get('videoOffers', [])
                              for s in o['stripes'] if s['config']['codec'].startswith('avc1')]
                    answer = json.dumps({'t': 'hello', 'v': 2, 'offer': j['offer'], 'decode': decode})
                    if os.environ.get('DBG'):
                        print('sent', answer, file=sys.stderr)
                    await ws.send(answer)
                    await ws.send('v,1')
                    if media != 'ws' and conn_task is None:
                        conn_task = False
                        await ws.send(f'media,{media}')
                elif t == 'codec':
                    epoch = j['epoch']
                    ctxs.clear()
                    got.clear()
                    if 'error' not in j:
                        await ws.send(json.dumps({'t': 'codec-ready', 'epoch': epoch}))
                elif t == 'media-offer':
                    if media not in j:
                        stats['fallback'] = 'no offer'
                    elif media == 'tcp':
                        conn_task = asyncio.create_task(tcp_media(host, j, inbox))
                    else:
                        conn_task = asyncio.create_task(quic_media(host, j, inbox, stats))
                elif t == 'media':
                    on = j['on']
                    for h in held if on == media else []:
                        await video(*h)
                    held.clear()
                    if on == 'ws' and stats['fallback'] is None:
                        stats['fallback'] = 'connection ended'
                continue
            if src.endswith('-end'):
                held.clear()
                continue
            if src == 'ws':
                if on == 'ws':
                    await video(m, trecv)
            elif on == src:
                await video(m, trecv)
            else:
                held.append((m, trecv))
        reader.cancel()
        if conn_task and conn_task.done() and conn_task.exception():
            stats['fallback'] = repr(conn_task.exception())
    q = lambda a, p: round(sorted(a)[min(len(a) - 1, int(len(a) * p))], 1) if a else None
    pct = lambda a: {'p50': q(a, .5), 'p95': q(a, .95), 'p99': q(a, .99), 'n': len(a)}
    el = time.time() - t_start if t_start else 1
    s = seen_per_sec
    p = stats.get('quic')
    print(json.dumps({'mode': 'starfold', 'media': media, 'endedOn': on, 'fallback': stats['fallback'],
                      'arrivalMs': pct(arr), 'latencyMs': pct(lat),
                      'uniqueFps': {'avg': round(sum(s) / max(len(s), 1), 1), 'p10': q(s, .1)},
                      'mbps': round(nbytes * 8 / el / 1e6, 2), 'audio': audio, 'decodeErrors': decode_errors,
                      'quicResets': p.resets if p else None}))


asyncio.run(main_v2() if media else main())
